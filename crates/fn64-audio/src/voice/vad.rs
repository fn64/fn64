//! Voice activity detection (VAD) with hysteresis + hangover and privacy-first
//! outbound capture gating.
//!
//! Default mode is strictly [`VoiceMode::Muted`]: no microphone capture is
//! opened and zero outbound packets are emitted until the user switches to
//! [`VoiceMode::OpenMic`] or holds Push-to-Talk in [`VoiceMode::PushToTalk`].

use serde::{Deserialize, Serialize};

/// Local microphone transmission mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VoiceMode {
    /// Default on room join: microphone closed, zero outbound packets.
    #[default]
    Muted,
    /// Transmit only while the Push-to-Talk trigger is actively held.
    PushToTalk,
    /// Transmit automatically when RMS level crosses the VAD gate.
    OpenMic,
}

/// RMS voice activity detector tuning.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VadConfig {
    /// Normalized RMS (`0.0..=1.0`) required to open the voice gate.
    pub open_threshold: f32,
    /// Lower normalized RMS threshold that keeps an open gate active (hysteresis).
    pub close_threshold: f32,
    /// Number of 20 ms frames to stay open after speech falls below
    /// `close_threshold` so trailing syllables are not clipped.
    pub hangover_frames: u16,
}

impl Default for VadConfig {
    fn default() -> Self {
        Self {
            open_threshold: 0.018,
            close_threshold: 0.011,
            hangover_frames: 12, // 240 ms at 20 ms/frame
        }
    }
}

/// Decision emitted by [`CaptureGate::evaluate`] for one 20 ms PCM frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureDecision {
    /// Emit zero packets.
    Silent,
    /// Encode and transmit this 20 ms frame.
    Transmit,
    /// Emit one empty end-of-talkspurt marker so remote peers immediately clear
    /// their speaking indicator without waiting for a timeout.
    EndOfTalkspurt,
}

/// Computes normalized RMS (`0.0..=1.0`) of an `i16` PCM slice.
pub fn pcm_rms(samples: &[i16]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples
        .iter()
        .map(|&s| {
            let n = f64::from(s) / f64::from(i16::MAX);
            n * n
        })
        .sum();
    (sum_sq / samples.len() as f64).sqrt().min(1.0) as f32
}

/// Smooths an instantaneous RMS reading into a visual speaking meter (`0.0..=1.0`).
pub fn smooth_level(current: f32, rms: f32) -> f32 {
    // Boost typical speech RMS (~0.02..0.25) into a readable meter curve.
    let target = (rms * 4.0).clamp(0.0, 1.0);
    let smoothed = if target >= current {
        current * 0.45 + target * 0.55
    } else {
        current * 0.82 + target * 0.18
    };
    if smoothed < 0.005 { 0.0 } else { smoothed }
}

/// Pure RMS voice-activity gate with open/close hysteresis and hangover.
#[derive(Clone, Debug)]
pub struct VadGate {
    config: VadConfig,
    open: bool,
    hangover_remaining: u16,
}

impl Default for VadGate {
    fn default() -> Self {
        Self::new(VadConfig::default())
    }
}

impl VadGate {
    pub fn new(config: VadConfig) -> Self {
        Self {
            config,
            open: false,
            hangover_remaining: 0,
        }
    }

    pub fn reset(&mut self) {
        self.open = false;
        self.hangover_remaining = 0;
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Evaluate one 20 ms frame's normalized RMS and return whether the gate is open.
    pub fn process_rms(&mut self, rms: f32) -> bool {
        if rms >= self.config.open_threshold {
            self.open = true;
            self.hangover_remaining = self.config.hangover_frames;
        } else if self.open {
            if rms >= self.config.close_threshold {
                self.hangover_remaining = self.config.hangover_frames;
            } else if self.hangover_remaining > 0 {
                self.hangover_remaining -= 1;
            } else {
                self.open = false;
            }
        }
        self.open
    }
}

/// Combines [`VoiceMode`], deafen, Push-to-Talk state, and [`VadGate`] into
/// one privacy-enforcing outbound transmission gate.
#[derive(Clone, Debug)]
pub struct CaptureGate {
    mode: VoiceMode,
    /// Last non-muted mode remembered when toggling Mute off -> on -> off.
    last_active_mode: VoiceMode,
    deafened: bool,
    ptt_held: bool,
    vad: VadGate,
    in_talkspurt: bool,
    smoothed_level: f32,
}

impl Default for CaptureGate {
    fn default() -> Self {
        Self::new(VadConfig::default())
    }
}

impl CaptureGate {
    pub fn new(vad_config: VadConfig) -> Self {
        Self {
            mode: VoiceMode::Muted,
            last_active_mode: VoiceMode::PushToTalk,
            deafened: false,
            ptt_held: false,
            vad: VadGate::new(vad_config),
            in_talkspurt: false,
            smoothed_level: 0.0,
        }
    }

    pub const fn mode(&self) -> VoiceMode {
        self.mode
    }

    pub const fn is_muted(&self) -> bool {
        matches!(self.mode, VoiceMode::Muted) || self.deafened
    }

    pub const fn is_deafened(&self) -> bool {
        self.deafened
    }

    pub const fn is_ptt_held(&self) -> bool {
        self.ptt_held
    }

    pub const fn is_speaking(&self) -> bool {
        self.in_talkspurt && !self.is_muted()
    }

    pub const fn level(&self) -> f32 {
        if self.is_speaking() {
            self.smoothed_level
        } else {
            0.0
        }
    }

    /// True only when host microphone hardware should be opened.
    ///
    /// Strictly `false` in [`VoiceMode::Muted`] or when deafened so joining a
    /// room never opens the OS microphone silently.
    pub const fn wants_mic_open(&self) -> bool {
        !self.deafened && !matches!(self.mode, VoiceMode::Muted)
    }

    pub fn set_mode(&mut self, mode: VoiceMode) {
        if !matches!(mode, VoiceMode::Muted) {
            self.last_active_mode = mode;
            // Explicitly enabling OpenMic or PushToTalk also clears deafen so
            // the user can talk immediately.
            self.deafened = false;
        }
        self.mode = mode;
        if !matches!(mode, VoiceMode::OpenMic) {
            self.vad.reset();
        }
        if matches!(mode, VoiceMode::Muted) {
            self.ptt_held = false;
        }
    }

    pub fn set_muted(&mut self, muted: bool) {
        if muted {
            if !matches!(self.mode, VoiceMode::Muted) {
                self.last_active_mode = self.mode;
            }
            self.mode = VoiceMode::Muted;
            self.ptt_held = false;
            self.vad.reset();
        } else {
            self.deafened = false;
            if matches!(self.mode, VoiceMode::Muted) {
                self.mode = self.last_active_mode;
            }
        }
    }

    pub fn set_deafened(&mut self, deafened: bool) {
        self.deafened = deafened;
        if deafened {
            self.ptt_held = false;
            self.vad.reset();
        }
    }

    pub fn set_ptt_held(&mut self, held: bool) {
        self.ptt_held = held && !self.deafened;
    }

    /// If a talkspurt was active and capture just became disallowed (e.g. user
    /// muted, deafened, or released PTT while no new mic frame has arrived yet),
    /// emit a single end-of-talkspurt marker and clear local speaking state.
    pub fn poll_pending_end_of_talkspurt(&mut self) -> bool {
        let disallowed = self.is_muted()
            || (matches!(self.mode, VoiceMode::PushToTalk) && !self.ptt_held);
        if self.in_talkspurt && disallowed {
            self.in_talkspurt = false;
            self.smoothed_level = 0.0;
            true
        } else {
            false
        }
    }

    /// Evaluate one 20 ms 16 kHz mono capture frame.
    pub fn evaluate(&mut self, pcm: &[i16]) -> CaptureDecision {
        let rms = pcm_rms(pcm);
        let should_send = match self.mode {
            VoiceMode::Muted => false,
            _ if self.deafened => false,
            VoiceMode::PushToTalk => self.ptt_held,
            VoiceMode::OpenMic => self.vad.process_rms(rms),
        };

        if should_send {
            self.in_talkspurt = true;
            self.smoothed_level = smooth_level(self.smoothed_level, rms);
            CaptureDecision::Transmit
        } else if self.in_talkspurt {
            self.in_talkspurt = false;
            self.smoothed_level = 0.0;
            CaptureDecision::EndOfTalkspurt
        } else {
            self.smoothed_level = 0.0;
            CaptureDecision::Silent
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::codec::VOICE_FRAME_SAMPLES;

    fn constant_pcm(amplitude: i16) -> [i16; VOICE_FRAME_SAMPLES] {
        [amplitude; VOICE_FRAME_SAMPLES]
    }

    #[test]
    fn defaults_to_muted_with_zero_packets_and_closed_mic() {
        let mut gate = CaptureGate::default();
        assert_eq!(gate.mode(), VoiceMode::Muted);
        assert!(gate.is_muted());
        assert!(!gate.wants_mic_open());
        let loud = constant_pcm(16_000);
        for _ in 0..20 {
            assert_eq!(gate.evaluate(&loud), CaptureDecision::Silent);
            assert!(!gate.is_speaking());
            assert_eq!(gate.level(), 0.0);
        }
    }

    #[test]
    fn vad_gate_opens_holds_hangover_and_closes_cleanly() {
        let mut gate = CaptureGate::new(VadConfig {
            open_threshold: 0.05,
            close_threshold: 0.03,
            hangover_frames: 3,
        });
        gate.set_mode(VoiceMode::OpenMic);
        assert!(gate.wants_mic_open());

        // Below open threshold stays silent (breathing/keyboard floor).
        let floor = constant_pcm(500); // ~0.015 RMS
        assert_eq!(gate.evaluate(&floor), CaptureDecision::Silent);
        assert!(!gate.is_speaking());

        // Loud speech opens the gate.
        let speech = constant_pcm(5_000); // ~0.15 RMS
        assert_eq!(gate.evaluate(&speech), CaptureDecision::Transmit);
        assert!(gate.is_speaking());
        assert!(gate.level() > 0.0);

        // Hangover keeps transmitting for 3 quiet frames.
        let quiet = constant_pcm(0);
        for _ in 0..3 {
            assert_eq!(gate.evaluate(&quiet), CaptureDecision::Transmit);
        }
        // Frame after hangover closes the talkspurt cleanly.
        assert_eq!(gate.evaluate(&quiet), CaptureDecision::EndOfTalkspurt);
        assert!(!gate.is_speaking());
        // Subsequent quiet frames emit zero packets.
        assert_eq!(gate.evaluate(&quiet), CaptureDecision::Silent);
    }

    #[test]
    fn ptt_gates_strictly_on_hold_and_emits_end_of_talkspurt_on_release() {
        let mut gate = CaptureGate::default();
        gate.set_mode(VoiceMode::PushToTalk);
        assert!(gate.wants_mic_open());

        let loud = constant_pcm(12_000);
        assert_eq!(gate.evaluate(&loud), CaptureDecision::Silent);

        gate.set_ptt_held(true);
        assert_eq!(gate.evaluate(&loud), CaptureDecision::Transmit);
        assert!(gate.is_speaking());

        gate.set_ptt_held(false);
        assert_eq!(gate.evaluate(&loud), CaptureDecision::EndOfTalkspurt);
        assert!(!gate.is_speaking());
        assert_eq!(gate.evaluate(&loud), CaptureDecision::Silent);
    }

    #[test]
    fn deafen_guarantees_zero_outbound_packets_even_in_open_mic() {
        let mut gate = CaptureGate::default();
        gate.set_mode(VoiceMode::OpenMic);
        gate.set_deafened(true);
        assert!(gate.is_muted());
        assert!(gate.is_deafened());
        assert!(!gate.wants_mic_open());

        let loud = constant_pcm(20_000);
        for _ in 0..10 {
            assert_eq!(gate.evaluate(&loud), CaptureDecision::Silent);
        }
    }
}

//! Built-in online room voice engine: pure-Rust 16 kHz wideband mono IMA-ADPCM
//! codec, RMS VAD gate with hangover, per-peer jitter buffer, multi-peer mixer,
//! and lazy privacy-first `cpal` host audio I/O.
//!
//! Runs 100% off the guest emulation / lockstep thread and never interacts with
//! `CpalBackend` game audio underrun counters, save states, or RDRAM digests.

pub mod codec;
pub mod io;
pub mod jitter;
pub mod mixer;
pub mod vad;

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

pub use codec::{
    IMA_ADPCM_HEADER_BYTES, IMA_ADPCM_PAYLOAD_BYTES, ImaAdpcmEncoder, VOICE_FRAME_MS,
    VOICE_FRAME_SAMPLES, VOICE_MAX_PACKETS_PER_SEC, VOICE_SAMPLE_RATE_HZ, VoiceCodecError,
    VoiceCodecId, decode_frame, decode_ima_adpcm_frame,
};
pub use io::{VoiceAudioIo, list_input_devices};
pub use jitter::{JITTER_MAX_FRAMES, JITTER_TARGET_FRAMES, PeerJitterBuffer};
pub use mixer::{
    CaptureDownsampler, MAX_PEER_VOLUME, PeerVoiceStatus, PlayoutUpsampler, VoiceMixer,
};
pub use vad::{CaptureDecision, CaptureGate, VadConfig, VadGate, VoiceMode, pcm_rms, smooth_level};

/// Wire flag indicating an empty end-of-talkspurt marker packet.
pub const VOICE_FLAG_END_OF_TALKSPURT: u8 = 0x01;

/// Encoded 20 ms voice packet exchanged with room transport.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodedVoicePacket {
    pub codec: VoiceCodecId,
    pub flags: u8,
    pub seq: u16,
    pub timestamp_samples: u32,
    pub payload: Vec<u8>,
}

impl EncodedVoicePacket {
    pub const fn is_end_of_talkspurt(&self) -> bool {
        (self.flags & VOICE_FLAG_END_OF_TALKSPURT) != 0
    }
}

/// Snapshot of local + per-peer voice engine state for UI display.
#[derive(Clone, Debug, PartialEq)]
pub struct VoiceEngineSnapshot {
    pub mode: VoiceMode,
    pub muted: bool,
    pub deafened: bool,
    pub ptt_active: bool,
    pub local_speaking: bool,
    pub local_level: f32,
    pub peers: BTreeMap<u8, PeerVoiceStatus>,
}

/// Pure-Rust, hardware-independent room voice core.
///
/// Can be driven directly with synthetic 16 kHz PCM in tests (zero hardware
/// audio required) or wrapped in [`LiveVoiceEngine`] with lazy `cpal` I/O.
#[derive(Clone, Debug)]
pub struct VoiceEngine {
    gate: CaptureGate,
    encoder: ImaAdpcmEncoder,
    mixer: VoiceMixer,
    capture_pcm: VecDeque<i16>,
    outbound: VecDeque<EncodedVoicePacket>,
    next_seq: u16,
    timestamp_samples: u32,
}

impl Default for VoiceEngine {
    fn default() -> Self {
        Self::new(VadConfig::default())
    }
}

impl VoiceEngine {
    pub fn new(vad_config: VadConfig) -> Self {
        Self {
            gate: CaptureGate::new(vad_config),
            encoder: ImaAdpcmEncoder::new(),
            mixer: VoiceMixer::new(),
            capture_pcm: VecDeque::with_capacity(VOICE_FRAME_SAMPLES * 4),
            outbound: VecDeque::with_capacity(8),
            next_seq: 0,
            timestamp_samples: 0,
        }
    }

    pub const fn mode(&self) -> VoiceMode {
        self.gate.mode()
    }

    pub const fn is_muted(&self) -> bool {
        self.gate.is_muted()
    }

    pub const fn is_deafened(&self) -> bool {
        self.gate.is_deafened()
    }

    pub const fn wants_mic_open(&self) -> bool {
        self.gate.wants_mic_open()
    }

    pub fn set_mode(&mut self, mode: VoiceMode) {
        self.gate.set_mode(mode);
        self.mixer.set_deafened(self.gate.is_deafened());
        self.flush_pending_eot();
        if !self.gate.wants_mic_open() {
            self.capture_pcm.clear();
        }
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.gate.set_muted(muted);
        self.mixer.set_deafened(self.gate.is_deafened());
        self.flush_pending_eot();
        if !self.gate.wants_mic_open() {
            self.capture_pcm.clear();
        }
    }

    pub fn set_deafened(&mut self, deafened: bool) {
        self.gate.set_deafened(deafened);
        self.mixer.set_deafened(deafened);
        self.flush_pending_eot();
        if deafened {
            self.capture_pcm.clear();
        }
    }

    pub fn set_ptt_held(&mut self, held: bool) {
        self.gate.set_ptt_held(held);
        self.flush_pending_eot();
    }

    pub fn set_peer_muted(&mut self, peer_id: u8, muted: bool) {
        self.mixer.set_peer_muted(peer_id, muted);
    }

    pub fn set_peer_volume(&mut self, peer_id: u8, volume: f32) {
        self.mixer.set_peer_volume(peer_id, volume);
    }

    pub fn reset_peer_jitter(&mut self, peer_id: u8) {
        self.mixer.reset_peer_jitter(peer_id);
    }

    pub fn peer_left(&mut self, peer_id: u8) {
        self.mixer.peer_left(peer_id);
    }

    /// Feed captured 16 kHz mono PCM samples (from host mic or synthetic test
    /// source) and encode any complete 20 ms frames admitted by the capture gate.
    pub fn push_capture_pcm(&mut self, samples: &[i16]) {
        if !self.gate.wants_mic_open() {
            self.capture_pcm.clear();
            self.flush_pending_eot();
            return;
        }
        // Cap buffered capture backlog so lag never builds up.
        const MAX_CAPTURE_BACKLOG: usize = VOICE_FRAME_SAMPLES * 8;
        self.capture_pcm.extend(samples.iter().copied());
        while self.capture_pcm.len() > MAX_CAPTURE_BACKLOG {
            self.capture_pcm.pop_front();
        }

        while self.capture_pcm.len() >= VOICE_FRAME_SAMPLES {
            let mut frame = [0i16; VOICE_FRAME_SAMPLES];
            for dst in &mut frame {
                *dst = self.capture_pcm.pop_front().unwrap_or(0);
            }
            match self.gate.evaluate(&frame) {
                CaptureDecision::Silent => {}
                CaptureDecision::Transmit => {
                    let payload = self.encoder.encode_frame(&frame).to_vec();
                    self.push_outbound_packet(0, payload);
                }
                CaptureDecision::EndOfTalkspurt => {
                    self.encoder.reset();
                    self.push_outbound_packet(VOICE_FLAG_END_OF_TALKSPURT, Vec::new());
                }
            }
            self.timestamp_samples = self
                .timestamp_samples
                .wrapping_add(VOICE_FRAME_SAMPLES as u32);
        }
    }

    /// Drain up to `max_packets` outbound encoded voice packets.
    pub fn drain_outbound(&mut self, max_packets: usize) -> Vec<EncodedVoicePacket> {
        let count = self.outbound.len().min(max_packets);
        self.outbound.drain(..count).collect()
    }

    /// Ingest an encoded voice packet received from `peer_id`.
    ///
    /// Invalid or corrupt packets return `Err(VoiceCodecError)` and are ignored
    /// cleanly without affecting other peers.
    pub fn receive_packet(
        &mut self,
        peer_id: u8,
        packet: &EncodedVoicePacket,
    ) -> Result<(), VoiceCodecError> {
        if packet.is_end_of_talkspurt() {
            self.mixer.mark_end_of_talkspurt(peer_id);
            return Ok(());
        }
        let decoded = decode_frame(packet.codec, &packet.payload)?;
        self.mixer.push_decoded(peer_id, packet.seq, decoded);
        Ok(())
    }

    /// Mix and advance one 20 ms 16 kHz mono output frame across all remote peers.
    pub fn render_mixed_frame(&mut self) -> [f32; VOICE_FRAME_SAMPLES] {
        self.mixer.mix_frame()
    }

    pub fn snapshot(&self) -> VoiceEngineSnapshot {
        VoiceEngineSnapshot {
            mode: self.gate.mode(),
            muted: self.gate.is_muted(),
            deafened: self.gate.is_deafened(),
            ptt_active: self.gate.is_ptt_held(),
            local_speaking: self.gate.is_speaking(),
            local_level: self.gate.level(),
            peers: self.mixer.all_peer_statuses(),
        }
    }

    fn flush_pending_eot(&mut self) {
        if self.gate.poll_pending_end_of_talkspurt() {
            self.encoder.reset();
            self.push_outbound_packet(VOICE_FLAG_END_OF_TALKSPURT, Vec::new());
        }
    }

    fn push_outbound_packet(&mut self, flags: u8, payload: Vec<u8>) {
        const MAX_OUTBOUND_QUEUE: usize = 8;
        if self.outbound.len() >= MAX_OUTBOUND_QUEUE {
            self.outbound.pop_front();
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.outbound.push_back(EncodedVoicePacket {
            codec: VoiceCodecId::ImaAdpcm16kMono,
            flags,
            seq,
            timestamp_samples: self.timestamp_samples,
            payload,
        });
    }
}

/// Live desktop voice engine pairing [`VoiceEngine`] with asynchronous `cpal`
/// host audio I/O and 20 ms playout pacing.
pub struct LiveVoiceEngine {
    engine: VoiceEngine,
    io: VoiceAudioIo,
    capture_scratch: Vec<i16>,
    next_mix_due: Instant,
}

const MIX_FRAME_PERIOD: Duration = Duration::from_millis(VOICE_FRAME_MS as u64);

impl Default for LiveVoiceEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveVoiceEngine {
    pub fn new() -> Self {
        Self::from_io(VoiceAudioIo::new())
    }

    fn from_io(io: VoiceAudioIo) -> Self {
        Self {
            engine: VoiceEngine::default(),
            io,
            capture_scratch: Vec::with_capacity(VOICE_FRAME_SAMPLES * 4),
            next_mix_due: Instant::now(),
        }
    }

    pub fn engine(&self) -> &VoiceEngine {
        &self.engine
    }

    pub fn engine_mut(&mut self) -> &mut VoiceEngine {
        &mut self.engine
    }

    pub fn set_mode(&mut self, mode: VoiceMode) {
        self.engine.set_mode(mode);
        self.io.reset_capture_backoff();
        self.io.sync_capture(self.engine.wants_mic_open());
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.engine.set_muted(muted);
        if !muted {
            self.io.reset_capture_backoff();
        }
        self.io.sync_capture(self.engine.wants_mic_open());
    }

    pub fn set_deafened(&mut self, deafened: bool) {
        self.engine.set_deafened(deafened);
        if !deafened {
            self.io.reset_capture_backoff();
        }
        self.io.sync_capture(self.engine.wants_mic_open());
    }

    pub fn set_ptt_held(&mut self, held: bool) {
        self.engine.set_ptt_held(held);
        self.io.sync_capture(self.engine.wants_mic_open());
    }

    pub fn set_peer_muted(&mut self, peer_id: u8, muted: bool) {
        self.engine.set_peer_muted(peer_id, muted);
    }

    pub fn set_peer_volume(&mut self, peer_id: u8, volume: f32) {
        self.engine.set_peer_volume(peer_id, volume);
    }

    pub fn set_input_device(&mut self, device: Option<String>) {
        self.io.set_input_device(device);
        self.io.sync_capture(self.engine.wants_mic_open());
    }

    /// Trigger an asynchronous background refresh of host input devices.
    pub fn refresh_input_devices(&mut self) {
        self.io.request_input_device_refresh();
    }

    pub fn peer_left(&mut self, peer_id: u8) {
        self.engine.peer_left(peer_id);
    }

    pub fn receive_packet(
        &mut self,
        peer_id: u8,
        packet: &EncodedVoicePacket,
    ) -> Result<(), VoiceCodecError> {
        self.engine.receive_packet(peer_id, packet)
    }

    /// Pump microphone capture and 20 ms peer playout mixing without blocking
    /// on audio hardware I/O, returning up to `max_packets` outbound packets.
    pub fn pump(&mut self, now: Instant, max_packets: usize) -> Vec<EncodedVoicePacket> {
        self.io.sync_capture(self.engine.wants_mic_open());
        if self.engine.wants_mic_open() {
            self.capture_scratch.clear();
            self.io.drain_capture_samples(&mut self.capture_scratch);
            if !self.capture_scratch.is_empty() {
                self.engine.push_capture_pcm(&self.capture_scratch);
            }
        }

        // Advance playout at 20 ms cadence (bounded to 3 frames/tick to prevent
        // catch-up bursts after host sleep).
        let mut mixed_steps = 0usize;
        while now >= self.next_mix_due && mixed_steps < 3 {
            self.next_mix_due += MIX_FRAME_PERIOD;
            mixed_steps += 1;
            let frame = self.engine.render_mixed_frame();
            let has_audio = frame.iter().any(|&s| s.abs() > 1e-6);
            self.io.push_playout_frame(&frame, has_audio);
        }
        if now > self.next_mix_due + MIX_FRAME_PERIOD * 4 {
            self.next_mix_due = now;
        }

        self.engine.drain_outbound(max_packets)
    }

    pub fn selected_input_device(&self) -> Option<&str> {
        self.io.selected_input_device()
    }

    pub fn available_input_devices(&self) -> &[String] {
        self.io.available_input_devices()
    }

    pub fn backend_status(&self) -> Option<&str> {
        self.io.status()
    }

    pub fn snapshot(&self) -> VoiceEngineSnapshot {
        self.engine.snapshot()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    fn sine_440_frame(frame_idx: usize) -> [i16; VOICE_FRAME_SAMPLES] {
        std::array::from_fn(|i| {
            let t = (frame_idx * VOICE_FRAME_SAMPLES + i) as f64 / f64::from(VOICE_SAMPLE_RATE_HZ);
            (14_000.0 * (TAU * 440.0 * t).sin()).round() as i16
        })
    }

    #[test]
    fn synthetic_pcm_end_to_end_between_two_engines() {
        let mut sender = VoiceEngine::default();
        let mut receiver = VoiceEngine::default();

        // Privacy default: muted sender emits zero packets.
        sender.push_capture_pcm(&sine_440_frame(0));
        assert!(sender.drain_outbound(8).is_empty());

        // Enable OpenMic on sender and stream 4 frames of 440 Hz tone.
        sender.set_mode(VoiceMode::OpenMic);
        for idx in 0..4 {
            sender.push_capture_pcm(&sine_440_frame(idx));
        }
        let packets = sender.drain_outbound(8);
        assert_eq!(packets.len(), 4);
        assert!(sender.snapshot().local_speaking);

        for pkt in &packets {
            receiver.receive_packet(0, pkt).unwrap();
        }
        let snap = receiver.snapshot();
        assert!(snap.peers[&0].speaking);
        assert!(snap.peers[&0].level > 0.0);

        let mixed = receiver.render_mixed_frame();
        let rms = (mixed.iter().map(|&s| s * s).sum::<f32>() / mixed.len() as f32).sqrt();
        assert!(rms > 0.15, "expected audible decoded 440 Hz tone, rms={rms}");

        // Peer mute silences playback and clears speaking immediately.
        receiver.set_peer_muted(0, true);
        assert!(!receiver.snapshot().peers[&0].speaking);
        let silenced = receiver.render_mixed_frame();
        assert!(silenced.iter().all(|&s| s == 0.0));
    }

    #[test]
    fn voice_audio_io_never_opens_mic_while_muted() {
        let mut io = VoiceAudioIo::new();
        io.sync_capture(false);
        let mut buf = Vec::new();
        io.drain_capture_samples(&mut buf);
        assert!(buf.is_empty());
        assert!(io.status().is_none());
    }

    #[test]
    fn live_voice_engine_pump_never_blocks_on_slow_backend() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        struct SlowBackend;
        impl io::VoiceIoBackend for SlowBackend {
            fn list_input_devices(&mut self) -> Vec<String> {
                std::thread::sleep(Duration::from_millis(150));
                vec!["Slow Mic".into()]
            }

            fn open_capture(
                &mut self,
                _preferred_name: Option<&str>,
                _queue: Arc<crossbeam_queue::ArrayQueue<i16>>,
            ) -> Result<io::OpenedCapture, io::VoiceIoError> {
                std::thread::sleep(Duration::from_millis(150));
                Err(io::VoiceIoError::TestFault("slow failure".into()))
            }

            fn open_playout(
                &mut self,
                _queue: Arc<crossbeam_queue::ArrayQueue<f32>>,
            ) -> Result<io::OpenedPlayout, io::VoiceIoError> {
                std::thread::sleep(Duration::from_millis(150));
                Ok(io::OpenedPlayout {
                    _stream: Box::new(DummyHandle),
                    failed: Arc::new(AtomicBool::new(false)),
                })
            }
        }
        struct DummyHandle;
        impl io::VoiceStreamHandle for DummyHandle {}

        let mut live = LiveVoiceEngine::from_io(VoiceAudioIo::with_backend(Box::new(SlowBackend)));
        let start = Instant::now();
        live.refresh_input_devices();
        live.set_mode(VoiceMode::OpenMic);
        let out = live.pump(Instant::now(), 4);
        assert!(out.is_empty());
        assert!(
            start.elapsed() < Duration::from_millis(30),
            "LiveVoiceEngine::pump blocked for {:?}",
            start.elapsed()
        );
    }
}

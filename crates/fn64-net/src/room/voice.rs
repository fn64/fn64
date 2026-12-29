//! Online room voice wire frames, control commands, snapshot state, host seam,
//! and outbound relay rate-budget guard.

use super::message::MemberId;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

/// Upper bound on any encoded voice payload in bytes.
pub const MAX_VOICE_PAYLOAD_BYTES: usize = 512;
/// Wire flag for an empty end-of-talkspurt marker packet.
pub const VOICE_FLAG_END_OF_TALKSPURT: u8 = 0x01;
/// Maximum outbound voice packets per second (20 ms cadence = 50 pkt/s).
pub const VOICE_MAX_PACKETS_PER_SEC: usize = 50;
/// Safe outbound relay budget for voice admission (leaving headroom below
/// `infra/fn64-relay`'s `MAX_MSGS_PER_SEC = 240` for lockstep & control frames
/// even during match-start bursts).
pub const RELAY_VOICE_SAFE_BUDGET_PER_SEC: usize = 190;
/// Exact payload size for 20 ms 16 kHz wideband mono IMA-ADPCM.
pub const IMA_ADPCM_16K_MONO_PAYLOAD_BYTES: usize = 164;

/// Wire codec tag inside [`VoiceFrame`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum VoiceCodecId {
    ImaAdpcm16kMono = 1,
}

impl VoiceCodecId {
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::ImaAdpcm16kMono),
            _ => None,
        }
    }

    pub const fn expected_payload_bytes(self) -> usize {
        match self {
            Self::ImaAdpcm16kMono => IMA_ADPCM_16K_MONO_PAYLOAD_BYTES,
        }
    }
}

/// One encoded 20 ms voice packet relayed inside `RoomMessage::Voice`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceFrame {
    pub codec: VoiceCodecId,
    pub flags: u8,
    pub seq: u16,
    pub timestamp_samples: u32,
    pub payload: Vec<u8>,
}

impl VoiceFrame {
    pub const fn is_end_of_talkspurt(&self) -> bool {
        (self.flags & VOICE_FLAG_END_OF_TALKSPURT) != 0
    }

    pub const fn is_valid_header(codec: VoiceCodecId, flags: u8, payload_len: usize) -> bool {
        if (flags & !VOICE_FLAG_END_OF_TALKSPURT) != 0 {
            return false;
        }
        if (flags & VOICE_FLAG_END_OF_TALKSPURT) != 0 {
            payload_len == 0
        } else {
            payload_len > 0
                && payload_len <= MAX_VOICE_PAYLOAD_BYTES
                && payload_len == codec.expected_payload_bytes()
        }
    }

    pub fn is_valid(&self) -> bool {
        Self::is_valid_header(self.codec, self.flags, self.payload.len())
    }
}

/// Local microphone transmission mode. Defaults strictly to [`Self::Muted`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VoiceMode {
    #[default]
    Muted,
    PushToTalk,
    OpenMic,
}

/// Voice controls accepted by [`super::RoomClient`] locally or over `RoomLink`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VoiceCommand {
    SetMode(VoiceMode),
    SetMuted(bool),
    SetDeafened(bool),
    SetPushToTalk(bool),
    SetPeerMuted { member: MemberId, muted: bool },
    /// Per-peer volume in percent (`0..=200`, where `100` = `1.0x`).
    SetPeerVolumePercent { member: MemberId, volume_pct: u16 },
    /// Preferred capture device name (`None` = system default).
    SetInputDevice(Option<String>),
    /// Explicitly refresh the list of host capture devices off-thread.
    RefreshInputDevices,
}

/// Per-peer voice indicators & local mix settings published in [`VoiceView`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoicePeerView {
    pub speaking: bool,
    /// Smoothed RMS meter level in `0..=100`.
    pub level_pct: u8,
    pub muted: bool,
    /// Per-peer gain in percent (`0..=200`).
    pub volume_pct: u16,
}

impl Default for VoicePeerView {
    fn default() -> Self {
        Self {
            speaking: false,
            level_pct: 0,
            muted: false,
            volume_pct: 100,
        }
    }
}

impl VoicePeerView {
    pub fn level(self) -> f32 {
        f32::from(self.level_pct.min(100)) / 100.0
    }

    pub fn volume(self) -> f32 {
        f32::from(self.volume_pct.min(200)) / 100.0
    }
}

/// Complete room voice snapshot carried inside [`super::RoomView`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceView {
    pub mode: VoiceMode,
    pub muted: bool,
    pub deafened: bool,
    pub ptt_active: bool,
    pub local_speaking: bool,
    /// Smoothed local mic RMS meter level in `0..=100`.
    pub local_level_pct: u8,
    pub input_device: Option<String>,
    pub input_devices: Vec<String>,
    pub status: Option<String>,
    pub peers: BTreeMap<MemberId, VoicePeerView>,
}

impl Default for VoiceView {
    fn default() -> Self {
        Self {
            mode: VoiceMode::Muted,
            muted: true,
            deafened: false,
            ptt_active: false,
            local_speaking: false,
            local_level_pct: 0,
            input_device: None,
            input_devices: Vec::new(),
            status: None,
            peers: BTreeMap::new(),
        }
    }
}

impl VoiceView {
    pub fn local_level(&self) -> f32 {
        f32::from(self.local_level_pct.min(100)) / 100.0
    }

    pub fn peer(&self, id: MemberId) -> VoicePeerView {
        self.peers.get(&id).copied().unwrap_or_default()
    }
}

/// Host-side voice engine seam owned by [`super::RoomClient`]'s thread.
///
/// Decouples `fn64-net` from host audio I/O (`cpal`) and enables deterministic
/// synthetic-PCM loopback tests without hardware microphones.
pub trait VoiceHost: Send {
    fn apply_command(&mut self, command: VoiceCommand);
    fn receive_frame(&mut self, from: MemberId, frame: VoiceFrame);
    /// Forget buffered speech and sequence history without changing local peer controls.
    fn reset_peer_jitter(&mut self, peer: MemberId);
    fn peer_left(&mut self, peer: MemberId);
    fn poll_outbound(&mut self, now: Instant, max_frames: usize) -> Vec<VoiceFrame>;
    fn snapshot(&mut self) -> VoiceView;
}

/// Headless no-op [`VoiceHost`] used by default when no audio host is attached.
/// Tracks control state locally and emits zero outbound packets.
#[derive(Default)]
pub struct NoopVoiceHost {
    view: VoiceView,
    last_active_mode: Option<VoiceMode>,
}

impl VoiceHost for NoopVoiceHost {
    fn apply_command(&mut self, command: VoiceCommand) {
        match command {
            VoiceCommand::SetMode(mode) => {
                if !matches!(mode, VoiceMode::Muted) {
                    self.last_active_mode = Some(mode);
                    self.view.deafened = false;
                }
                self.view.mode = mode;
                self.view.muted = matches!(mode, VoiceMode::Muted) || self.view.deafened;
                if self.view.muted {
                    self.view.ptt_active = false;
                }
            }
            VoiceCommand::SetMuted(muted) => {
                if muted {
                    if !matches!(self.view.mode, VoiceMode::Muted) {
                        self.last_active_mode = Some(self.view.mode);
                    }
                    self.view.mode = VoiceMode::Muted;
                    self.view.muted = true;
                    self.view.ptt_active = false;
                } else {
                    self.view.deafened = false;
                    self.view.mode = self.last_active_mode.unwrap_or(VoiceMode::PushToTalk);
                    self.view.muted = false;
                }
            }
            VoiceCommand::SetDeafened(deafened) => {
                self.view.deafened = deafened;
                self.view.muted = matches!(self.view.mode, VoiceMode::Muted) || deafened;
                if deafened {
                    self.view.ptt_active = false;
                }
            }
            VoiceCommand::SetPushToTalk(held) => {
                self.view.ptt_active = held && !self.view.deafened;
            }
            VoiceCommand::SetPeerMuted { member, muted } => {
                let peer = self.view.peers.entry(member).or_default();
                peer.muted = muted;
                if muted {
                    peer.speaking = false;
                    peer.level_pct = 0;
                }
            }
            VoiceCommand::SetPeerVolumePercent { member, volume_pct } => {
                self.view.peers.entry(member).or_default().volume_pct = volume_pct.min(200);
            }
            VoiceCommand::SetInputDevice(device) => {
                self.view.input_device = device;
            }
            VoiceCommand::RefreshInputDevices => {}
        }
    }

    fn receive_frame(&mut self, _from: MemberId, _frame: VoiceFrame) {}

    fn reset_peer_jitter(&mut self, _peer: MemberId) {}

    fn peer_left(&mut self, peer: MemberId) {
        self.view.peers.remove(&peer);
    }

    fn poll_outbound(&mut self, _now: Instant, _max_frames: usize) -> Vec<VoiceFrame> {
        Vec::new()
    }

    fn snapshot(&mut self) -> VoiceView {
        self.view.clone()
    }
}

/// Sliding 1-second outbound relay rate guard ensuring best-effort voice
/// traffic can never trip the relay's `MAX_MSGS_PER_SEC = 240` cutoff or
/// starve lockstep input/digest frames.
#[derive(Debug, Default)]
pub struct RelayRateBudget {
    all_tx: VecDeque<Instant>,
    voice_tx: VecDeque<Instant>,
    dropped_voice: u64,
}

impl RelayRateBudget {
    const WINDOW: Duration = Duration::from_secs(1);

    pub fn new() -> Self {
        Self::default()
    }

    fn prune(&mut self, now: Instant) {
        let cutoff = now.checked_sub(Self::WINDOW);
        if let Some(cutoff) = cutoff {
            while self.all_tx.front().is_some_and(|&t| t <= cutoff) {
                self.all_tx.pop_front();
            }
            while self.voice_tx.front().is_some_and(|&t| t <= cutoff) {
                self.voice_tx.pop_front();
            }
        }
    }

    /// Record a high-priority (control, match frame, boot save) relay send.
    pub fn record_priority_send(&mut self, now: Instant) {
        self.prune(now);
        self.all_tx.push_back(now);
    }

    /// Admit one best-effort voice frame if both the 50 pkt/s voice cap and
    /// the total safe relay ceiling allow it; otherwise drop it cleanly.
    pub fn try_admit_voice(&mut self, now: Instant) -> bool {
        self.prune(now);
        if self.voice_tx.len() >= VOICE_MAX_PACKETS_PER_SEC
            || self.all_tx.len() >= RELAY_VOICE_SAFE_BUDGET_PER_SEC
        {
            self.dropped_voice += 1;
            return false;
        }
        self.all_tx.push_back(now);
        self.voice_tx.push_back(now);
        true
    }

    pub fn dropped_voice(&self) -> u64 {
        self.dropped_voice
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_rate_budget_enforces_50_pps_and_reserves_lockstep_headroom() {
        let start = Instant::now();
        let mut budget = RelayRateBudget::new();

        // Voice alone caps cleanly at 50 pkt/s.
        for i in 0..60 {
            let admitted = budget.try_admit_voice(start + Duration::from_millis(i * 10));
            assert_eq!(admitted, i < VOICE_MAX_PACKETS_PER_SEC as u64);
        }
        assert_eq!(budget.dropped_voice(), 10);

        // After 1 second window rolls over, voice is admitted again — unless
        // priority lockstep frames already consumed the safe budget.
        let later = start + Duration::from_secs(2);
        for _ in 0..170 {
            budget.record_priority_send(later);
        }
        let mut admitted_under_load = 0;
        for _ in 0..50 {
            if budget.try_admit_voice(later) {
                admitted_under_load += 1;
            }
        }
        assert_eq!(admitted_under_load, RELAY_VOICE_SAFE_BUDGET_PER_SEC - 170);
    }
}

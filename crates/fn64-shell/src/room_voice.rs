//! Bridges `fn64-audio::voice::LiveVoiceEngine` to `fn64-net::room::VoiceHost`
//! for built-in online room voice chat.
//!
//! Runs exclusively on the room supervisor thread (never on the guest emulation
//! or lockstep thread) and degrades gracefully on headless/no-mic machines.

use std::collections::BTreeMap;
use std::time::Instant;

use fn64_audio::voice::{
    EncodedVoicePacket, LiveVoiceEngine, VoiceCodecId as AudioCodecId,
    VoiceMode as AudioVoiceMode,
};
use fn64_net::room::{
    MemberId, VoiceCodecId, VoiceCommand, VoiceFrame, VoiceHost, VoiceMode, VoicePeerView,
    VoiceView,
};

pub struct ShellVoiceHost {
    live: LiveVoiceEngine,
}

impl ShellVoiceHost {
    pub fn new() -> Self {
        Self {
            live: LiveVoiceEngine::new(),
        }
    }
}

impl Default for ShellVoiceHost {
    fn default() -> Self {
        Self::new()
    }
}

fn to_audio_mode(mode: VoiceMode) -> AudioVoiceMode {
    match mode {
        VoiceMode::Muted => AudioVoiceMode::Muted,
        VoiceMode::PushToTalk => AudioVoiceMode::PushToTalk,
        VoiceMode::OpenMic => AudioVoiceMode::OpenMic,
    }
}

fn from_audio_mode(mode: AudioVoiceMode) -> VoiceMode {
    match mode {
        AudioVoiceMode::Muted => VoiceMode::Muted,
        AudioVoiceMode::PushToTalk => VoiceMode::PushToTalk,
        AudioVoiceMode::OpenMic => VoiceMode::OpenMic,
    }
}

fn to_wire_codec(codec: AudioCodecId) -> VoiceCodecId {
    match codec {
        AudioCodecId::ImaAdpcm16kMono => VoiceCodecId::ImaAdpcm16kMono,
    }
}

fn to_audio_codec(codec: VoiceCodecId) -> AudioCodecId {
    match codec {
        VoiceCodecId::ImaAdpcm16kMono => AudioCodecId::ImaAdpcm16kMono,
    }
}

impl VoiceHost for ShellVoiceHost {
    fn apply_command(&mut self, command: VoiceCommand) {
        match command {
            VoiceCommand::SetMode(mode) => self.live.set_mode(to_audio_mode(mode)),
            VoiceCommand::SetMuted(muted) => self.live.set_muted(muted),
            VoiceCommand::SetDeafened(deafened) => self.live.set_deafened(deafened),
            VoiceCommand::SetPushToTalk(held) => self.live.set_ptt_held(held),
            VoiceCommand::SetPeerMuted { member, muted } => {
                self.live.set_peer_muted(member.0, muted);
            }
            VoiceCommand::SetPeerVolumePercent { member, volume_pct } => {
                self.live
                    .set_peer_volume(member.0, f32::from(volume_pct.min(200)) / 100.0);
            }
            VoiceCommand::SetInputDevice(device) => self.live.set_input_device(device),
            VoiceCommand::RefreshInputDevices => self.live.refresh_input_devices(),
        }
    }

    fn receive_frame(&mut self, from: MemberId, frame: VoiceFrame) {
        let packet = EncodedVoicePacket {
            codec: to_audio_codec(frame.codec),
            flags: frame.flags,
            seq: frame.seq,
            timestamp_samples: frame.timestamp_samples,
            payload: frame.payload,
        };
        let _ = self.live.receive_packet(from.0, &packet);
    }

    fn reset_peer_jitter(&mut self, peer: MemberId) {
        self.live.engine_mut().reset_peer_jitter(peer.0);
    }

    fn peer_left(&mut self, peer: MemberId) {
        self.live.peer_left(peer.0);
    }

    fn poll_outbound(&mut self, now: Instant, max_frames: usize) -> Vec<VoiceFrame> {
        self.live
            .pump(now, max_frames)
            .into_iter()
            .map(|pkt| VoiceFrame {
                codec: to_wire_codec(pkt.codec),
                flags: pkt.flags,
                seq: pkt.seq,
                timestamp_samples: pkt.timestamp_samples,
                payload: pkt.payload,
            })
            .collect()
    }

    fn snapshot(&mut self) -> VoiceView {
        let snap = self.live.snapshot();
        let peers: BTreeMap<MemberId, VoicePeerView> = snap
            .peers
            .into_iter()
            .map(|(id, peer)| {
                (
                    MemberId(id),
                    VoicePeerView {
                        speaking: peer.speaking,
                        level_pct: (peer.level.clamp(0.0, 1.0) * 100.0).round() as u8,
                        muted: peer.muted,
                        volume_pct: (peer.volume.clamp(0.0, 2.0) * 100.0).round() as u16,
                    },
                )
            })
            .collect();
        VoiceView {
            mode: from_audio_mode(snap.mode),
            muted: snap.muted,
            deafened: snap.deafened,
            ptt_active: snap.ptt_active,
            local_speaking: snap.local_speaking,
            local_level_pct: (snap.local_level.clamp(0.0, 1.0) * 100.0).round() as u8,
            input_device: self.live.selected_input_device().map(ToOwned::to_owned),
            input_devices: self.live.available_input_devices().to_vec(),
            status: self.live.backend_status().map(ToOwned::to_owned),
            peers,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_voice_host_starts_muted_and_tracks_controls_without_mic_hardware() {
        let mut host = ShellVoiceHost::new();
        let initial = host.snapshot();
        assert_eq!(initial.mode, VoiceMode::Muted);
        assert!(initial.muted);
        assert!(!initial.deafened);

        // Zero packets emitted while muted.
        assert!(host.poll_outbound(Instant::now(), 4).is_empty());

        host.apply_command(VoiceCommand::SetPeerMuted {
            member: MemberId(2),
            muted: true,
        });
        host.apply_command(VoiceCommand::SetPeerVolumePercent {
            member: MemberId(2),
            volume_pct: 150,
        });
        host.apply_command(VoiceCommand::SetDeafened(true));
        host.reset_peer_jitter(MemberId(2));

        let snap = host.snapshot();
        assert!(snap.deafened);
        assert!(snap.muted);
        assert!(snap.peer(MemberId(2)).muted);
        assert_eq!(snap.peer(MemberId(2)).volume_pct, 150);
    }
}

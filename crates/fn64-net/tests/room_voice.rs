//! End-to-end 2-peer and 4-peer loopback room voice relay tests over
//! `fn64-relay-local` `RoomClient` using pure synthetic PCM (zero hardware
//! audio required), including per-peer mute, deafen, and concurrent 4-peer
//! lockstep input/digest verification.

use fn64_audio::voice::{
    EncodedVoicePacket, VOICE_FRAME_MS, VOICE_FRAME_SAMPLES, VOICE_SAMPLE_RATE_HZ,
    VoiceCodecId as AudioCodecId, VoiceEngine, VoiceMode as AudioVoiceMode,
};
use fn64_net::room::{
    BootSave, GameHost, GameRef, GameTitle, Hex, Invite, MatchPhase, MemberId, RomStatus,
    RoomClient, RoomCommand, RoomConfig, RoomLinkClient, RoomTarget, RoomView, RunnerSpec,
    SaveKind, Seat, VoiceCodecId, VoiceCommand, VoiceFrame, VoiceHost, VoiceMode, VoicePeerView,
    VoiceView,
};
use fn64_net::{SaveTypeMode, SemanticIdentity};
use fn64_relay_local::{LocalRelayServer, RelayConfig};
use fn64_runtime::multiplayer::transport::{
    LoopbackUdpTransport, UdpRetryPolicy, UdpTransportError, UdpTransportEvent,
};
use fn64_runtime::multiplayer::wire::{
    HandshakeConfig, NETPLAY_PROTOCOL_VERSION, NetplayPeer, PortOwnership, SimulationPolicyDigest,
};
use fn64_runtime::multiplayer::{InputPollRequest, LockstepDigestTracker, LockstepPollDigest};
use fn64_runtime::{
    ContInput, ControllerInputSource, ControllerPollOrdinal, ControllerPort, ControllerPortSet,
    InputBundle, InputDelay, NetplaySessionId, SimulationStateDigest, TvType,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::f64::consts::TAU;
use std::net::UdpSocket;
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const ROM: [u8; 32] = [0x6B; 32];
const VOICE_RUNNER_JOB: &str = "ROOM_VOICE_TEST_RUNNER_JOB";
const SOON: Duration = Duration::from_secs(30);

fn until(what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + limit;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting: {what}");
        std::thread::sleep(Duration::from_millis(5));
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

/// Shared synthetic voice probe attached to a `RoomClient` so tests can inject
/// 440 Hz / 880 Hz PCM and inspect decoded mixed output with zero hardware I/O.
struct SyntheticVoiceHandle {
    tone_hz: Arc<Mutex<Option<f64>>>,
    mixed_samples: Arc<Mutex<Vec<f32>>>,
    seq_offset: Arc<AtomicU16>,
    outbound_packets: Arc<AtomicU64>,
    inbound_packets: Arc<AtomicU64>,
}

impl SyntheticVoiceHandle {
    fn set_tone_hz(&self, hz: Option<f64>) {
        *self.tone_hz.lock().unwrap() = hz;
    }

    fn clear_mixed(&self) {
        self.mixed_samples.lock().unwrap().clear();
    }

    fn take_mixed(&self) -> Vec<f32> {
        std::mem::take(&mut *self.mixed_samples.lock().unwrap())
    }

    fn outbound_packets(&self) -> u64 {
        self.outbound_packets.load(Ordering::Acquire)
    }

    fn inbound_packets(&self) -> u64 {
        self.inbound_packets.load(Ordering::Acquire)
    }
}

struct SyntheticVoiceHost {
    engine: VoiceEngine,
    tone_hz: Arc<Mutex<Option<f64>>>,
    mixed_samples: Arc<Mutex<Vec<f32>>>,
    seq_offset: Arc<AtomicU16>,
    outbound_packets: Arc<AtomicU64>,
    inbound_packets: Arc<AtomicU64>,
    sample_cursor: usize,
    next_tick: Instant,
}

impl SyntheticVoiceHost {
    fn pair() -> (Self, SyntheticVoiceHandle) {
        let tone_hz = Arc::new(Mutex::new(None));
        let mixed_samples = Arc::new(Mutex::new(Vec::new()));
        let seq_offset = Arc::new(AtomicU16::new(0));
        let outbound_packets = Arc::new(AtomicU64::new(0));
        let inbound_packets = Arc::new(AtomicU64::new(0));
        let host = Self {
            engine: VoiceEngine::default(),
            tone_hz: Arc::clone(&tone_hz),
            mixed_samples: Arc::clone(&mixed_samples),
            seq_offset: Arc::clone(&seq_offset),
            outbound_packets: Arc::clone(&outbound_packets),
            inbound_packets: Arc::clone(&inbound_packets),
            sample_cursor: 0,
            next_tick: Instant::now(),
        };
        let handle = SyntheticVoiceHandle {
            tone_hz,
            mixed_samples,
            seq_offset,
            outbound_packets,
            inbound_packets,
        };
        (host, handle)
    }
}

impl VoiceHost for SyntheticVoiceHost {
    fn apply_command(&mut self, command: VoiceCommand) {
        match command {
            VoiceCommand::SetMode(mode) => self.engine.set_mode(to_audio_mode(mode)),
            VoiceCommand::SetMuted(muted) => self.engine.set_muted(muted),
            VoiceCommand::SetDeafened(deafened) => self.engine.set_deafened(deafened),
            VoiceCommand::SetPushToTalk(held) => self.engine.set_ptt_held(held),
            VoiceCommand::SetPeerMuted { member, muted } => {
                self.engine.set_peer_muted(member.0, muted);
            }
            VoiceCommand::SetPeerVolumePercent { member, volume_pct } => {
                self.engine
                    .set_peer_volume(member.0, f32::from(volume_pct.min(200)) / 100.0);
            }
            VoiceCommand::SetInputDevice(_) | VoiceCommand::RefreshInputDevices => {}
        }
    }

    fn receive_frame(&mut self, from: MemberId, frame: VoiceFrame) {
        self.inbound_packets.fetch_add(1, Ordering::AcqRel);
        let packet = EncodedVoicePacket {
            codec: to_audio_codec(frame.codec),
            flags: frame.flags,
            seq: frame.seq,
            timestamp_samples: frame.timestamp_samples,
            payload: frame.payload,
        };
        let _ = self.engine.receive_packet(from.0, &packet);
    }

    fn reset_peer_jitter(&mut self, peer: MemberId) {
        self.engine.reset_peer_jitter(peer.0);
    }

    fn peer_left(&mut self, peer: MemberId) {
        self.engine.peer_left(peer.0);
    }

    fn poll_outbound(&mut self, now: Instant, max_frames: usize) -> Vec<VoiceFrame> {
        let period = Duration::from_millis(VOICE_FRAME_MS as u64);
        let mut steps = 0;
        while now >= self.next_tick && steps < 3 {
            self.next_tick += period;
            steps += 1;

            let tone = *self.tone_hz.lock().unwrap();
            let mut pcm = [0i16; VOICE_FRAME_SAMPLES];
            if let Some(hz) = tone {
                for (i, dst) in pcm.iter_mut().enumerate() {
                    let t =
                        (self.sample_cursor + i) as f64 / f64::from(VOICE_SAMPLE_RATE_HZ);
                    *dst = (14_000.0 * (TAU * hz * t).sin()).round() as i16;
                }
            }
            self.sample_cursor += VOICE_FRAME_SAMPLES;
            self.engine.push_capture_pcm(&pcm);

            let mixed = self.engine.render_mixed_frame();
            let mut buf = self.mixed_samples.lock().unwrap();
            buf.extend_from_slice(&mixed);
            if buf.len() > VOICE_SAMPLE_RATE_HZ as usize * 4 {
                let excess = buf.len() - VOICE_SAMPLE_RATE_HZ as usize * 4;
                buf.drain(..excess);
            }
        }
        if now > self.next_tick + period * 4 {
            self.next_tick = now;
        }

        let packets: Vec<VoiceFrame> = self
            .engine
            .drain_outbound(max_frames)
            .into_iter()
            .map(|pkt| VoiceFrame {
                codec: to_wire_codec(pkt.codec),
                flags: pkt.flags,
                seq: pkt.seq.wrapping_add(self.seq_offset.load(Ordering::Acquire)),
                timestamp_samples: pkt.timestamp_samples,
                payload: pkt.payload,
            })
            .collect();
        self.outbound_packets
            .fetch_add(packets.len() as u64, Ordering::AcqRel);
        packets
    }

    fn snapshot(&mut self) -> VoiceView {
        let snap = self.engine.snapshot();
        let peers: BTreeMap<MemberId, VoicePeerView> = snap
            .peers
            .into_iter()
            .map(|(id, p)| {
                (
                    MemberId(id),
                    VoicePeerView {
                        speaking: p.speaking,
                        level_pct: (p.level.clamp(0.0, 1.0) * 100.0).round() as u8,
                        muted: p.muted,
                        volume_pct: (p.volume.clamp(0.0, 2.0) * 100.0).round() as u16,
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
            input_device: None,
            input_devices: Vec::new(),
            status: None,
            peers,
        }
    }
}

/// Normalized DFT magnitude at `target_hz` for verifying decoded 440 Hz tone.
fn tone_magnitude(samples: &[f32], target_hz: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut re = 0.0f64;
    let mut im = 0.0f64;
    for (i, &s) in samples.iter().enumerate() {
        let angle = TAU * target_hz * (i as f64) / f64::from(VOICE_SAMPLE_RATE_HZ);
        re += f64::from(s) * angle.cos();
        im += f64::from(s) * angle.sin();
    }
    (re * re + im * im).sqrt() / samples.len() as f64
}

fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|&s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
}

struct NoopGames;

impl GameHost for NoopGames {
    fn boot_saves(&mut self, _rom_sha256: [u8; 32]) -> std::io::Result<Vec<BootSave>> {
        Ok(Vec::new())
    }

    fn launch(&mut self, _spec: &RunnerSpec) -> std::io::Result<Child> {
        Err(std::io::Error::other("unused in lobby voice test"))
    }
}

#[test]
fn voice_survives_public_discovery_and_private_invites_and_stops_on_kick() {
    use fn64_net::fingerprint::SIMULATION_PROTOCOL_VERSION;
    use fn64_net::room::{
        fetch_public_rooms, match_rooms_to_library, LobbyFilter, PublicListingMeta,
    };

    for private in [false, true] {
        let relay =
            LocalRelayServer::bind("127.0.0.1:0".parse().unwrap(), RelayConfig::default()).unwrap();
        let url = relay.ws_base_url();
        let open = |target, voice| {
            RoomClient::open_with_voice(
                RoomConfig {
                    relay_url: url.clone(),
                    target,
                    name: None,
                },
                Box::new(NoopGames),
                Box::new(voice),
                || {},
            )
            .unwrap()
        };
        let (receiver, received) = SyntheticVoiceHost::pair();
        let host = open(RoomTarget::Create {
            private,
            public_listing: (!private).then(|| PublicListingMeta::new(Some(ROM)).with_voice_enabled(true)),
        }, receiver);
        until("host visibility", SOON, || host.view().is_open() && host.view().public_listed != private);
        let listings = fetch_public_rooms(&url, &LobbyFilter::default()).unwrap();
        let invite = if private {
            assert!(listings.is_empty());
            let invite = Invite::parse(&host.view().invite).unwrap();
            assert!(invite.e2ee_secret.is_some() && invite.join_key.is_some());
            invite
        } else {
            let matches = match_rooms_to_library(&listings, [ROM], SIMULATION_PROTOCOL_VERSION);
            assert_eq!(matches.len(), 1);
            assert!(matches[0].voice_enabled);
            matches[0].invite(Some(url.clone())).unwrap()
        };
        let (sender, sent) = SyntheticVoiceHost::pair();
        let guest = open(RoomTarget::Join(invite), sender);
        until("authenticated roster", SOON, || guest.view().members.len() == 2);
        let member = guest.view().me;
        sent.set_tone_hz(Some(440.0));
        guest.command(RoomCommand::Voice(VoiceCommand::SetMode(VoiceMode::OpenMic)));
        until("host receives guest voice", SOON, || received.inbound_packets() > 0 && host.view().is_speaking(member));
        host.command(RoomCommand::KickPeer { member });
        until("removed from roster and voice", SOON, || {
            host.view().member(member).is_none()
                && !host.view().is_speaking(member)
                && !guest.view().is_open()
        });
    }
}

#[test]
fn host_mute_drops_voice_before_mixing_and_resumes_after_long_gap() {
    use fn64_net::room::MemberName;

    let relay =
        LocalRelayServer::bind("127.0.0.1:0".parse().unwrap(), RelayConfig::default()).unwrap();
    let open = |target| {
        let (voice, probe) = SyntheticVoiceHost::pair();
        let client = RoomClient::open_with_voice(
            RoomConfig {
                relay_url: relay.ws_base_url(),
                target,
                name: None,
            },
            Box::new(NoopGames),
            Box::new(voice),
            || {},
        )
        .unwrap();
        (client, probe)
    };
    let (host, received) = open(RoomTarget::Create {
        private: true,
        public_listing: None,
    });
    until("host open", SOON, || host.view().is_open());
    let (guest, sent) = open(RoomTarget::Join(
        Invite::parse(&host.view().invite).unwrap(),
    ));
    until("authenticated roster", SOON, || {
        guest.view().members.len() == 2
    });
    let member = guest.view().me;
    sent.set_tone_hz(Some(440.0));
    guest.command(RoomCommand::Voice(VoiceCommand::SetMode(
        VoiceMode::OpenMic,
    )));
    until("initial voice", SOON, || host.view().is_speaking(member));

    host.command(RoomCommand::SetPeerChatMuted {
        member,
        muted: true,
    });
    until("host mute", SOON, || {
        guest.view().member(member).unwrap().chat_muted
    });
    let before = received.inbound_packets();
    let sent_before = sent.outbound_packets();
    sent.seq_offset.store(40_000, Ordering::Release);
    until("muted frames sent", SOON, || {
        sent.outbound_packets() >= sent_before + 5
    });
    // The name change travels behind the muted packets on the same ordered relay stream.
    guest.command(RoomCommand::SetName(MemberName::new("Marker").unwrap()));
    until("muted frames processed", SOON, || {
        host.view().member(member).unwrap().name == "Marker"
    });
    assert_eq!(received.inbound_packets(), before);

    until("speaking cleared", SOON, || {
        !host.view().is_speaking(member)
    });
    received.clear_mixed();
    host.command(RoomCommand::SetPeerChatMuted {
        member,
        muted: false,
    });
    until("fresh voice delivered", SOON, || {
        received.inbound_packets() >= before + 10
    });
    assert!(rms(&received.take_mixed()) > 0.05, "no audio after unmute");
}

#[test]
fn two_peers_exchange_440hz_voice_over_relay_with_privacy_default() {
    let relay =
        LocalRelayServer::bind("127.0.0.1:0".parse().unwrap(), RelayConfig::default()).unwrap();
    let url = relay.ws_base_url();

    let (voice_a, probe_a) = SyntheticVoiceHost::pair();
    let (voice_b, probe_b) = SyntheticVoiceHost::pair();

    let peer_a = RoomClient::open_with_voice(
        RoomConfig {
            relay_url: url.clone(),
            target: RoomTarget::Create { private: false, public_listing: None },
            name: None,
        },
        Box::new(NoopGames),
        Box::new(voice_a),
        || {},
    )
    .unwrap();
    until("host room open", SOON, || peer_a.view().is_open());

    let invite = Invite::parse(&peer_a.view().invite).unwrap();
    let peer_b = RoomClient::open_with_voice(
        RoomConfig {
            relay_url: url,
            target: RoomTarget::Join(invite),
            name: None,
        },
        Box::new(NoopGames),
        Box::new(voice_b),
        || {},
    )
    .unwrap();
    until("both peers in room", SOON, || {
        peer_a.view().members.len() == 2 && peer_b.view().members.len() == 2
    });

    // Privacy-first default: even with a loud 440 Hz tone present, muted peer A
    // must emit ZERO packets and peer B must stay completely silent.
    assert_eq!(peer_a.view().voice.mode, VoiceMode::Muted);
    assert!(peer_a.view().voice.muted);
    probe_a.set_tone_hz(Some(440.0));
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(probe_a.outbound_packets(), 0);
    assert_eq!(probe_b.inbound_packets(), 0);
    assert!(!peer_b.view().is_speaking(MemberId::HOST));

    // Switch peer A to PushToTalk (unpressed) -> still ZERO packets.
    peer_a.command(RoomCommand::Voice(VoiceCommand::SetMode(
        VoiceMode::PushToTalk,
    )));
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(probe_a.outbound_packets(), 0);

    // Hold PTT on peer A -> 440 Hz tone relays to peer B and decodes cleanly.
    probe_b.clear_mixed();
    peer_a.command(RoomCommand::Voice(VoiceCommand::SetPushToTalk(true)));
    until("peer B hears peer A speaking", SOON, || {
        peer_b.view().is_speaking(MemberId::HOST)
            && probe_b.mixed_samples.lock().unwrap().len() >= VOICE_FRAME_SAMPLES * 8
    });
    assert!(peer_a.view().is_speaking(MemberId::HOST));
    assert!(peer_b.view().voice_level(MemberId::HOST) > 0.0);

    let decoded = probe_b.take_mixed();
    let tail = &decoded[VOICE_FRAME_SAMPLES * 2..]; // skip initial priming silence
    let mag_440 = tone_magnitude(tail, 440.0);
    let mag_900 = tone_magnitude(tail, 900.0);
    assert!(
        rms(tail) > 0.15 && mag_440 > mag_900 * 6.0,
        "expected decoded 440 Hz tone (rms={}, mag_440={}, mag_900={})",
        rms(tail),
        mag_440,
        mag_900
    );

    // Release PTT -> end-of-talkspurt clears speaking on both peers.
    peer_a.command(RoomCommand::Voice(VoiceCommand::SetPushToTalk(false)));
    until("speaking clears on release", SOON, || {
        !peer_a.view().is_speaking(MemberId::HOST) && !peer_b.view().is_speaking(MemberId::HOST)
    });
}

// --- Concurrent 4-peer lockstep + voice integration test -------------------

#[derive(Serialize, Deserialize)]
struct RunnerJob {
    netplay_args: Vec<String>,
    polls: u64,
    out: PathBuf,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Played {
    matched_polls: u64,
    final_state: String,
}

fn scripted_pad(port: ControllerPort, poll: u64) -> ContInput {
    let hash = Sha256::digest([poll.to_le_bytes(), [port.index() as u8; 8]].concat());
    ContInput {
        button: u16::from_le_bytes([hash[0], hash[1]]) | 0x8000,
        stick_x: hash[2] as i8,
        stick_y: hash[3] as i8,
    }
}

#[test]
#[ignore = "runner process started by four_peers_voice_mute_deafen_and_concurrent_lockstep_zero_desync"]
fn voice_lockstep_fake_runner() {
    let job: RunnerJob =
        serde_json::from_str(&std::env::var(VOICE_RUNNER_JOB).expect("runner env")).unwrap();
    let option = |name: &str| {
        let at = job.netplay_args.iter().position(|arg| arg == name).unwrap();
        job.netplay_args[at + 1].as_str()
    };
    let ports = |name| {
        let list = option(name).split(',').filter(|port| *port != "none");
        ControllerPortSet::from_ports(
            list.map(|port| Seat::from_number(port.parse().unwrap()).unwrap().port()),
        )
    };
    let session = fn64_net::parse_hex(option("--netplay-session")).unwrap();
    let ownership = PortOwnership {
        host: ports("--netplay-host-ports"),
        guest: ports("--netplay-guest-ports"),
    };
    let identity = SemanticIdentity {
        rom_sha256: ROM,
        tv_type: TvType::Ntsc,
        save_type: SaveTypeMode::None,
        simulation_settings: SimulationPolicyDigest::from_bytes([0x42; 32]),
    };
    let delay = option("--netplay-delay").parse().unwrap();
    let config = HandshakeConfig {
        session: NetplaySessionId::from_bytes(session),
        protocol_version: NETPLAY_PROTOCOL_VERSION,
        rom_sha256: identity.rom_sha256,
        runtime_build: *identity.fingerprint().as_bytes(),
        tv_type: identity.tv_type,
        ports: ControllerPortSet::from_bits(ownership.host.bits() | ownership.guest.bits())
            .unwrap(),
        ownership,
        input_delay: InputDelay::new(delay),
        capacity: NonZeroU16::new(option("--netplay-capacity").parse().unwrap()).unwrap(),
        simulation_policy: identity.simulation_settings,
    };
    let attempts = NonZeroU16::new(5000).unwrap();
    let (mut transport, mut source) = LoopbackUdpTransport::connect_with_retry_policy(
        UdpSocket::bind(option("--netplay-bind")).unwrap(),
        option("--netplay-peer").parse().unwrap(),
        NetplayPeer::Host,
        config,
        UdpRetryPolicy::new(attempts, attempts),
    )
    .unwrap();

    let mut tracker = LockstepDigestTracker::new(config.lockstep_config());
    let mut state = [0xA5u8; 32];
    let (mut sampled, mut committed) = (0u64, 0u64);
    let mut held: Option<LockstepPollDigest> = None;
    let mut next_tick = Instant::now();
    let mut reported = false;
    loop {
        loop {
            match transport.receive() {
                Ok(UdpTransportEvent::Idle) => break,
                Ok(UdpTransportEvent::RemoteDigest(report)) => {
                    tracker.receive_remote_digest(report).expect("no desync");
                }
                Ok(_) => {}
                Err(UdpTransportError::Disconnected(_)) => return,
                Err(error) => panic!("{error}"),
            }
        }
        let mut unsent = false;
        if transport.is_established() {
            while !ownership.host.is_empty() && sampled <= committed + delay {
                let poll = ControllerPollOrdinal::new(sampled);
                let pads = ownership
                    .host
                    .iter()
                    .map(|port| (port, scripted_pad(port, sampled)));
                let bundle = InputBundle::try_new(config.session, poll, pads).unwrap();
                match transport.queue_input(bundle) {
                    Ok(()) => sampled += 1,
                    Err(UdpTransportError::SendWindowFull { .. }) => break,
                    Err(error) => panic!("{error}"),
                }
                unsent = true;
            }
            let poll = ControllerPollOrdinal::new(committed);
            let request = InputPollRequest::new(config.session, poll, config.ports);
            if held.is_none() && committed < job.polls {
                if let Ok(bundle) = source.take_for_poll(request) {
                    let mut hash = Sha256::new();
                    hash.update(state);
                    for (_port, pad) in bundle.inputs() {
                        hash.update(pad.button.to_le_bytes());
                        hash.update([pad.stick_x as u8, pad.stick_y as u8]);
                    }
                    state = hash.finalize().into();
                    held = Some(LockstepPollDigest {
                        session: config.session,
                        ordinal: poll,
                        digest: SimulationStateDigest::from_bytes(state),
                    });
                }
            }
        }
        if let Some(report) = held {
            if tracker
                .record_local_digest(report.ordinal, report.digest)
                .is_ok()
            {
                transport.queue_digest(report).unwrap();
                held = None;
                committed += 1;
                unsent = true;
            }
        }
        let now = Instant::now();
        if unsent || now >= next_tick {
            transport.tick().unwrap();
            next_tick = now + Duration::from_millis(25);
        }
        let matched_polls = tracker.next_comparison_ordinal().get();
        if matched_polls == job.polls && !reported {
            reported = true;
            let played = Played {
                matched_polls,
                final_state: fn64_net::hex(&state),
            };
            let partial = job.out.with_extension("partial");
            std::fs::write(&partial, serde_json::to_vec(&played).unwrap()).unwrap();
            std::fs::rename(partial, &job.out).unwrap();
        }
        if !unsent {
            std::thread::sleep(Duration::from_micros(500));
        }
    }
}

struct LockstepFakeGames {
    polls: u64,
    out: PathBuf,
}

impl GameHost for LockstepFakeGames {
    fn boot_saves(&mut self, _rom_sha256: [u8; 32]) -> std::io::Result<Vec<BootSave>> {
        Ok(vec![
            BootSave::new(SaveKind::Cartridge, vec![7u8; 512]).expect("512B eeprom"),
        ])
    }

    fn launch(&mut self, spec: &RunnerSpec) -> std::io::Result<Child> {
        let job = RunnerJob {
            netplay_args: spec.netplay_args(),
            polls: self.polls,
            out: self.out.clone(),
        };
        Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "voice_lockstep_fake_runner",
                "--ignored",
                "--nocapture",
            ])
            .env(VOICE_RUNNER_JOB, serde_json::to_string(&job)?)
            .stdout(Stdio::null())
            .spawn()
    }
}

fn read_played(path: &Path) -> Option<Played> {
    Some(serde_json::from_slice(&std::fs::read(path).ok()?).unwrap())
}

#[test]
fn four_peers_voice_mute_deafen_and_concurrent_lockstep_zero_desync() {
    const POLLS: u64 = 400;
    let relay =
        LocalRelayServer::bind("127.0.0.1:0".parse().unwrap(), RelayConfig::default()).unwrap();
    let url = relay.ws_base_url();
    let dir = tempfile::tempdir().unwrap();

    let mut clients: Vec<RoomClient> = Vec::new();
    let mut probes = Vec::new();
    let mut outs = Vec::new();

    for idx in 0..4 {
        let (voice_host, probe) = SyntheticVoiceHost::pair();
        let out = dir.path().join(format!("p{idx}.json"));
        let target = if idx == 0 {
            RoomTarget::Create { private: false, public_listing: None }
        } else {
            let invite = Invite::parse(&clients[0].view().invite).unwrap();
            RoomTarget::Join(invite)
        };
        let client = RoomClient::open_with_voice(
            RoomConfig {
                relay_url: url.clone(),
                target,
                name: None,
            },
            Box::new(LockstepFakeGames {
                polls: POLLS,
                out: out.clone(),
            }),
            Box::new(voice_host),
            || {},
        )
        .unwrap();
        if idx == 0 {
            until("host open", SOON, || client.view().is_open());
        }
        clients.push(client);
        probes.push(probe);
        outs.push(out);
    }

    until("all 4 members in room", SOON, || {
        clients.iter().all(|c| c.view().members.len() == 4)
    });

    // Start a 4-peer lockstep match concurrently with voice!
    clients[0].command(RoomCommand::SelectGame(GameRef {
        rom_sha256: Hex(ROM),
        title: GameTitle::new("Voice Lockstep Test").unwrap(),
        game_code: Hex([0; 4]),
    }));
    until("game announced", SOON, || {
        clients.iter().all(|c| c.view().game.is_some())
    });
    for c in &clients {
        c.set_rom_status(ROM, RomStatus::HasGame);
    }
    until("match ready", SOON, || {
        let view: Arc<RoomView> = clients[0].view();
        view.start_block.is_none()
    });
    clients[0].command(RoomCommand::StartMatch);
    until("all 4 peers playing lockstep", SOON, || {
        clients.iter().all(|c| c.view().phase == MatchPhase::Playing)
    });

    // Peer A (host) enables OpenMic and streams synthetic 440 Hz tone.
    probes[0].set_tone_hz(Some(440.0));
    for p in &probes[1..] {
        p.clear_mixed();
    }
    clients[0].command(RoomCommand::Voice(VoiceCommand::SetMode(VoiceMode::OpenMic)));

    // Peers B, C, D must all decode Peer A's 440 Hz tone with speaking == true.
    until("peers B, C, D all hear peer A", SOON, || {
        clients[1..]
            .iter()
            .all(|c| c.view().is_speaking(MemberId::HOST))
            && probes[1..]
                .iter()
                .all(|p| p.mixed_samples.lock().unwrap().len() >= VOICE_FRAME_SAMPLES * 6)
    });
    for (idx, probe) in probes[1..].iter().enumerate() {
        let samples = probe.take_mixed();
        let tail = &samples[VOICE_FRAME_SAMPLES * 2..];
        let mag_440 = tone_magnitude(tail, 440.0);
        let mag_900 = tone_magnitude(tail, 900.0);
        assert!(
            rms(tail) > 0.15 && mag_440 > mag_900 * 5.0,
            "peer {} did not decode 440 Hz (rms={}, mag_440={}, mag_900={})",
            idx + 1,
            rms(tail),
            mag_440,
            mag_900
        );
    }

    // Peer B mutes Peer A -> ONLY Peer B is silenced; Peers C & D still hear Peer A.
    clients[1].command(RoomCommand::Voice(VoiceCommand::SetPeerMuted {
        member: MemberId::HOST,
        muted: true,
    }));
    until("peer B shows peer A not speaking", SOON, || {
        !clients[1].view().is_speaking(MemberId::HOST)
    });
    probes[1].clear_mixed();
    probes[2].clear_mixed();
    probes[3].clear_mixed();
    until("post-mute audio window", SOON, || {
        probes[1..4]
            .iter()
            .all(|p| p.mixed_samples.lock().unwrap().len() >= VOICE_FRAME_SAMPLES * 4)
    });
    let b_after_mute = probes[1].take_mixed();
    let c_after_mute = probes[2].take_mixed();
    let d_after_mute = probes[3].take_mixed();
    assert!(
        rms(&b_after_mute) < 0.01,
        "peer B should be silenced after muting peer A, got rms={}",
        rms(&b_after_mute)
    );
    assert!(rms(&c_after_mute) > 0.15, "peer C must still hear peer A");
    assert!(rms(&d_after_mute) > 0.15, "peer D must still hear peer A");

    // Peer C deafens -> silences incoming audio AND emits ZERO outbound packets
    // even if OpenMic was enabled with an 880 Hz tone.
    clients[2].command(RoomCommand::Voice(VoiceCommand::SetMode(VoiceMode::OpenMic)));
    clients[2].command(RoomCommand::Voice(VoiceCommand::SetDeafened(true)));
    until("peer C deafened", SOON, || {
        let v = clients[2].view();
        v.voice.deafened && !v.is_speaking(MemberId::HOST)
    });
    let c_out_before = probes[2].outbound_packets();
    probes[2].set_tone_hz(Some(880.0));
    probes[2].clear_mixed();
    until("peer C silence window", SOON, || {
        probes[2].mixed_samples.lock().unwrap().len() >= VOICE_FRAME_SAMPLES * 4
    });
    let c_deaf_audio = probes[2].take_mixed();
    assert!(
        rms(&c_deaf_audio) < 0.001,
        "deafened peer C must receive exact silence, got rms={}",
        rms(&c_deaf_audio)
    );
    assert_eq!(
        probes[2].outbound_packets(),
        c_out_before,
        "deafened peer C must emit zero outbound voice packets"
    );

    // All 4 concurrent lockstep runners finish with identical SHA-256 digests and ZERO desyncs!
    until("all 4 lockstep runners finish", Duration::from_secs(60), || {
        outs.iter().all(|path| read_played(path).is_some())
    });
    let results: Vec<Played> = outs.iter().map(|p| read_played(p).unwrap()).collect();
    for result in &results {
        assert_eq!(result.matched_polls, POLLS);
        assert_eq!(result.final_state, results[0].final_state);
    }
    assert!(clients.iter().all(|c| c.view().is_open()));
    assert!(clients.iter().all(|c| c.view().outcome.is_none()));
}

// --- Runner disconnect / crash PTT release loopback test -------------------

const PTT_RUNNER_JOB: &str = "ROOM_VOICE_PTT_DISCONNECT_JOB";

#[derive(Serialize, Deserialize)]
struct PttDisconnectJob {
    session_hex: String,
    room_link: String,
    drop_link_flag: PathBuf,
    rehold_flag: PathBuf,
}

#[test]
#[ignore = "runner process started by runner_disconnect_and_crash_releases_stuck_push_to_talk"]
fn ptt_disconnect_fake_runner() {
    let job: PttDisconnectJob =
        serde_json::from_str(&std::env::var(PTT_RUNNER_JOB).expect("ptt runner env")).unwrap();
    let session: [u8; 16] = fn64_net::parse_hex(&job.session_hex).unwrap();
    let addr = job.room_link.parse().unwrap();

    // Phase 1: hold PTT over RoomLink, then drop the RoomLink TCP socket without
    // sending SetPushToTalk(false) while this runner process remains alive.
    let link = RoomLinkClient::connect(addr, &session, || {}).unwrap();
    link.send(&RoomCommand::Voice(VoiceCommand::SetPushToTalk(true)))
        .unwrap();
    let deadline = Instant::now() + SOON;
    while !job.drop_link_flag.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    drop(link);

    // Phase 2: reconnect RoomLink, hold PTT again, and stay alive until the
    // test parent abruptly kills this process without sending a PTT release.
    while !job.rehold_flag.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let _link2 = RoomLinkClient::connect(addr, &session, || {}).unwrap();
    _link2
        .send(&RoomCommand::Voice(VoiceCommand::SetPushToTalk(true)))
        .unwrap();
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
}

struct PttDisconnectGames {
    drop_link_flag: PathBuf,
    rehold_flag: PathBuf,
    child_pid: Arc<Mutex<Option<u32>>>,
}

impl GameHost for PttDisconnectGames {
    fn boot_saves(&mut self, _rom_sha256: [u8; 32]) -> std::io::Result<Vec<BootSave>> {
        Ok(vec![
            BootSave::new(SaveKind::Cartridge, vec![1u8; 512]).expect("512B eeprom"),
        ])
    }

    fn launch(&mut self, spec: &RunnerSpec) -> std::io::Result<Child> {
        let job = PttDisconnectJob {
            session_hex: fn64_net::hex(&spec.plan.id.0),
            room_link: spec.room_link.to_string(),
            drop_link_flag: self.drop_link_flag.clone(),
            rehold_flag: self.rehold_flag.clone(),
        };
        let child = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "ptt_disconnect_fake_runner",
                "--ignored",
                "--nocapture",
            ])
            .env(PTT_RUNNER_JOB, serde_json::to_string(&job)?)
            .stdout(Stdio::null())
            .spawn()?;
        *self.child_pid.lock().unwrap() = Some(child.id());
        Ok(child)
    }
}

fn kill_child(pid: u32) {
    let mut cmd = if cfg!(windows) {
        let mut c = Command::new("taskkill");
        c.args(["/F", "/PID"]);
        c
    } else {
        let mut c = Command::new("kill");
        c.arg("-9");
        c
    };
    assert!(cmd.arg(pid.to_string()).status().unwrap().success());
}

#[test]
fn runner_disconnect_and_crash_releases_stuck_push_to_talk() {
    let relay =
        LocalRelayServer::bind("127.0.0.1:0".parse().unwrap(), RelayConfig::default()).unwrap();
    let url = relay.ws_base_url();
    let dir = tempfile::tempdir().unwrap();
    let drop_link_flag = dir.path().join("drop_link");
    let rehold_flag = dir.path().join("rehold");
    let host_pid = Arc::new(Mutex::new(None));

    let (voice_a, probe_a) = SyntheticVoiceHost::pair();
    let (voice_b, probe_b) = SyntheticVoiceHost::pair();

    let host = RoomClient::open_with_voice(
        RoomConfig {
            relay_url: url.clone(),
            target: RoomTarget::Create { private: false, public_listing: None },
            name: None,
        },
        Box::new(PttDisconnectGames {
            drop_link_flag: drop_link_flag.clone(),
            rehold_flag: rehold_flag.clone(),
            child_pid: Arc::clone(&host_pid),
        }),
        Box::new(voice_a),
        || {},
    )
    .unwrap();
    until("host open", SOON, || host.view().is_open());

    let invite = Invite::parse(&host.view().invite).unwrap();
    let guest = RoomClient::open_with_voice(
        RoomConfig {
            relay_url: url,
            target: RoomTarget::Join(invite),
            name: None,
        },
        Box::new(NoopGames),
        Box::new(voice_b),
        || {},
    )
    .unwrap();
    until("2 members in room", SOON, || {
        host.view().members.len() == 2 && guest.view().members.len() == 2
    });

    // Put host in PushToTalk mode with an active 440 Hz tone.
    probe_a.set_tone_hz(Some(440.0));
    host.command(RoomCommand::Voice(VoiceCommand::SetMode(
        VoiceMode::PushToTalk,
    )));
    until("host in PushToTalk", SOON, || {
        host.view().voice.mode == VoiceMode::PushToTalk
    });

    // Launch a match so host spawns `ptt_disconnect_fake_runner`.
    host.command(RoomCommand::SelectGame(GameRef {
        rom_sha256: Hex(ROM),
        title: GameTitle::new("PTT Disconnect Test").unwrap(),
        game_code: Hex([0; 4]),
    }));
    until("game announced", SOON, || guest.view().game.is_some());
    host.set_rom_status(ROM, RomStatus::HasGame);
    guest.set_rom_status(ROM, RomStatus::HasGame);
    until("host ready to start", SOON, || {
        host.view().start_block.is_none()
    });
    host.command(RoomCommand::StartMatch);

    // Phase 1: runner holds PTT over RoomLink -> peer B hears host speaking.
    until("runner holds PTT and peer B hears host", SOON, || {
        host.view().voice.ptt_active && guest.view().is_speaking(MemberId::HOST)
    });

    // Drop the RoomLink connection WITHOUT sending SetPushToTalk(false).
    std::fs::write(&drop_link_flag, b"1").unwrap();
    until("RoomLink disconnect clears PTT and speaking", SOON, || {
        !host.view().voice.ptt_active && !guest.view().is_speaking(MemberId::HOST)
    });
    let packets_after_link_drop = probe_a.outbound_packets();
    std::thread::sleep(Duration::from_millis(140));
    assert_eq!(
        probe_a.outbound_packets(),
        packets_after_link_drop,
        "outbound voice packets must stop immediately after RoomLink disconnect"
    );

    // Phase 2: runner reconnects RoomLink and holds PTT again -> peer B hears host.
    std::fs::write(&rehold_flag, b"1").unwrap();
    until("runner re-holds PTT", SOON, || {
        host.view().voice.ptt_active && guest.view().is_speaking(MemberId::HOST)
    });
    assert!(probe_b.inbound_packets() > 0);

    // Abruptly kill the runner process WITHOUT sending SetPushToTalk(false).
    let pid = host_pid.lock().unwrap().expect("runner spawned");
    kill_child(pid);
    until("runner crash clears PTT and speaking", SOON, || {
        !host.view().voice.ptt_active && !guest.view().is_speaking(MemberId::HOST)
    });
    let packets_after_crash = probe_a.outbound_packets();
    std::thread::sleep(Duration::from_millis(140));
    assert_eq!(
        probe_a.outbound_packets(),
        packets_after_crash,
        "outbound voice packets must stop immediately after runner crash"
    );
}

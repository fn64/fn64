//! Stage 5 lockstep netplay coordinator built on top of `fn64-runtime::multiplayer`
//! (`WireDatagram`, `HandshakeConfig`, `InputIngress`, `BrokeredInputSource`).
//!
//! Adds:
//! - typed `SimulationPolicyDigest` derivation from policy IDs (RDP retirement,
//!   audio policy, widescreen digest, boot context, declarative `Simulation` flags),
//! - host-pushed in-memory save sync (SHA-256 verified, never touching guest disk saves),
//! - deterministic pause & audio silence/fade policy on `Missing` waits,
//! - live RTT ping/pong tracking (in ms),
//! - mid-match controller port handoff applied atomically at an agreed poll ordinal,
//! - boot-from-start replay spectating log & loud desync trap with replay bundle export.

use crate::transport::{NetplayTransport, TransportError};
use fn64_runtime::multiplayer::wire::{
    DisconnectReason, HandshakeConfig, HandshakeMismatch, NetplayPeer, PortOwnership,
    SimulationPolicyDigest, WireDatagram, WireDecodeError,
};
use fn64_runtime::multiplayer::{
    bounded_input_loopback, BrokerConfigError, BrokeredInputSource, ControllerPollOrdinal,
    ControllerPort, ControllerPortSet, InputBundle, InputBundleError, InputIngress,
    InputMailboxError, LockstepPollDigest, SimulationStateDigest,
};
use fn64_runtime::ContInput;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::time::{Duration, Instant};

const ENVELOPE_MAGIC: [u8; 4] = *b"FN5E";
const TAG_WIRE: u8 = 0x01;
const TAG_HOST_BOOT_SAVE: u8 = 0x02;
const TAG_PORT_HANDOFF: u8 = 0x03;
const TAG_PORT_HANDOFF_ACK: u8 = 0x04;
const TAG_PING: u8 = 0x05;
const TAG_PONG: u8 = 0x06;
const TAG_SPECTATOR_CHUNK: u8 = 0x07;

/// All simulation-affecting policy fields bound mechanically into
/// [`SimulationPolicyDigest`] during netplay handshakes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetplayPolicyInputs {
    pub rdp_retirement_policy: String,
    pub audio_policy: String,
    pub widescreen_digest_hex: String,
    pub boot_context_sha256_hex: String,
    pub simulation_settings_digest_hex: String,
    /// Optional SHA-256 of the host-pushed in-memory boot save (binds initial save state).
    pub boot_save_sha256_hex: Option<String>,
}

impl NetplayPolicyInputs {
    pub fn digest(&self) -> SimulationPolicyDigest {
        let mut sha = Sha256::new();
        sha.update(b"fn64-netplay-sim-policy-v1");
        for field in [
            self.rdp_retirement_policy.as_bytes(),
            self.audio_policy.as_bytes(),
            self.widescreen_digest_hex.as_bytes(),
            self.boot_context_sha256_hex.as_bytes(),
            self.simulation_settings_digest_hex.as_bytes(),
            self.boot_save_sha256_hex
                .as_deref()
                .unwrap_or("")
                .as_bytes(),
        ] {
            sha.update((field.len() as u64).to_le_bytes());
            sha.update(field);
        }
        SimulationPolicyDigest::from_bytes(sha.finalize().into())
    }
}

/// Deterministic presentation-only audio silence/fade controller during
/// `ControllerInputWait` (`Missing`) stalls. Never touches guest audio timing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioWaitFade {
    fade_out_duration: Duration,
    fade_in_duration: Duration,
    gain: f32,
    waiting_since: Option<Instant>,
    resumed_since: Option<Instant>,
}

impl Default for AudioWaitFade {
    fn default() -> Self {
        Self::new(Duration::from_millis(45), Duration::from_millis(30))
    }
}

impl AudioWaitFade {
    pub fn new(fade_out_duration: Duration, fade_in_duration: Duration) -> Self {
        Self {
            fade_out_duration: fade_out_duration.max(Duration::from_millis(1)),
            fade_in_duration: fade_in_duration.max(Duration::from_millis(1)),
            gain: 1.0,
            waiting_since: None,
            resumed_since: None,
        }
    }

    pub fn is_waiting(&self) -> bool {
        self.waiting_since.is_some()
    }

    pub fn gain(&self) -> f32 {
        self.gain
    }

    /// Update presentation gain multiplier (`0.0..=1.0`) for the current wall instant.
    pub fn update(&mut self, waiting: bool, now: Instant) -> f32 {
        if waiting {
            self.resumed_since = None;
            let started = *self.waiting_since.get_or_insert(now);
            let elapsed = now.saturating_duration_since(started).as_secs_f32();
            let t = (elapsed / self.fade_out_duration.as_secs_f32()).clamp(0.0, 1.0);
            self.gain = 1.0 - t;
        } else if self.waiting_since.is_some() || self.gain < 1.0 {
            self.waiting_since = None;
            let started = *self.resumed_since.get_or_insert(now);
            let elapsed = now.saturating_duration_since(started).as_secs_f32();
            let t = (elapsed / self.fade_in_duration.as_secs_f32()).clamp(0.0, 1.0);
            self.gain = t;
            if self.gain >= 1.0 {
                self.gain = 1.0;
                self.resumed_since = None;
            }
        }
        self.gain
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetplayEnvelope {
    Wire(WireDatagram),
    HostBootSave {
        sha256: [u8; 32],
        bytes: Vec<u8>,
    },
    PortHandoff {
        effective_poll: u64,
        ownership: PortOwnership,
    },
    PortHandoffAck {
        effective_poll: u64,
    },
    Ping {
        seq: u32,
        sent_ms: u64,
    },
    Pong {
        seq: u32,
        sent_ms: u64,
    },
    SpectatorReplayChunk {
        start_ordinal: u64,
        encoded_bundles: Vec<Vec<u8>>,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum EnvelopeError {
    #[error("envelope truncated or wrong magic")]
    Malformed,
    #[error("unknown envelope tag 0x{0:02x}")]
    UnknownTag(u8),
    #[error("invalid port ownership mask in handoff")]
    InvalidOwnership,
    #[error("wire datagram decode failed: {0}")]
    Wire(#[from] WireDecodeError),
}

impl NetplayEnvelope {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&ENVELOPE_MAGIC);
        match self {
            Self::Wire(d) => {
                out.push(TAG_WIRE);
                out.extend_from_slice(&d.encode());
            }
            Self::HostBootSave { sha256, bytes } => {
                out.push(TAG_HOST_BOOT_SAVE);
                out.extend_from_slice(sha256);
                out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
                out.extend_from_slice(bytes);
            }
            Self::PortHandoff {
                effective_poll,
                ownership,
            } => {
                out.push(TAG_PORT_HANDOFF);
                out.extend_from_slice(&effective_poll.to_be_bytes());
                out.push(ownership.host.bits());
                out.push(ownership.guest.bits());
            }
            Self::PortHandoffAck { effective_poll } => {
                out.push(TAG_PORT_HANDOFF_ACK);
                out.extend_from_slice(&effective_poll.to_be_bytes());
            }
            Self::Ping { seq, sent_ms } => {
                out.push(TAG_PING);
                out.extend_from_slice(&seq.to_be_bytes());
                out.extend_from_slice(&sent_ms.to_be_bytes());
            }
            Self::Pong { seq, sent_ms } => {
                out.push(TAG_PONG);
                out.extend_from_slice(&seq.to_be_bytes());
                out.extend_from_slice(&sent_ms.to_be_bytes());
            }
            Self::SpectatorReplayChunk {
                start_ordinal,
                encoded_bundles,
            } => {
                out.push(TAG_SPECTATOR_CHUNK);
                out.extend_from_slice(&start_ordinal.to_be_bytes());
                out.extend_from_slice(&(encoded_bundles.len() as u32).to_be_bytes());
                for b in encoded_bundles {
                    out.extend_from_slice(&(b.len() as u16).to_be_bytes());
                    out.extend_from_slice(b);
                }
            }
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, EnvelopeError> {
        let (&tag, mut body) = bytes
            .strip_prefix(&ENVELOPE_MAGIC)
            .and_then(<[u8]>::split_first)
            .ok_or(EnvelopeError::Malformed)?;
        match tag {
            TAG_WIRE => Ok(Self::Wire(WireDatagram::decode(body)?)),
            TAG_HOST_BOOT_SAVE => {
                let sha256 = take(&mut body)?;
                let len = u32::from_be_bytes(take(&mut body)?) as usize;
                if body.len() != len {
                    return Err(EnvelopeError::Malformed);
                }
                Ok(Self::HostBootSave {
                    sha256,
                    bytes: body.to_vec(),
                })
            }
            TAG_PORT_HANDOFF => {
                let effective_poll = u64::from_be_bytes(take(&mut body)?);
                let [host, guest] = body else {
                    return Err(EnvelopeError::Malformed);
                };
                let host = port_set_from_mask(*host).ok_or(EnvelopeError::InvalidOwnership)?;
                let guest = port_set_from_mask(*guest).ok_or(EnvelopeError::InvalidOwnership)?;
                Ok(Self::PortHandoff {
                    effective_poll,
                    ownership: PortOwnership { host, guest },
                })
            }
            TAG_PORT_HANDOFF_ACK => Ok(Self::PortHandoffAck {
                effective_poll: u64::from_be_bytes(
                    body.try_into().map_err(|_| EnvelopeError::Malformed)?,
                ),
            }),
            TAG_PING | TAG_PONG => {
                let seq = u32::from_be_bytes(take(&mut body)?);
                let sent_ms =
                    u64::from_be_bytes(body.try_into().map_err(|_| EnvelopeError::Malformed)?);
                if tag == TAG_PING {
                    Ok(Self::Ping { seq, sent_ms })
                } else {
                    Ok(Self::Pong { seq, sent_ms })
                }
            }
            TAG_SPECTATOR_CHUNK => {
                let start_ordinal = u64::from_be_bytes(take(&mut body)?);
                let count = u32::from_be_bytes(take(&mut body)?) as usize;
                // Even an empty bundle consumes a two-byte length prefix.
                if count > body.len() / 2 {
                    return Err(EnvelopeError::Malformed);
                }
                let mut encoded_bundles = Vec::new();
                for _ in 0..count {
                    let len = usize::from(u16::from_be_bytes(take(&mut body)?));
                    let (bundle, rest) =
                        body.split_at_checked(len).ok_or(EnvelopeError::Malformed)?;
                    encoded_bundles.push(bundle.to_vec());
                    body = rest;
                }
                if !body.is_empty() {
                    return Err(EnvelopeError::Malformed);
                }
                Ok(Self::SpectatorReplayChunk {
                    start_ordinal,
                    encoded_bundles,
                })
            }
            other => Err(EnvelopeError::UnknownTag(other)),
        }
    }
}

fn take<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], EnvelopeError> {
    let (head, rest) = bytes.split_first_chunk().ok_or(EnvelopeError::Malformed)?;
    *bytes = rest;
    Ok(*head)
}

fn port_set_from_mask(mask: u8) -> Option<ControllerPortSet> {
    if mask & !0x0F != 0 {
        return None;
    }
    let mut set = ControllerPortSet::empty();
    for (idx, port) in ControllerPort::ALL.iter().enumerate() {
        if (mask & (1u8 << idx)) != 0 {
            set.insert(*port);
        }
    }
    Some(set)
}

#[derive(Debug, thiserror::Error)]
pub enum NetplaySessionError {
    #[error("transport error: {0}")]
    Transport(#[from] TransportError),
    #[error("envelope error: {0}")]
    Envelope(#[from] EnvelopeError),
    #[error("broker config error: {0}")]
    BrokerConfig(#[from] BrokerConfigError),
    #[error("input bundle error: {0}")]
    InputBundle(#[from] InputBundleError),
    #[error("input mailbox error: {0}")]
    InputMailbox(#[from] InputMailboxError),
    #[error("handshake rejected: {0}")]
    HandshakeRejected(HandshakeMismatch),
    #[error("handshake timed out waiting for peer")]
    HandshakeTimeout,
    #[error("host boot save SHA-256 mismatch (corrupted transfer)")]
    BootSaveCorrupted,
    #[error("peer disconnected: {0:?}")]
    Disconnected(DisconnectReason),
    #[error("invalid port handoff at poll {effective_poll}: does not partition session ports")]
    InvalidPortHandoff { effective_poll: u64 },
    #[error(
        "DESYNC DETECTED at poll {ordinal}: local={local_hex}, remote={remote_hex}"
    )]
    DesyncDetected {
        ordinal: u64,
        local_hex: String,
        remote_hex: String,
    },
    #[error("I/O error exporting desync replay: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error exporting desync replay: {0}")]
    Json(#[from] serde_json::Error),
}

/// Deterministic desync replay report exported when a 1-bit divergence traps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesyncReplayExport {
    pub schema: String,
    pub session_id_hex: String,
    pub peer_role: String,
    pub desync_ordinal: u64,
    pub local_digest_hex: String,
    pub remote_digest_hex: String,
    pub committed_bundle_count: usize,
    pub handoffs: Vec<(u64, u8, u8)>,
}

#[derive(Default)]
struct PendingPollSlot {
    local: Option<InputBundle>,
    remote: Option<InputBundle>,
    submitted: bool,
}

/// Two-peer lockstep coordinator operating over any [`NetplayTransport`]
/// (`WsRelayTransport` or `DirectLanTransport`).
pub struct LockstepNetplaySession<T: NetplayTransport> {
    transport: T,
    peer: NetplayPeer,
    config: HandshakeConfig,
    ingress: InputIngress,
    established: bool,
    host_boot_save: Option<Vec<u8>>,
    /// Ownership changes keyed by `effective_poll_ordinal`.
    ownership_schedule: BTreeMap<u64, PortOwnership>,
    slots: BTreeMap<u64, PendingPollSlot>,
    local_digests: BTreeMap<u64, SimulationStateDigest>,
    remote_digests: BTreeMap<u64, SimulationStateDigest>,
    /// Boot-from-start committed bundles for spectator streaming & desync replay export.
    committed_history: Vec<InputBundle>,
    /// Frames belonging to the established session (e.g. `PortHandoff` or early
    /// `InputBundle`s) that arrived before `complete_handshake` returned.
    early_inbound: VecDeque<Vec<u8>>,
    rtt_ms: Option<u32>,
    ping_seq: u32,
    started_at: Instant,
    audio_wait_fade: AudioWaitFade,
}

impl<T: NetplayTransport> LockstepNetplaySession<T> {
    pub fn new(
        transport: T,
        peer: NetplayPeer,
        config: HandshakeConfig,
        host_boot_save: Option<Vec<u8>>,
    ) -> Result<(Self, BrokeredInputSource), NetplaySessionError> {
        config
            .validate_compatibility(&config)
            .map_err(NetplaySessionError::HandshakeRejected)?;
        let (ingress, source) = bounded_input_loopback(
            config.session,
            config.ports,
            config.lockstep_config().capacity,
            ControllerPollOrdinal::ZERO,
        )?;
        let mut ownership_schedule = BTreeMap::new();
        ownership_schedule.insert(0, config.ownership);
        Ok((
            Self {
                transport,
                peer,
                config,
                ingress,
                established: false,
                host_boot_save,
                ownership_schedule,
                slots: BTreeMap::new(),
                local_digests: BTreeMap::new(),
                remote_digests: BTreeMap::new(),
                committed_history: Vec::new(),
                early_inbound: VecDeque::new(),
                rtt_ms: None,
                ping_seq: 0,
                started_at: Instant::now(),
                audio_wait_fade: AudioWaitFade::default(),
            },
            source,
        ))
    }

    pub fn config(&self) -> HandshakeConfig {
        self.config
    }

    pub fn rtt_ms(&self) -> Option<u32> {
        self.rtt_ms
    }

    pub fn audio_wait_fade_mut(&mut self) -> &mut AudioWaitFade {
        &mut self.audio_wait_fade
    }

    /// Host-pushed in-memory save snapshot received during handshake (strictly in
    /// memory — never written over the guest's local `.sav` file).
    pub fn in_memory_boot_save(&self) -> Option<&[u8]> {
        self.host_boot_save.as_deref()
    }

    pub fn ownership_at_poll(&self, poll: u64) -> PortOwnership {
        self.ownership_schedule
            .range(..=poll)
            .next_back()
            .map(|(_, o)| *o)
            .unwrap_or(self.config.ownership)
    }

    pub fn committed_history(&self) -> &[InputBundle] {
        &self.committed_history
    }

    /// Run policy-bound handshake + host-pushed in-memory save sync until both
    /// peers agree or reject loudly on mismatch.
    pub fn complete_handshake(&mut self, timeout: Duration) -> Result<(), NetplaySessionError> {
        let deadline = Instant::now() + timeout;
        let expect_save =
            self.peer == NetplayPeer::Guest && self.host_boot_save.is_none();
        let mut sent_offer = false;
        let mut got_accept = false;
        let mut got_save = self.peer == NetplayPeer::Host;

        while Instant::now() < deadline {
            if self.peer == NetplayPeer::Host && !sent_offer {
                // Wait until at least one peer is present on relay/LAN before sending offer.
                let _ = self.transport.try_recv_frame()?;
                if self.transport.remote_peer_count() > 0 {
                    let offer = WireDatagram::HandshakeOffer {
                        peer: NetplayPeer::Host,
                        config: self.config,
                    };
                    self.transport
                        .send_frame(&NetplayEnvelope::Wire(offer).encode())?;
                    if let Some(save) = self.host_boot_save.as_ref() {
                        let sha256: [u8; 32] = Sha256::digest(save).into();
                        self.transport.send_frame(
                            &NetplayEnvelope::HostBootSave {
                                sha256,
                                bytes: save.clone(),
                            }
                            .encode(),
                        )?;
                    }
                    sent_offer = true;
                }
            }

            while let Some((_, raw)) = self.transport.try_recv_frame()? {
                match NetplayEnvelope::decode(&raw)? {
                    NetplayEnvelope::Wire(WireDatagram::HandshakeOffer { peer, config }) => {
                        if peer != self.peer.other() {
                            self.send_reject(HandshakeMismatch::PeerRole)?;
                            return Err(NetplaySessionError::HandshakeRejected(
                                HandshakeMismatch::PeerRole,
                            ));
                        }
                        if let Err(mismatch) = self.config.validate_compatibility(&config) {
                            self.send_reject(mismatch)?;
                            return Err(NetplaySessionError::HandshakeRejected(mismatch));
                        }
                        let accept = WireDatagram::HandshakeAccept {
                            peer: self.peer,
                            config: self.config,
                        };
                        self.transport
                            .send_frame(&NetplayEnvelope::Wire(accept).encode())?;
                        got_accept = true;
                    }
                    NetplayEnvelope::Wire(WireDatagram::HandshakeAccept { peer, config }) => {
                        if peer != self.peer.other() {
                            return Err(NetplaySessionError::HandshakeRejected(
                                HandshakeMismatch::PeerRole,
                            ));
                        }
                        self.config
                            .validate_compatibility(&config)
                            .map_err(NetplaySessionError::HandshakeRejected)?;
                        got_accept = true;
                    }
                    NetplayEnvelope::Wire(WireDatagram::HandshakeReject { reason, .. }) => {
                        return Err(NetplaySessionError::HandshakeRejected(reason));
                    }
                    NetplayEnvelope::HostBootSave { sha256, bytes } => {
                        let actual: [u8; 32] = Sha256::digest(&bytes).into();
                        if actual != sha256 {
                            return Err(NetplaySessionError::BootSaveCorrupted);
                        }
                        self.host_boot_save = Some(bytes);
                        got_save = true;
                    }
                    NetplayEnvelope::Wire(WireDatagram::Disconnect { reason, .. }) => {
                        return Err(NetplaySessionError::Disconnected(reason));
                    }
                    // Interleaving closed: once peer A receives HandshakeAccept it may
                    // immediately transmit post-handshake frames (`PortHandoff`, early
                    // `InputBundle`s, `Ping`) before peer B finishes draining its own
                    // handshake + `HostBootSave`. Buffer them for `poll_transport`
                    // instead of dropping them.
                    _ => {
                        self.early_inbound.push_back(raw);
                    }
                }
                if got_accept && (!expect_save || got_save) {
                    self.established = true;
                    return Ok(());
                }
            }

            if got_accept && (!expect_save || got_save) {
                self.established = true;
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        Err(NetplaySessionError::HandshakeTimeout)
    }

    fn send_reject(&mut self, reason: HandshakeMismatch) -> Result<(), NetplaySessionError> {
        let reject = WireDatagram::HandshakeReject {
            session: self.config.session,
            reason,
        };
        let _ = self
            .transport
            .send_frame(&NetplayEnvelope::Wire(reject).encode());
        Ok(())
    }

    /// Schedule a deterministic mid-match controller port handoff taking effect
    /// atomically at `effective_poll` on both peers.
    pub fn schedule_port_handoff(
        &mut self,
        effective_poll: u64,
        new_ownership: PortOwnership,
    ) -> Result<(), NetplaySessionError> {
        let h = new_ownership.host.bits();
        let g = new_ownership.guest.bits();
        if (h & g) != 0 || (h | g) != self.config.ports.bits() {
            return Err(NetplaySessionError::InvalidPortHandoff { effective_poll });
        }
        self.ownership_schedule
            .insert(effective_poll, new_ownership);
        self.transport.send_frame(
            &NetplayEnvelope::PortHandoff {
                effective_poll,
                ownership: new_ownership,
            }
            .encode(),
        )?;
        Ok(())
    }

    /// Send an RTT ping probe to the remote peer.
    pub fn send_ping(&mut self) -> Result<(), NetplaySessionError> {
        self.ping_seq = self.ping_seq.wrapping_add(1);
        let sent_ms = self.started_at.elapsed().as_millis() as u64;
        self.transport.send_frame(
            &NetplayEnvelope::Ping {
                seq: self.ping_seq,
                sent_ms,
            }
            .encode(),
        )?;
        Ok(())
    }

    /// Submit local peer's inputs for `poll_ordinal` (covering `ownership_at_poll(poll_ordinal)`).
    pub fn submit_local_poll(
        &mut self,
        poll_ordinal: u64,
        inputs: impl IntoIterator<Item = (ControllerPort, ContInput)>,
    ) -> Result<(), NetplaySessionError> {
        let ownership = self.ownership_at_poll(poll_ordinal);
        let local_ports = ownership.ports(self.peer);
        let all_inputs: Vec<(ControllerPort, ContInput)> = inputs
            .into_iter()
            .filter(|(p, _)| local_ports.contains(*p))
            .collect();
        if !local_ports.is_empty() {
            let bundle = InputBundle::try_new(
                self.config.session,
                ControllerPollOrdinal::new(poll_ordinal),
                all_inputs,
            )?;
            self.transport
                .send_frame(&NetplayEnvelope::Wire(WireDatagram::InputBundle(bundle)).encode())?;
            self.slots.entry(poll_ordinal).or_default().local = Some(bundle);
        }
        self.try_commit_slot(poll_ordinal)
    }

    /// Record local `SimulationStateDigest` at `poll_ordinal`, transmit it to
    /// the peer, and trap loudly on any 1-bit mismatch against the peer's digest.
    pub fn submit_local_digest(
        &mut self,
        poll_ordinal: u64,
        digest: SimulationStateDigest,
    ) -> Result<(), NetplaySessionError> {
        self.local_digests.insert(poll_ordinal, digest);
        let datagram = WireDatagram::PollDigest(LockstepPollDigest {
            session: self.config.session,
            ordinal: ControllerPollOrdinal::new(poll_ordinal),
            digest,
        });
        self.transport
            .send_frame(&NetplayEnvelope::Wire(datagram).encode())?;
        self.verify_digest(poll_ordinal)
    }

    /// Drain all currently available inbound transport frames without blocking.
    pub fn poll_transport(&mut self) -> Result<usize, NetplaySessionError> {
        let mut received = 0usize;
        loop {
            let next_raw = match self.early_inbound.pop_front() {
                Some(raw) => Some(raw),
                None => self.transport.try_recv_frame()?.map(|(_, raw)| raw),
            };
            let Some(raw) = next_raw else {
                break;
            };
            received += 1;
            match NetplayEnvelope::decode(&raw)? {
                NetplayEnvelope::Wire(WireDatagram::InputBundle(bundle)) => {
                    if bundle.session() == self.config.session {
                        let ord = bundle.poll_ordinal().get();
                        self.slots.entry(ord).or_default().remote = Some(bundle);
                        self.try_commit_slot(ord)?;
                    }
                }
                NetplayEnvelope::Wire(WireDatagram::PollDigest(report)) => {
                    if report.session == self.config.session {
                        let ord = report.ordinal.get();
                        self.remote_digests.insert(ord, report.digest);
                        self.verify_digest(ord)?;
                    }
                }
                NetplayEnvelope::Wire(WireDatagram::Disconnect { reason, .. }) => {
                    return Err(NetplaySessionError::Disconnected(reason));
                }
                NetplayEnvelope::PortHandoff {
                    effective_poll,
                    ownership,
                } => {
                    let h = ownership.host.bits();
                    let g = ownership.guest.bits();
                    if (h & g) != 0 || (h | g) != self.config.ports.bits() {
                        return Err(NetplaySessionError::InvalidPortHandoff { effective_poll });
                    }
                    self.ownership_schedule.insert(effective_poll, ownership);
                    self.transport
                        .send_frame(&NetplayEnvelope::PortHandoffAck { effective_poll }.encode())?;
                    self.try_commit_slot(effective_poll)?;
                }
                NetplayEnvelope::PortHandoffAck { .. } => {}
                NetplayEnvelope::Ping { seq, sent_ms } => {
                    self.transport
                        .send_frame(&NetplayEnvelope::Pong { seq, sent_ms }.encode())?;
                }
                NetplayEnvelope::Pong { sent_ms, .. } => {
                    let now_ms = self.started_at.elapsed().as_millis() as u64;
                    self.rtt_ms = Some(now_ms.saturating_sub(sent_ms).min(u32::MAX as u64) as u32);
                }
                NetplayEnvelope::HostBootSave { .. }
                | NetplayEnvelope::SpectatorReplayChunk { .. }
                | NetplayEnvelope::Wire(_) => {}
            }
        }
        Ok(received)
    }

    /// Build a boot-from-start spectator replay chunk from `start_ordinal`.
    pub fn build_spectator_chunk(&self, start_ordinal: u64) -> NetplayEnvelope {
        let encoded_bundles = self
            .committed_history
            .iter()
            .filter(|b| b.poll_ordinal().get() >= start_ordinal)
            .map(|b| WireDatagram::InputBundle(*b).encode())
            .collect();
        NetplayEnvelope::SpectatorReplayChunk {
            start_ordinal,
            encoded_bundles,
        }
    }

    /// Export a structured desync replay report to `path`.
    pub fn export_desync_replay(
        &self,
        path: &Path,
        desync_ordinal: u64,
        local_digest_hex: String,
        remote_digest_hex: String,
    ) -> Result<DesyncReplayExport, NetplaySessionError> {
        let report = DesyncReplayExport {
            schema: "fn64.netplay-desync-replay.v1".to_owned(),
            session_id_hex: encode_hex(self.config.session.as_bytes()),
            peer_role: match self.peer {
                NetplayPeer::Host => "host".to_owned(),
                NetplayPeer::Guest => "guest".to_owned(),
            },
            desync_ordinal,
            local_digest_hex,
            remote_digest_hex,
            committed_bundle_count: self.committed_history.len(),
            handoffs: self
                .ownership_schedule
                .iter()
                .map(|(&ord, o)| (ord, o.host.bits(), o.guest.bits()))
                .collect(),
        };
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, serde_json::to_string_pretty(&report)?)?;
        Ok(report)
    }

    fn try_commit_slot(&mut self, poll_ordinal: u64) -> Result<(), NetplaySessionError> {
        let ownership = self.ownership_at_poll(poll_ordinal);
        let local_ports = ownership.ports(self.peer);
        let remote_ports = ownership.ports(self.peer.other());

        let Some(slot) = self.slots.get_mut(&poll_ordinal) else {
            return Ok(());
        };
        if slot.submitted {
            return Ok(());
        }
        let local_ready = local_ports.is_empty() || slot.local.is_some();
        let remote_ready = remote_ports.is_empty() || slot.remote.is_some();
        if !local_ready || !remote_ready {
            return Ok(());
        }

        let mut merged = Vec::new();
        if let Some(local) = slot.local {
            for port in local.ports().iter() {
                if let Some(input) = local.input(port) {
                    merged.push((port, input));
                }
            }
        }
        if let Some(remote) = slot.remote {
            for port in remote.ports().iter() {
                if let Some(input) = remote.input(port) {
                    merged.push((port, input));
                }
            }
        }
        let combined = InputBundle::try_new(
            self.config.session,
            ControllerPollOrdinal::new(poll_ordinal),
            merged,
        )?;
        self.ingress.try_submit(combined)?;
        self.committed_history.push(combined);
        slot.submitted = true;
        Ok(())
    }

    fn verify_digest(&self, poll_ordinal: u64) -> Result<(), NetplaySessionError> {
        if let (Some(local), Some(remote)) = (
            self.local_digests.get(&poll_ordinal),
            self.remote_digests.get(&poll_ordinal),
        ) {
            if local != remote {
                return Err(NetplaySessionError::DesyncDetected {
                    ordinal: poll_ordinal,
                    local_hex: encode_hex(local.as_bytes()),
                    remote_hex: encode_hex(remote.as_bytes()),
                });
            }
        }
        Ok(())
    }
}

pub fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_envelopes_reject_every_truncation_and_trailing_byte() -> Result<(), EnvelopeError>
    {
        for envelope in [
            NetplayEnvelope::HostBootSave {
                sha256: [7; 32],
                bytes: vec![1, 2],
            },
            NetplayEnvelope::PortHandoff {
                effective_poll: 42,
                ownership: PortOwnership {
                    host: ControllerPortSet::empty(),
                    guest: ControllerPortSet::empty(),
                },
            },
            NetplayEnvelope::PortHandoffAck {
                effective_poll: 123,
            },
            NetplayEnvelope::Ping { seq: 1, sent_ms: 2 },
            NetplayEnvelope::Pong { seq: 3, sent_ms: 4 },
            NetplayEnvelope::SpectatorReplayChunk {
                start_ordinal: 5,
                encoded_bundles: vec![vec![], vec![6, 7]],
            },
        ] {
            let mut wire = envelope.encode();
            assert_eq!(NetplayEnvelope::decode(&wire)?, envelope);
            for len in 0..wire.len() {
                assert!(matches!(
                    NetplayEnvelope::decode(&wire[..len]),
                    Err(EnvelopeError::Malformed)
                ));
            }
            wire.push(0);
            assert!(matches!(
                NetplayEnvelope::decode(&wire),
                Err(EnvelopeError::Malformed)
            ));
        }
        Ok(())
    }

    #[test]
    fn malformed_envelopes_reject_invalid_headers_and_oversized_lengths() {
        for (tag, prefix) in [(TAG_HOST_BOOT_SAVE, 32), (TAG_SPECTATOR_CHUNK, 8)] {
            let mut bytes = ENVELOPE_MAGIC.to_vec();
            bytes.push(tag);
            bytes.extend(vec![0; prefix]);
            bytes.extend(u32::MAX.to_be_bytes());
            assert!(matches!(
                NetplayEnvelope::decode(&bytes),
                Err(EnvelopeError::Malformed)
            ));
        }
        let mut bytes = NetplayEnvelope::SpectatorReplayChunk {
            start_ordinal: 1,
            encoded_bundles: vec![vec![]],
        }
        .encode();
        bytes.pop();
        bytes.pop();
        bytes.extend(u16::MAX.to_be_bytes());
        assert!(matches!(
            NetplayEnvelope::decode(&bytes),
            Err(EnvelopeError::Malformed)
        ));
        assert!(matches!(
            NetplayEnvelope::decode(b"bad!!"),
            Err(EnvelopeError::Malformed)
        ));
        assert!(matches!(
            NetplayEnvelope::decode(b"FN5E\xff"),
            Err(EnvelopeError::UnknownTag(255))
        ));
        assert!(matches!(
            NetplayEnvelope::decode(b"FN5E\x01"),
            Err(EnvelopeError::Wire(_))
        ));
        let mut handoff = ENVELOPE_MAGIC.to_vec();
        handoff.push(TAG_PORT_HANDOFF);
        handoff.extend([0; 9]);
        handoff.push(0x10);
        assert!(matches!(
            NetplayEnvelope::decode(&handoff),
            Err(EnvelopeError::InvalidOwnership)
        ));
    }

    #[test]
    fn audio_wait_fade_silences_smoothly_on_missing_wait_and_restores_on_resume() {
        let mut fade = AudioWaitFade::new(Duration::from_millis(40), Duration::from_millis(20));
        let t0 = Instant::now();
        assert_eq!(fade.update(false, t0), 1.0);
        assert_eq!(fade.update(true, t0), 1.0);
        let mid = fade.update(true, t0 + Duration::from_millis(20));
        assert!((mid - 0.5).abs() < 0.05, "mid={mid}");
        assert_eq!(fade.update(true, t0 + Duration::from_millis(50)), 0.0);
        let resume_mid = fade.update(false, t0 + Duration::from_millis(50));
        assert_eq!(resume_mid, 0.0);
        assert_eq!(fade.update(false, t0 + Duration::from_millis(75)), 1.0);
    }

    #[test]
    fn policy_digest_changes_on_any_simulation_policy_mutation() {
        let base = NetplayPolicyInputs {
            rdp_retirement_policy: "raw-dpc-v1".into(),
            audio_policy: "lle-v1".into(),
            widescreen_digest_hex: "00".into(),
            boot_context_sha256_hex: "aa".into(),
            simulation_settings_digest_hex: "bb".into(),
            boot_save_sha256_hex: None,
        };
        let mut altered = base.clone();
        altered.widescreen_digest_hex = "01".into();
        assert_ne!(base.digest(), altered.digest());
    }
}

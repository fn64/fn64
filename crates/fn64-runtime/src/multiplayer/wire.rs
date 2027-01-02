//! Canonical version 1 datagrams for the two-peer session in `docs/NETPLAY.md`.

use super::{
    ControllerPollOrdinal, ControllerPortSet, InputBundle, InputBundleError, InputDelay,
    LockstepPollDigest, LockstepSessionConfig, NetplaySessionId, SimulationStateDigest,
};
use crate::{ContInput, TvType};
use std::num::NonZeroU16;

/// The changes to guest-visible state or timing since
/// [`SIMULATION_PROTOCOL_BASE`], in byte order: one id per file in
/// `sim-changes/`. Add a file, `<issue>-<slug>.toml`, whenever a change to fn64
/// moves either for the same ROM, settings and inputs. Never remove one: a
/// revert adds its own, or a later change reuses the old number.
/// Builds no longer compare executable bytes, so this list is the only
/// handshake signal that two engines simulate differently; a missed entry
/// surfaces later as a digest desync.
pub const SIMULATION_CHANGES: &[&str] = include!(concat!(env!("OUT_DIR"), "/sim_changes.rs"));

/// The protocol version when `sim-changes/` began.
pub const SIMULATION_PROTOCOL_BASE: u16 = 45;

/// Counts [`SIMULATION_CHANGES`]. Two branches with one new entry each have the
/// same version, so a comparison of builds needs the list as well.
pub const SIMULATION_PROTOCOL_VERSION: u16 = simulation_protocol_version(SIMULATION_CHANGES.len());

pub const fn simulation_protocol_version(changes: usize) -> u16 {
    assert!(changes <= (u16::MAX - SIMULATION_PROTOCOL_BASE) as usize);
    SIMULATION_PROTOCOL_BASE + changes as u16
}

/// `tools/stage-d/replay_protocol.py`, its tests and
/// `scripts/compare-aot-fields.py` read the version as text, from the one line
/// of this shape in this file. They cannot count `sim-changes/` yet.
#[cfg(test)]
#[rustfmt::skip]
mod version_for_python {
pub const SIMULATION_PROTOCOL_VERSION: u16 = 46;
}

pub const NETPLAY_WIRE_MAGIC: [u8; 8] = *b"FN64NP01";
pub const NETPLAY_PROTOCOL_VERSION: u16 = 1;
/// Size of the largest v1 datagram (a handshake offer or accept).
pub const MAX_NETPLAY_DATAGRAM_SIZE: usize = 138;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SimulationPolicyDigest([u8; 32]);

impl SimulationPolicyDigest {
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum NetplayPeer {
    Host = 0,
    Guest = 1,
}

impl NetplayPeer {
    pub const fn other(self) -> Self {
        match self {
            Self::Host => Self::Guest,
            Self::Guest => Self::Host,
        }
    }
}

/// Both peers use the same assignment. Empty ownership is valid for either peer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortOwnership {
    pub host: ControllerPortSet,
    pub guest: ControllerPortSet,
}

impl PortOwnership {
    pub const fn ports(self, peer: NetplayPeer) -> ControllerPortSet {
        match peer {
            NetplayPeer::Host => self.host,
            NetplayPeer::Guest => self.guest,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HandshakeConfig {
    pub session: NetplaySessionId,
    pub protocol_version: u16,
    pub rom_sha256: [u8; 32],
    /// Caller-supplied fingerprint of the simulation both builds must run.
    pub runtime_build: [u8; 32],
    pub tv_type: TvType,
    pub ports: ControllerPortSet,
    pub ownership: PortOwnership,
    pub input_delay: InputDelay,
    pub capacity: NonZeroU16,
    pub simulation_policy: SimulationPolicyDigest,
}

impl HandshakeConfig {
    pub fn validate_compatibility(&self, remote: &Self) -> Result<(), HandshakeMismatch> {
        use HandshakeMismatch::*;
        for (matches, mismatch) in [
            (
                self.protocol_version == remote.protocol_version,
                ProtocolVersion,
            ),
            (self.session == remote.session, SessionIdentity),
            (self.rom_sha256 == remote.rom_sha256, RomIdentity),
            (self.tv_type == remote.tv_type, TvType),
            (self.ports == remote.ports, PortSet),
            (self.ownership == remote.ownership, PortOwnership),
            (self.input_delay == remote.input_delay, InputDelay),
            (self.capacity == remote.capacity, Capacity),
            (
                self.simulation_policy == remote.simulation_policy,
                SimulationPolicy,
            ),
            // Last: the fingerprint also covers the fields above, and would
            // otherwise hide which of them differs.
            (self.runtime_build == remote.runtime_build, RuntimeBuild),
        ] {
            if !matches {
                return Err(mismatch);
            }
        }
        self.validate_shape()
    }

    pub(crate) fn validate_shape(&self) -> Result<(), HandshakeMismatch> {
        let host = self.ownership.host.bits();
        let guest = self.ownership.guest.bits();
        if self.protocol_version != NETPLAY_PROTOCOL_VERSION {
            return Err(HandshakeMismatch::ProtocolVersion);
        }
        if self.ports.is_empty() {
            return Err(HandshakeMismatch::PortSet);
        }
        if host & guest != 0 || host | guest != self.ports.bits() {
            return Err(HandshakeMismatch::PortOwnership);
        }
        let required_capacity = self
            .input_delay
            .polls()
            .checked_mul(2)
            .and_then(|doubled| doubled.checked_add(2));
        if required_capacity.is_none_or(|min| u64::from(self.capacity.get()) < min) {
            return Err(HandshakeMismatch::Capacity);
        }
        Ok(())
    }

    pub fn lockstep_config(self) -> LockstepSessionConfig {
        LockstepSessionConfig {
            session: self.session,
            ports: self.ports,
            delay: self.input_delay,
            capacity: self.capacity.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[repr(u8)]
pub enum HandshakeMismatch {
    #[error("protocol versions differ or are unsupported")]
    ProtocolVersion = 1,
    #[error("session identities differ")]
    SessionIdentity = 2,
    #[error("ROM identities differ")]
    RomIdentity = 3,
    #[error("build fingerprints differ (simulation protocol or save type)")]
    RuntimeBuild = 4,
    #[error("TV standards differ")]
    TvType = 5,
    #[error("controller port sets differ or are empty")]
    PortSet = 6,
    #[error("controller ownership differs or does not partition the port set")]
    PortOwnership = 7,
    #[error("input delays differ")]
    InputDelay = 8,
    #[error("reorder capacities differ or do not exceed the input delay")]
    Capacity = 9,
    #[error("simulation policies differ")]
    SimulationPolicy = 10,
    #[error("peer did not claim the complementary role")]
    PeerRole = 11,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum ReliableDatagramKind {
    Input = 1,
    Digest = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum DisconnectReason {
    Finished = 1,
    ProtocolError = 2,
    RetryLimit = 3,
    Desync = 4,
}

/// An input datagram carries exactly the sender-owned portion of the poll.
pub type InputBundleDatagram = InputBundle;
pub type PollDigestDatagram = LockstepPollDigest;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireDatagram {
    HandshakeOffer {
        peer: NetplayPeer,
        config: HandshakeConfig,
    },
    HandshakeAccept {
        peer: NetplayPeer,
        config: HandshakeConfig,
    },
    HandshakeReject {
        session: NetplaySessionId,
        reason: HandshakeMismatch,
    },
    InputBundle(InputBundleDatagram),
    PollDigest(PollDigestDatagram),
    Ack {
        session: NetplaySessionId,
        kind: ReliableDatagramKind,
        ordinal: ControllerPollOrdinal,
    },
    Disconnect {
        session: NetplaySessionId,
        reason: DisconnectReason,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum WireDecodeError {
    #[error("netplay datagram is {size} bytes, maximum is {MAX_NETPLAY_DATAGRAM_SIZE}")]
    Oversized { size: usize },
    #[error("truncated netplay datagram")]
    Truncated,
    #[error("netplay datagram magic does not match")]
    WrongMagic,
    #[error("unsupported netplay wire version {0}")]
    WrongVersion(u16),
    #[error("netplay datagram has {remaining} trailing bytes")]
    TrailingBytes { remaining: usize },
    #[error("unknown {field} tag {tag}")]
    InvalidTag { field: &'static str, tag: u8 },
    #[error("invalid controller port mask {0:#04x}")]
    InvalidPortMask(u8),
    #[error("zero reorder capacity in handshake")]
    ZeroCapacity,
    #[error(transparent)]
    InputBundle(#[from] InputBundleError),
}

impl WireDatagram {
    pub const fn session(self) -> NetplaySessionId {
        match self {
            Self::HandshakeOffer { config, .. } | Self::HandshakeAccept { config, .. } => {
                config.session
            }
            Self::HandshakeReject { session, .. }
            | Self::Ack { session, .. }
            | Self::Disconnect { session, .. } => session,
            Self::InputBundle(bundle) => bundle.session(),
            Self::PollDigest(report) => report.session,
        }
    }

    pub fn encode(self) -> Vec<u8> {
        let (tag, version) = match self {
            Self::HandshakeOffer { config, .. } => (1, config.protocol_version),
            Self::HandshakeAccept { config, .. } => (2, config.protocol_version),
            Self::HandshakeReject { .. } => (3, NETPLAY_PROTOCOL_VERSION),
            Self::InputBundle(_) => (4, NETPLAY_PROTOCOL_VERSION),
            Self::PollDigest(_) => (5, NETPLAY_PROTOCOL_VERSION),
            Self::Ack { .. } => (6, NETPLAY_PROTOCOL_VERSION),
            Self::Disconnect { .. } => (7, NETPLAY_PROTOCOL_VERSION),
        };
        let mut bytes = Vec::with_capacity(MAX_NETPLAY_DATAGRAM_SIZE);
        bytes.extend(NETPLAY_WIRE_MAGIC);
        bytes.extend(version.to_le_bytes());
        bytes.push(tag);
        bytes.extend(self.session().as_bytes());
        match self {
            Self::HandshakeOffer { peer, config } | Self::HandshakeAccept { peer, config } => {
                bytes.push(peer as u8);
                bytes.extend(config.rom_sha256);
                bytes.extend(config.runtime_build);
                bytes.extend(config.simulation_policy.as_bytes());
                bytes.extend([
                    config.tv_type as u8,
                    config.ports.bits(),
                    config.ownership.host.bits(),
                    config.ownership.guest.bits(),
                ]);
                bytes.extend(config.input_delay.polls().to_le_bytes());
                bytes.extend(config.capacity.get().to_le_bytes());
            }
            Self::HandshakeReject { reason, .. } => bytes.push(reason as u8),
            Self::InputBundle(bundle) => {
                bytes.extend(bundle.poll_ordinal().get().to_le_bytes());
                bytes.push(bundle.ports().bits());
                for (_, input) in bundle.inputs() {
                    bytes.extend(input.button.to_le_bytes());
                    bytes.extend(input.stick_x.to_le_bytes());
                    bytes.extend(input.stick_y.to_le_bytes());
                }
            }
            Self::PollDigest(report) => {
                bytes.extend(report.ordinal.get().to_le_bytes());
                bytes.extend(report.digest.as_bytes());
            }
            Self::Ack { kind, ordinal, .. } => {
                bytes.push(kind as u8);
                bytes.extend(ordinal.get().to_le_bytes());
            }
            Self::Disconnect { reason, .. } => bytes.push(reason as u8),
        }
        bytes
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, WireDecodeError> {
        if bytes.len() > MAX_NETPLAY_DATAGRAM_SIZE {
            return Err(WireDecodeError::Oversized { size: bytes.len() });
        }
        let mut reader = Reader(bytes);
        if reader.read()? != NETPLAY_WIRE_MAGIC {
            return Err(WireDecodeError::WrongMagic);
        }
        let version = u16::from_le_bytes(reader.read()?);
        if version != NETPLAY_PROTOCOL_VERSION {
            return Err(WireDecodeError::WrongVersion(version));
        }
        let tag = reader.byte()?;
        let session = NetplaySessionId::from_bytes(reader.read()?);
        let datagram = match tag {
            1 | 2 => {
                let peer = match reader.byte()? {
                    0 => NetplayPeer::Host,
                    1 => NetplayPeer::Guest,
                    tag => return Err(invalid_tag("peer role", tag)),
                };
                let config = reader.handshake_config(session, version)?;
                if tag == 1 {
                    Self::HandshakeOffer { peer, config }
                } else {
                    Self::HandshakeAccept { peer, config }
                }
            }
            3 => Self::HandshakeReject {
                session,
                reason: match reader.byte()? {
                    1 => HandshakeMismatch::ProtocolVersion,
                    2 => HandshakeMismatch::SessionIdentity,
                    3 => HandshakeMismatch::RomIdentity,
                    4 => HandshakeMismatch::RuntimeBuild,
                    5 => HandshakeMismatch::TvType,
                    6 => HandshakeMismatch::PortSet,
                    7 => HandshakeMismatch::PortOwnership,
                    8 => HandshakeMismatch::InputDelay,
                    9 => HandshakeMismatch::Capacity,
                    10 => HandshakeMismatch::SimulationPolicy,
                    11 => HandshakeMismatch::PeerRole,
                    tag => return Err(invalid_tag("handshake rejection reason", tag)),
                },
            },
            4 => Self::InputBundle(reader.input_bundle(session)?),
            5 => Self::PollDigest(LockstepPollDigest {
                session,
                ordinal: reader.ordinal()?,
                digest: SimulationStateDigest::from_bytes(reader.read()?),
            }),
            6 => Self::Ack {
                session,
                kind: match reader.byte()? {
                    1 => ReliableDatagramKind::Input,
                    2 => ReliableDatagramKind::Digest,
                    tag => return Err(invalid_tag("acknowledgment kind", tag)),
                },
                ordinal: reader.ordinal()?,
            },
            7 => Self::Disconnect {
                session,
                reason: match reader.byte()? {
                    1 => DisconnectReason::Finished,
                    2 => DisconnectReason::ProtocolError,
                    3 => DisconnectReason::RetryLimit,
                    4 => DisconnectReason::Desync,
                    tag => return Err(invalid_tag("disconnect reason", tag)),
                },
            },
            tag => return Err(invalid_tag("datagram kind", tag)),
        };
        if !reader.0.is_empty() {
            return Err(WireDecodeError::TrailingBytes {
                remaining: reader.0.len(),
            });
        }
        Ok(datagram)
    }
}

fn invalid_tag(field: &'static str, tag: u8) -> WireDecodeError {
    WireDecodeError::InvalidTag { field, tag }
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn read<const N: usize>(&mut self) -> Result<[u8; N], WireDecodeError> {
        let (bytes, rest) = self
            .0
            .split_first_chunk()
            .ok_or(WireDecodeError::Truncated)?;
        self.0 = rest;
        Ok(*bytes)
    }

    fn byte(&mut self) -> Result<u8, WireDecodeError> {
        let [byte] = self.read()?;
        Ok(byte)
    }

    fn ordinal(&mut self) -> Result<ControllerPollOrdinal, WireDecodeError> {
        Ok(ControllerPollOrdinal::new(u64::from_le_bytes(self.read()?)))
    }

    fn ports(&mut self) -> Result<ControllerPortSet, WireDecodeError> {
        let bits = self.byte()?;
        ControllerPortSet::from_bits(bits).ok_or(WireDecodeError::InvalidPortMask(bits))
    }

    fn handshake_config(
        &mut self,
        session: NetplaySessionId,
        protocol_version: u16,
    ) -> Result<HandshakeConfig, WireDecodeError> {
        Ok(HandshakeConfig {
            session,
            protocol_version,
            rom_sha256: self.read()?,
            runtime_build: self.read()?,
            simulation_policy: SimulationPolicyDigest::from_bytes(self.read()?),
            tv_type: match self.byte()? {
                0 => TvType::Pal,
                1 => TvType::Ntsc,
                2 => TvType::Mpal,
                tag => return Err(invalid_tag("TV standard", tag)),
            },
            ports: self.ports()?,
            ownership: PortOwnership {
                host: self.ports()?,
                guest: self.ports()?,
            },
            input_delay: InputDelay::new(u64::from_le_bytes(self.read()?)),
            capacity: NonZeroU16::new(u16::from_le_bytes(self.read()?))
                .ok_or(WireDecodeError::ZeroCapacity)?,
        })
    }

    fn input_bundle(&mut self, session: NetplaySessionId) -> Result<InputBundle, WireDecodeError> {
        let ordinal = self.ordinal()?;
        let ports = self.ports()?;
        let mut inputs = [ContInput::default(); super::CONTROLLER_PORT_COUNT];
        for port in ports.iter() {
            inputs[port.index()] = ContInput {
                button: u16::from_le_bytes(self.read()?),
                stick_x: i8::from_le_bytes(self.read()?),
                stick_y: i8::from_le_bytes(self.read()?),
            };
        }
        Ok(InputBundle::try_new(
            session,
            ordinal,
            ports.iter().map(|port| (port, inputs[port.index()])),
        )?)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::ControllerPort;

    pub(in crate::multiplayer) fn config() -> HandshakeConfig {
        HandshakeConfig {
            session: NetplaySessionId::from_bytes([0x44; 16]),
            protocol_version: NETPLAY_PROTOCOL_VERSION,
            rom_sha256: [0x55; 32],
            runtime_build: [0x66; 32],
            tv_type: TvType::Ntsc,
            ports: ControllerPortSet::from_ports([ControllerPort::PORT_1, ControllerPort::PORT_3]),
            ownership: PortOwnership {
                host: ControllerPortSet::from_ports([ControllerPort::PORT_1]),
                guest: ControllerPortSet::from_ports([ControllerPort::PORT_3]),
            },
            input_delay: InputDelay::new(2),
            capacity: NonZeroU16::new(8).unwrap(),
            simulation_policy: SimulationPolicyDigest::from_bytes([0x77; 32]),
        }
    }

    fn datagrams() -> [WireDatagram; 7] {
        let config = config();
        let session = config.session;
        let ordinal = ControllerPollOrdinal::new(0x0102_0304_0506_0708);
        let input = InputBundle::try_new(
            session,
            ordinal,
            [
                (
                    ControllerPort::PORT_3,
                    ContInput {
                        button: 0x5678,
                        stick_x: 127,
                        stick_y: -128,
                    },
                ),
                (
                    ControllerPort::PORT_1,
                    ContInput {
                        button: 0x1234,
                        stick_x: -2,
                        stick_y: 1,
                    },
                ),
            ],
        )
        .unwrap();
        [
            WireDatagram::HandshakeOffer {
                peer: NetplayPeer::Host,
                config,
            },
            WireDatagram::HandshakeAccept {
                peer: NetplayPeer::Guest,
                config,
            },
            WireDatagram::HandshakeReject {
                session,
                reason: HandshakeMismatch::SimulationPolicy,
            },
            WireDatagram::InputBundle(input),
            WireDatagram::PollDigest(LockstepPollDigest {
                session,
                ordinal,
                digest: SimulationStateDigest::from_bytes([0x99; 32]),
            }),
            WireDatagram::Ack {
                session,
                kind: ReliableDatagramKind::Digest,
                ordinal,
            },
            WireDatagram::Disconnect {
                session,
                reason: DisconnectReason::Desync,
            },
        ]
    }

    #[test]
    fn the_version_python_reads_is_the_version() {
        assert_eq!(
            version_for_python::SIMULATION_PROTOCOL_VERSION,
            SIMULATION_PROTOCOL_VERSION,
            "set the line in `version_for_python` to the right-hand value"
        );
    }

    #[test]
    fn v1_datagrams_are_canonical_and_reject_every_truncated_prefix() {
        let datagrams = datagrams();
        assert_eq!(datagrams[0].encode().len(), MAX_NETPLAY_DATAGRAM_SIZE);
        let canonical_input = [
            b"FN64NP01\x01\x00\x04".as_slice(),
            &[0x44; 16],
            &[
                8, 7, 6, 5, 4, 3, 2, 1, 0b0101, 0x34, 0x12, 0xfe, 1, 0x78, 0x56, 127, 128,
            ],
        ]
        .concat();
        assert_eq!(datagrams[3].encode(), canonical_input);
        for datagram in datagrams {
            let mut encoded = datagram.encode();
            assert_eq!(WireDatagram::decode(&encoded), Ok(datagram));
            for size in 0..encoded.len() {
                assert_eq!(
                    WireDatagram::decode(&encoded[..size]),
                    Err(WireDecodeError::Truncated)
                );
            }
            encoded.push(0);
            let error = if encoded.len() > MAX_NETPLAY_DATAGRAM_SIZE {
                WireDecodeError::Oversized {
                    size: encoded.len(),
                }
            } else {
                WireDecodeError::TrailingBytes { remaining: 1 }
            };
            assert_eq!(WireDatagram::decode(&encoded), Err(error));
        }
    }

    #[test]
    fn v1_decode_reports_bad_header_port_masks_and_enum_tags() {
        let [offer, _, reject, input, _, ack, disconnect] = datagrams();
        let header = 27;
        let television = header + 1 + 32 * 3;
        for (datagram, offset, value, error) in [
            (input, 0, b'X', WireDecodeError::WrongMagic),
            (input, 8, 2, WireDecodeError::WrongVersion(2)),
            (input, 10, 8, invalid_tag("datagram kind", 8)),
            (
                input,
                header + 8,
                0x10,
                WireDecodeError::InvalidPortMask(0x10),
            ),
            (
                input,
                header + 8,
                0,
                WireDecodeError::InputBundle(InputBundleError::Empty),
            ),
            (offer, header, 2, invalid_tag("peer role", 2)),
            (offer, television, 3, invalid_tag("TV standard", 3)),
            (
                offer,
                television + 2,
                0x80,
                WireDecodeError::InvalidPortMask(0x80),
            ),
            (
                offer,
                MAX_NETPLAY_DATAGRAM_SIZE - 2,
                0,
                WireDecodeError::ZeroCapacity,
            ),
            (
                reject,
                header,
                12,
                invalid_tag("handshake rejection reason", 12),
            ),
            (ack, header, 3, invalid_tag("acknowledgment kind", 3)),
            (disconnect, header, 0, invalid_tag("disconnect reason", 0)),
        ] {
            let mut encoded = datagram.encode();
            encoded[offset] = value;
            assert_eq!(WireDatagram::decode(&encoded), Err(error));
        }
    }

    #[test]
    fn deterministic_wire_corruption_corpus_closes_over_valid_encodings() {
        let mut count = 0;
        let mut validate = |bytes: &[u8]| {
            count += 1;
            if let Ok(decoded) = WireDatagram::decode(bytes) {
                assert_eq!(decoded.encode(), bytes);
            }
        };
        for datagram in datagrams() {
            let mut bytes = datagram.encode();
            for index in 0..bytes.len() {
                for bit in 0..8 {
                    bytes[index] ^= 1 << bit;
                    validate(&bytes);
                    bytes[index] ^= 1 << bit;
                }
            }
        }
        let mut rng = 0x7cd7_a990_u32;
        for size in 0..=2 * MAX_NETPLAY_DATAGRAM_SIZE {
            for _ in 0..8 {
                let mut bytes = vec![0; size];
                for byte in &mut bytes {
                    rng ^= rng << 13;
                    rng ^= rng >> 17;
                    rng ^= rng << 5;
                    *byte = rng as u8;
                }
                validate(&bytes);
            }
        }
        assert_eq!(count, 6_048);
    }

    #[test]
    fn handshake_compatibility_checks_every_field_and_rejects_invalid_agreement() {
        let agreed = config();
        assert_eq!(agreed.validate_compatibility(&agreed), Ok(()));
        let swapped = PortOwnership {
            host: agreed.ownership.guest,
            guest: agreed.ownership.host,
        };
        let cases = [
            (
                HandshakeConfig {
                    protocol_version: 2,
                    ..agreed
                },
                HandshakeMismatch::ProtocolVersion,
            ),
            (
                HandshakeConfig {
                    session: NetplaySessionId::from_bytes([0; 16]),
                    ..agreed
                },
                HandshakeMismatch::SessionIdentity,
            ),
            (
                HandshakeConfig {
                    rom_sha256: [0; 32],
                    ..agreed
                },
                HandshakeMismatch::RomIdentity,
            ),
            (
                HandshakeConfig {
                    runtime_build: [0; 32],
                    ..agreed
                },
                HandshakeMismatch::RuntimeBuild,
            ),
            (
                HandshakeConfig {
                    tv_type: TvType::Pal,
                    ..agreed
                },
                HandshakeMismatch::TvType,
            ),
            (
                HandshakeConfig {
                    ports: ControllerPortSet::from_bits(3).unwrap(),
                    ..agreed
                },
                HandshakeMismatch::PortSet,
            ),
            (
                HandshakeConfig {
                    ownership: swapped,
                    ..agreed
                },
                HandshakeMismatch::PortOwnership,
            ),
            (
                HandshakeConfig {
                    input_delay: InputDelay::new(3),
                    ..agreed
                },
                HandshakeMismatch::InputDelay,
            ),
            (
                HandshakeConfig {
                    capacity: NonZeroU16::new(9).unwrap(),
                    ..agreed
                },
                HandshakeMismatch::Capacity,
            ),
            (
                HandshakeConfig {
                    simulation_policy: SimulationPolicyDigest::from_bytes([0; 32]),
                    ..agreed
                },
                HandshakeMismatch::SimulationPolicy,
            ),
        ];
        for (remote, expected) in cases {
            assert_eq!(agreed.validate_compatibility(&remote), Err(expected));
            assert_eq!(remote.validate_compatibility(&agreed), Err(expected));
        }
        for (invalid, expected) in [
            (
                HandshakeConfig {
                    protocol_version: 0,
                    ..agreed
                },
                HandshakeMismatch::ProtocolVersion,
            ),
            (
                HandshakeConfig {
                    ports: ControllerPortSet::empty(),
                    ..agreed
                },
                HandshakeMismatch::PortSet,
            ),
            (
                HandshakeConfig {
                    ownership: PortOwnership {
                        host: agreed.ports,
                        guest: agreed.ownership.guest,
                    },
                    ..agreed
                },
                HandshakeMismatch::PortOwnership,
            ),
            (
                HandshakeConfig {
                    ownership: PortOwnership {
                        host: ControllerPortSet::empty(),
                        guest: agreed.ownership.guest,
                    },
                    ..agreed
                },
                HandshakeMismatch::PortOwnership,
            ),
            (
                HandshakeConfig {
                    input_delay: InputDelay::new(8),
                    ..agreed
                },
                HandshakeMismatch::Capacity,
            ),
            // Skewed UDP peers need capacity >= 2 * delay + 2: delay=2 requires >= 6.
            (
                HandshakeConfig {
                    input_delay: InputDelay::new(2),
                    capacity: NonZeroU16::new(5).unwrap(),
                    ..agreed
                },
                HandshakeMismatch::Capacity,
            ),
        ] {
            assert_eq!(invalid.validate_compatibility(&invalid), Err(expected));
        }
        let min_valid = HandshakeConfig {
            input_delay: InputDelay::new(2),
            capacity: NonZeroU16::new(6).unwrap(),
            ..agreed
        };
        assert_eq!(min_valid.validate_compatibility(&min_valid), Ok(()));
    }
}

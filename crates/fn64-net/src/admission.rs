//! Withholds every peer's handshake until all peers offer one identity.

use crate::fingerprint::SemanticFingerprint;
use crate::hex;
use fn64_runtime::multiplayer::wire::{HandshakeConfig, HandshakeMismatch};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Zero-based place of a peer in the session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PeerId(pub usize);

impl fmt::Display for PeerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "peer {}", self.0 + 1)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(rename_all = "kebab-case")]
pub enum IdentityField {
    #[error("session")]
    Session,
    #[error("wire protocol version")]
    WireProtocol,
    #[error("ROM SHA-256")]
    Rom,
    #[error("TV type")]
    TvType,
    #[error("simulation protocol version")]
    SimulationProtocol,
    #[error("save type")]
    SaveType,
    #[error("simulation settings digest")]
    SimulationSettings,
    #[error("semantic build fingerprint")]
    Fingerprint,
    #[error("controller ports")]
    Ports,
    #[error("input delay")]
    InputDelay,
    #[error("window capacity")]
    Capacity,
    #[error("controller port ownership")]
    PortOwnership,
    #[error("peer role")]
    Role,
}

impl IdentityField {
    /// The closest reason the runner-facing version 1 wire can carry.
    pub const fn wire_reason(self) -> HandshakeMismatch {
        match self {
            Self::Session => HandshakeMismatch::SessionIdentity,
            Self::WireProtocol => HandshakeMismatch::ProtocolVersion,
            Self::Rom => HandshakeMismatch::RomIdentity,
            Self::TvType => HandshakeMismatch::TvType,
            Self::SimulationProtocol | Self::SaveType | Self::Fingerprint => {
                HandshakeMismatch::RuntimeBuild
            }
            Self::SimulationSettings => HandshakeMismatch::SimulationPolicy,
            Self::Ports => HandshakeMismatch::PortSet,
            Self::InputDelay => HandshakeMismatch::InputDelay,
            Self::Capacity => HandshakeMismatch::Capacity,
            Self::PortOwnership => HandshakeMismatch::PortOwnership,
            Self::Role => HandshakeMismatch::PeerRole,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{field} does not match: {expected}; {found}")]
pub struct IdentityMismatch {
    pub field: IdentityField,
    pub expected: String,
    pub found: String,
}

impl IdentityMismatch {
    pub(crate) fn new(
        field: IdentityField,
        expected: impl fmt::Display,
        found: impl fmt::Display,
    ) -> Self {
        Self {
            field,
            expected: expected.to_string(),
            found: found.to_string(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission {
    /// At least one peer has not offered yet; nobody may be accepted.
    Waiting,
    Admitted,
}

/// Collects one offer per peer. Port ownership is each runner's own two-party
/// view of the session, so the bridge that built those views checks it.
#[derive(Debug)]
pub struct AdmissionGate {
    offers: Vec<Option<HandshakeConfig>>,
}

impl AdmissionGate {
    pub fn new(peers: usize) -> Self {
        assert!(peers >= 2, "a netplay session needs at least two peers");
        Self {
            offers: vec![None; peers],
        }
    }

    /// Record `peer`'s offer and compare it with every offer already held.
    /// A repeated offer must equal the peer's first one.
    pub fn offer(
        &mut self,
        peer: PeerId,
        offer: HandshakeConfig,
    ) -> Result<Admission, IdentityMismatch> {
        validate_offer(peer, &offer)?;
        for (held_by, held) in self.offers.iter().enumerate() {
            if let Some(held) = held {
                compare(PeerId(held_by), held, peer, &offer)?;
            }
        }
        let slot = &mut self.offers[peer.0];
        if let Some(first) = slot {
            if first.ownership != offer.ownership {
                return Err(IdentityMismatch::new(
                    IdentityField::PortOwnership,
                    format_args!("{peer} first offered {:?}", first.ownership),
                    format_args!("then {:?}", offer.ownership),
                ));
            }
        }
        *slot = Some(offer);
        Ok(if self.offers.iter().all(Option::is_some) {
            Admission::Admitted
        } else {
            Admission::Waiting
        })
    }

    pub fn offered(&self, peer: PeerId) -> Option<&HandshakeConfig> {
        self.offers[peer.0].as_ref()
    }
}

/// Checks that need only one offer: the runtime's shape rules, and a v3
/// fingerprint that commits to the fields beside it.
pub(crate) fn validate_offer(peer: PeerId, offer: &HandshakeConfig) -> Result<(), IdentityMismatch> {
    if let Err(reason) = offer.validate_compatibility(offer) {
        let field = match reason {
            HandshakeMismatch::ProtocolVersion => IdentityField::WireProtocol,
            HandshakeMismatch::PortSet => IdentityField::Ports,
            HandshakeMismatch::Capacity => IdentityField::Capacity,
            HandshakeMismatch::PortOwnership => IdentityField::PortOwnership,
            other => unreachable!("an offer cannot disagree with itself: {other}"),
        };
        return Err(IdentityMismatch::new(
            field,
            "a valid session shape",
            format_args!("{peer}: {reason}"),
        ));
    }
    if fingerprint(offer).is_none_or(|fingerprint| !fingerprint.commits_to(offer)) {
        return Err(IdentityMismatch::new(
            IdentityField::Fingerprint,
            "a v3 fingerprint of the offered identity",
            format_args!("{peer} sent {}", hex(&offer.runtime_build)),
        ));
    }
    Ok(())
}

fn fingerprint(offer: &HandshakeConfig) -> Option<SemanticFingerprint> {
    SemanticFingerprint::from_bytes(offer.runtime_build)
}

/// The fingerprint covers the ROM, TV type and settings, so those are compared
/// first; otherwise every mismatch would be reported as a fingerprint one.
pub(crate) fn compare(
    left_peer: PeerId,
    left: &HandshakeConfig,
    right_peer: PeerId,
    right: &HandshakeConfig,
) -> Result<(), IdentityMismatch> {
    let check = |field, equal: bool, show: &dyn Fn(&HandshakeConfig) -> String| {
        if equal {
            return Ok(());
        }
        Err(IdentityMismatch::new(
            field,
            format_args!("{left_peer} has {}", show(left)),
            format_args!("{right_peer} has {}", show(right)),
        ))
    };
    let semantic =
        |offer: &HandshakeConfig| fingerprint(offer).expect("offers are validated before compare");
    let (left_build, right_build) = (semantic(left), semantic(right));

    check(
        IdentityField::Session,
        left.session == right.session,
        &|offer| hex(offer.session.as_bytes()),
    )?;
    check(
        IdentityField::Rom,
        left.rom_sha256 == right.rom_sha256,
        &|offer| hex(&offer.rom_sha256),
    )?;
    check(
        IdentityField::TvType,
        left.tv_type == right.tv_type,
        &|offer| format!("{:?}", offer.tv_type),
    )?;
    check(
        IdentityField::SimulationProtocol,
        left_build.simulation_protocol() == right_build.simulation_protocol(),
        &|offer| semantic(offer).simulation_protocol().to_string(),
    )?;
    check(
        IdentityField::SaveType,
        left_build.save_type() == right_build.save_type(),
        &|offer| format!("{:?}", semantic(offer).save_type()),
    )?;
    check(
        IdentityField::SimulationSettings,
        left.simulation_policy == right.simulation_policy,
        &|offer| hex(offer.simulation_policy.as_bytes()),
    )?;
    check(
        IdentityField::Fingerprint,
        left.runtime_build == right.runtime_build,
        &|offer| hex(&offer.runtime_build),
    )?;
    check(IdentityField::Ports, left.ports == right.ports, &|offer| {
        format!("mask {:#06b}", offer.ports.bits())
    })?;
    check(
        IdentityField::InputDelay,
        left.input_delay == right.input_delay,
        &|offer| format!("{} polls", offer.input_delay.polls()),
    )?;
    check(
        IdentityField::Capacity,
        left.capacity == right.capacity,
        &|offer| format!("{} slots", offer.capacity),
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::fingerprint::{
        SaveTypeMode, SemanticIdentity, SimulationChangesTag, SIMULATION_PROTOCOL_VERSION,
    };
    use fn64_runtime::multiplayer::wire::{
        PortOwnership, SimulationPolicyDigest, NETPLAY_PROTOCOL_VERSION,
    };
    use fn64_runtime::{ControllerPort, ControllerPortSet, InputDelay, NetplaySessionId, TvType};
    use std::num::NonZeroU16;

    pub(crate) fn identity() -> SemanticIdentity {
        SemanticIdentity {
            rom_sha256: [0x11; 32],
            tv_type: TvType::Ntsc,
            save_type: SaveTypeMode::Eeprom4k,
            simulation_settings: SimulationPolicyDigest::from_bytes([0x22; 32]),
        }
    }

    pub(crate) fn offer(identity: SemanticIdentity) -> HandshakeConfig {
        let host = ControllerPortSet::from_ports([ControllerPort::PORT_1]);
        let guest = ControllerPortSet::from_ports([ControllerPort::PORT_2]);
        HandshakeConfig {
            session: NetplaySessionId::from_bytes([0x33; 16]),
            protocol_version: NETPLAY_PROTOCOL_VERSION,
            rom_sha256: identity.rom_sha256,
            runtime_build: *identity.fingerprint().as_bytes(),
            tv_type: identity.tv_type,
            ports: ControllerPortSet::from_ports([ControllerPort::PORT_1, ControllerPort::PORT_2]),
            ownership: PortOwnership { host, guest },
            input_delay: InputDelay::new(2),
            capacity: NonZeroU16::new(8).unwrap(),
            simulation_policy: identity.simulation_settings,
        }
    }

    #[test]
    fn no_peer_is_admitted_until_every_peer_offers_the_same_identity() {
        let mut gate = AdmissionGate::new(3);
        let agreed = offer(identity());
        assert_eq!(gate.offer(PeerId(0), agreed), Ok(Admission::Waiting));
        assert_eq!(gate.offer(PeerId(0), agreed), Ok(Admission::Waiting));
        assert_eq!(gate.offer(PeerId(2), agreed), Ok(Admission::Waiting));
        assert_eq!(gate.offer(PeerId(1), agreed), Ok(Admission::Admitted));
        assert_eq!(gate.offer(PeerId(2), agreed), Ok(Admission::Admitted));
    }

    #[test]
    fn every_identity_mismatch_names_its_exact_field_and_both_values() {
        let agreed = offer(identity());
        let newer_engine = HandshakeConfig {
            runtime_build: *identity()
                .fingerprint_for(SIMULATION_PROTOCOL_VERSION + 1, SimulationChangesTag::of(&[]))
                .as_bytes(),
            ..agreed
        };
        for (other, field, value) in [
            (
                offer(SemanticIdentity {
                    rom_sha256: [0xab; 32],
                    ..identity()
                }),
                IdentityField::Rom,
                "ab".repeat(32),
            ),
            (
                offer(SemanticIdentity {
                    tv_type: TvType::Pal,
                    ..identity()
                }),
                IdentityField::TvType,
                "Pal".into(),
            ),
            (
                offer(SemanticIdentity {
                    save_type: SaveTypeMode::FlashRam,
                    ..identity()
                }),
                IdentityField::SaveType,
                "FlashRam".into(),
            ),
            (
                offer(SemanticIdentity {
                    simulation_settings: SimulationPolicyDigest::from_bytes([0xcd; 32]),
                    ..identity()
                }),
                IdentityField::SimulationSettings,
                "cd".repeat(32),
            ),
            (
                newer_engine,
                IdentityField::SimulationProtocol,
                (SIMULATION_PROTOCOL_VERSION + 1).to_string(),
            ),
            (
                HandshakeConfig {
                    session: NetplaySessionId::from_bytes([0xef; 16]),
                    ..agreed
                },
                IdentityField::Session,
                "ef".repeat(16),
            ),
            (
                HandshakeConfig {
                    input_delay: InputDelay::new(3),
                    ..agreed
                },
                IdentityField::InputDelay,
                "3 polls".into(),
            ),
            (
                HandshakeConfig {
                    capacity: NonZeroU16::new(9).unwrap(),
                    ..agreed
                },
                IdentityField::Capacity,
                "9 slots".into(),
            ),
        ] {
            let mut gate = AdmissionGate::new(2);
            gate.offer(PeerId(0), agreed).unwrap();
            let mismatch = gate.offer(PeerId(1), other).unwrap_err();
            assert_eq!(mismatch.field, field);
            assert_eq!(mismatch.found, format!("peer 2 has {value}"));
            assert!(mismatch.expected.starts_with("peer 1 has "));
            assert_eq!(gate.offered(PeerId(1)), None);
        }
    }

    #[test]
    fn builds_with_equally_many_but_different_simulation_changes_are_refused() {
        let agreed = offer(identity());
        let sibling = HandshakeConfig {
            runtime_build: *identity()
                .fingerprint_for(
                    SIMULATION_PROTOCOL_VERSION,
                    SimulationChangesTag::of(&["1-another-branch"]),
                )
                .as_bytes(),
            ..agreed
        };
        let mut gate = AdmissionGate::new(2);
        gate.offer(PeerId(0), agreed).unwrap();
        let mismatch = gate.offer(PeerId(1), sibling).unwrap_err();
        assert_eq!(mismatch.field, IdentityField::Fingerprint);
        assert_eq!(
            mismatch.found,
            format!("peer 2 has {}", hex(&sibling.runtime_build))
        );
    }

    #[test]
    fn a_fingerprint_that_is_not_v3_or_hides_its_identity_is_refused() {
        for runtime_build in [
            [0x66; 32],
            *SemanticIdentity {
                rom_sha256: [9; 32],
                ..identity()
            }
            .fingerprint()
            .as_bytes(),
        ] {
            let mismatch = AdmissionGate::new(2)
                .offer(
                    PeerId(0),
                    HandshakeConfig {
                        runtime_build,
                        ..offer(identity())
                    },
                )
                .unwrap_err();
            assert_eq!(mismatch.field, IdentityField::Fingerprint);
            assert!(mismatch.found.contains(&hex(&runtime_build)));
        }
    }

    #[test]
    fn a_peer_cannot_change_its_offer() {
        let mut gate = AdmissionGate::new(2);
        let first = offer(identity());
        gate.offer(PeerId(0), first).unwrap();
        let mut swapped = first;
        std::mem::swap(&mut swapped.ownership.host, &mut swapped.ownership.guest);
        let mismatch = gate.offer(PeerId(0), swapped).unwrap_err();
        assert_eq!(mismatch.field, IdentityField::PortOwnership);
    }
}

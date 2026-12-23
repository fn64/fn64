//! Socket-free routing between two runners that each speak `FN64NP01`.

use crate::admission::{Admission, AdmissionGate, IdentityField, IdentityMismatch, PeerId};
use fn64_runtime::multiplayer::wire::{DisconnectReason, NetplayPeer, WireDatagram};
use fn64_runtime::{ControllerPollOrdinal, NetplaySessionId, SimulationStateDigest};
use std::collections::BTreeMap;

/// Digests this far past the compared prefix are not tracked. Runners stay
/// within their handshake window, which is far smaller.
const DIGEST_WINDOW: u64 = 1 << 16;

pub(crate) const SEATS: [NetplayPeer; 2] = [NetplayPeer::Host, NetplayPeer::Guest];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outbound {
    pub to: NetplayPeer,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BridgeStats {
    pub handshakes: u64,
    pub inputs: u64,
    pub digests: u64,
    pub acks: u64,
    /// Undecodable, foreign-session, or sent before admission or after close.
    pub discarded: u64,
    /// Input claiming ports its sender does not own.
    pub misrouted: u64,
}

/// The bridge's own comparison of both runners' digests, independent of the
/// comparison each runner makes.
#[derive(Debug, Default)]
pub struct DigestTally {
    prefix: u64,
    open: BTreeMap<u64, [Option<SimulationStateDigest>; 2]>,
    mismatches: u64,
    first_mismatch: Option<ControllerPollOrdinal>,
}

impl DigestTally {
    fn record(
        &mut self,
        seat: usize,
        ordinal: ControllerPollOrdinal,
        digest: SimulationStateDigest,
    ) {
        let ordinal = ordinal.get();
        if ordinal < self.prefix || ordinal - self.prefix >= DIGEST_WINDOW {
            return;
        }
        self.open.entry(ordinal).or_default()[seat].get_or_insert(digest);
        while let Some([Some(host), Some(guest)]) = self.open.get(&self.prefix) {
            if host != guest {
                self.mismatches += 1;
                self.first_mismatch
                    .get_or_insert(ControllerPollOrdinal::new(self.prefix));
            }
            self.open.remove(&self.prefix);
            self.prefix += 1;
        }
    }

    /// Contiguous polls, from zero, that both runners reported.
    pub const fn compared(&self) -> u64 {
        self.prefix
    }

    pub const fn mismatches(&self) -> u64 {
        self.mismatches
    }

    pub const fn first_mismatch(&self) -> Option<ControllerPollOrdinal> {
        self.first_mismatch
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Phase {
    /// Offers are held here; no runner sees its peer, so none can accept.
    Admitting,
    Routing,
    Refused(IdentityMismatch),
    Disconnected {
        by: NetplayPeer,
        reason: DisconnectReason,
    },
    /// A runner rejected a peer the bridge had admitted.
    RejectedByRunner,
    Expired,
}

/// Holds both handshakes until the peers' identities agree, then relays each
/// runner's datagrams to the other unchanged.
#[derive(Debug)]
pub struct TwoPartyBridge {
    session: NetplaySessionId,
    gate: AdmissionGate,
    phase: Phase,
    stats: BridgeStats,
    digests: DigestTally,
}

impl TwoPartyBridge {
    pub fn new(session: NetplaySessionId) -> Self {
        Self {
            session,
            gate: AdmissionGate::new(SEATS.len()),
            phase: Phase::Admitting,
            stats: BridgeStats::default(),
            digests: DigestTally::default(),
        }
    }

    pub fn receive(&mut self, from: NetplayPeer, bytes: &[u8]) -> Vec<Outbound> {
        let datagram = match WireDatagram::decode(bytes) {
            Ok(datagram) if datagram.session() == self.session => datagram,
            _ => return self.discard(),
        };
        match (&self.phase, datagram) {
            (Phase::Admitting | Phase::Routing, WireDatagram::HandshakeOffer { .. }) => {
                self.receive_offer(from, datagram)
            }
            // The first rejection may have been lost.
            (Phase::Refused(mismatch), WireDatagram::HandshakeOffer { .. }) => {
                vec![reject(self.session, from, mismatch.field)]
            }
            (Phase::Admitting | Phase::Routing, WireDatagram::Disconnect { reason, .. }) => {
                self.phase = Phase::Disconnected { by: from, reason };
                vec![relay(from, datagram)]
            }
            (Phase::Routing, _) => self.route(from, datagram),
            _ => self.discard(),
        }
    }

    fn receive_offer(&mut self, from: NetplayPeer, datagram: WireDatagram) -> Vec<Outbound> {
        let WireDatagram::HandshakeOffer { peer, config } = datagram else {
            unreachable!("caller matched an offer");
        };
        let checked = if peer == from {
            self.gate.offer(peer_id(from), config)
        } else {
            Err(IdentityMismatch::new(
                IdentityField::Role,
                format_args!("this address belongs to the {from:?}"),
                format_args!("the runner claims {peer:?}"),
            ))
        };
        let admission = checked.and_then(|admission| {
            if admission == Admission::Admitted {
                self.check_ownership()?;
            }
            Ok(admission)
        });
        match admission {
            Err(mismatch) => {
                let field = mismatch.field;
                self.phase = Phase::Refused(mismatch);
                SEATS.map(|to| reject(self.session, to, field)).into()
            }
            Ok(Admission::Waiting) => Vec::new(),
            Ok(Admission::Admitted) if self.phase == Phase::Routing => {
                self.stats.handshakes += 1;
                vec![relay(from, datagram)]
            }
            Ok(Admission::Admitted) => {
                self.phase = Phase::Routing;
                self.stats.handshakes += 2;
                SEATS
                    .map(|peer| {
                        let config = *self
                            .gate
                            .offered(peer_id(peer))
                            .expect("every peer offered");
                        relay(peer, WireDatagram::HandshakeOffer { peer, config })
                    })
                    .into()
            }
        }
    }

    fn check_ownership(&self) -> Result<(), IdentityMismatch> {
        let [host, guest] = SEATS.map(|seat| {
            self.gate
                .offered(peer_id(seat))
                .expect("every peer offered")
                .ownership
        });
        if host == guest {
            return Ok(());
        }
        Err(IdentityMismatch::new(
            IdentityField::PortOwnership,
            format_args!("the host has {host:?}"),
            format_args!("the guest has {guest:?}"),
        ))
    }

    fn route(&mut self, from: NetplayPeer, datagram: WireDatagram) -> Vec<Outbound> {
        let offered = self
            .gate
            .offered(peer_id(from))
            .expect("routing starts after every offer");
        match datagram {
            WireDatagram::HandshakeAccept { peer, config } => {
                if peer != from || config != *offered {
                    return self.discard();
                }
                self.stats.handshakes += 1;
            }
            WireDatagram::HandshakeReject { .. } => self.phase = Phase::RejectedByRunner,
            WireDatagram::InputBundle(bundle) => {
                if bundle.ports() != offered.ownership.ports(from) {
                    self.stats.misrouted += 1;
                    return Vec::new();
                }
                self.stats.inputs += 1;
            }
            WireDatagram::PollDigest(report) => {
                self.stats.digests += 1;
                self.digests
                    .record(peer_id(from).0, report.ordinal, report.digest);
            }
            WireDatagram::Ack { .. } => self.stats.acks += 1,
            WireDatagram::HandshakeOffer { .. } | WireDatagram::Disconnect { .. } => {
                unreachable!("receive handles offers and disconnects")
            }
        }
        vec![relay(from, datagram)]
    }

    /// Close a session whose runners both went silent, telling each of them.
    pub fn expire(&mut self) -> Vec<Outbound> {
        if self.is_closed() {
            return Vec::new();
        }
        self.phase = Phase::Expired;
        let bytes = WireDatagram::Disconnect {
            session: self.session,
            reason: DisconnectReason::RetryLimit,
        }
        .encode();
        SEATS
            .map(|to| Outbound {
                to,
                bytes: bytes.clone(),
            })
            .into()
    }

    pub fn has_expired(&self) -> bool {
        self.phase == Phase::Expired
    }

    fn discard(&mut self) -> Vec<Outbound> {
        self.stats.discarded += 1;
        Vec::new()
    }

    pub fn is_routing(&self) -> bool {
        self.phase == Phase::Routing
    }

    pub fn is_closed(&self) -> bool {
        !matches!(self.phase, Phase::Admitting | Phase::Routing)
    }

    pub fn refusal(&self) -> Option<&IdentityMismatch> {
        match &self.phase {
            Phase::Refused(mismatch) => Some(mismatch),
            _ => None,
        }
    }

    pub fn disconnect(&self) -> Option<(NetplayPeer, DisconnectReason)> {
        match self.phase {
            Phase::Disconnected { by, reason } => Some((by, reason)),
            _ => None,
        }
    }

    pub const fn stats(&self) -> BridgeStats {
        self.stats
    }

    pub const fn digests(&self) -> &DigestTally {
        &self.digests
    }
}

const fn peer_id(seat: NetplayPeer) -> PeerId {
    PeerId(seat as usize)
}

fn relay(from: NetplayPeer, datagram: WireDatagram) -> Outbound {
    Outbound {
        to: from.other(),
        bytes: datagram.encode(),
    }
}

fn reject(session: NetplaySessionId, to: NetplayPeer, field: IdentityField) -> Outbound {
    Outbound {
        to,
        bytes: WireDatagram::HandshakeReject {
            session,
            reason: field.wire_reason(),
        }
        .encode(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admission::tests::{identity, offer};
    use crate::fingerprint::SemanticIdentity;
    use fn64_runtime::multiplayer::wire::{
        HandshakeConfig, HandshakeMismatch, ReliableDatagramKind, SimulationPolicyDigest,
    };
    use fn64_runtime::multiplayer::LockstepPollDigest;
    use fn64_runtime::{ContInput, ControllerPort, InputBundle};
    use NetplayPeer::{Guest, Host};

    fn offer_from(peer: NetplayPeer, config: HandshakeConfig) -> Vec<u8> {
        WireDatagram::HandshakeOffer { peer, config }.encode()
    }

    fn bridge() -> TwoPartyBridge {
        TwoPartyBridge::new(offer(identity()).session)
    }

    fn admitted() -> TwoPartyBridge {
        let mut bridge = bridge();
        let config = offer(identity());
        assert!(bridge.receive(Host, &offer_from(Host, config)).is_empty());
        assert_eq!(bridge.receive(Guest, &offer_from(Guest, config)).len(), 2);
        assert!(bridge.is_routing());
        bridge
    }

    fn input(port: ControllerPort, poll: u64) -> Vec<u8> {
        let pad = ContInput {
            button: 0x8000,
            stick_x: 12,
            stick_y: -7,
        };
        WireDatagram::InputBundle(
            InputBundle::try_new(
                offer(identity()).session,
                ControllerPollOrdinal::new(poll),
                [(port, pad)],
            )
            .unwrap(),
        )
        .encode()
    }

    fn digest(poll: u64, fill: u8) -> Vec<u8> {
        WireDatagram::PollDigest(LockstepPollDigest {
            session: offer(identity()).session,
            ordinal: ControllerPollOrdinal::new(poll),
            digest: SimulationStateDigest::from_bytes([fill; 32]),
        })
        .encode()
    }

    fn relayed(to: NetplayPeer, bytes: &[u8]) -> Vec<Outbound> {
        vec![Outbound {
            to,
            bytes: bytes.to_vec(),
        }]
    }

    #[test]
    fn offers_are_withheld_until_both_runners_match_then_cross() {
        let mut bridge = bridge();
        let config = offer(identity());
        let (host, guest) = (offer_from(Host, config), offer_from(Guest, config));
        assert!(bridge.receive(Host, &host).is_empty());
        assert!(bridge.receive(Host, &host).is_empty());
        assert!(!bridge.is_routing());
        let released = bridge.receive(Guest, &guest);
        assert_eq!(
            released,
            [relayed(Guest, &host), relayed(Host, &guest)].concat()
        );
        assert_eq!(bridge.receive(Host, &host), relayed(Guest, &host));
        let accept = WireDatagram::HandshakeAccept {
            peer: Guest,
            config,
        }
        .encode();
        assert_eq!(bridge.receive(Guest, &accept), relayed(Host, &accept));
    }

    #[test]
    fn mismatched_rom_or_settings_rejects_both_runners_with_the_field() {
        for (other, field, reason) in [
            (
                SemanticIdentity {
                    rom_sha256: [7; 32],
                    ..identity()
                },
                IdentityField::Rom,
                HandshakeMismatch::RomIdentity,
            ),
            (
                SemanticIdentity {
                    simulation_settings: SimulationPolicyDigest::from_bytes([7; 32]),
                    ..identity()
                },
                IdentityField::SimulationSettings,
                HandshakeMismatch::SimulationPolicy,
            ),
        ] {
            let mut bridge = bridge();
            bridge.receive(Host, &offer_from(Host, offer(identity())));
            let replies = bridge.receive(Guest, &offer_from(Guest, offer(other)));
            assert_eq!(
                replies.iter().map(|reply| reply.to).collect::<Vec<_>>(),
                SEATS
            );
            for reply in &replies {
                assert_eq!(
                    WireDatagram::decode(&reply.bytes),
                    Ok(WireDatagram::HandshakeReject {
                        session: offer(other).session,
                        reason,
                    })
                );
            }
            assert_eq!(bridge.refusal().unwrap().field, field);
            assert!(bridge.is_closed());
            let retry = bridge.receive(Host, &offer_from(Host, offer(identity())));
            assert_eq!(retry, replies[..1]);
            assert!(bridge
                .receive(Host, &input(ControllerPort::PORT_1, 0))
                .is_empty());
        }
    }

    #[test]
    fn a_runner_on_the_wrong_seat_is_refused() {
        let mut bridge = bridge();
        assert_eq!(
            bridge
                .receive(Guest, &offer_from(Host, offer(identity())))
                .len(),
            2
        );
        assert_eq!(bridge.refusal().unwrap().field, IdentityField::Role);
    }

    #[test]
    fn data_crosses_unchanged_only_after_admission_and_from_its_owner() {
        let session = offer(identity()).session;
        let ack = WireDatagram::Ack {
            session,
            kind: ReliableDatagramKind::Input,
            ordinal: ControllerPollOrdinal::ZERO,
        }
        .encode();
        let host_input = input(ControllerPort::PORT_1, 0);
        let guest_input = input(ControllerPort::PORT_2, 0);

        let mut waiting = bridge();
        for early in [&host_input, &digest(0, 1), &ack] {
            assert!(waiting.receive(Host, early).is_empty());
        }
        assert_eq!(waiting.stats().discarded, 3);

        let mut bridge = admitted();
        assert_eq!(
            bridge.receive(Host, &host_input),
            relayed(Guest, &host_input)
        );
        assert_eq!(
            bridge.receive(Guest, &guest_input),
            relayed(Host, &guest_input)
        );
        assert_eq!(bridge.receive(Guest, &ack), relayed(Host, &ack));
        assert!(bridge.receive(Host, &guest_input).is_empty());
        assert!(bridge.receive(Host, b"FN64NP01 garbage").is_empty());
        let mut foreign = host_input.clone();
        foreign[11] ^= 1;
        assert!(bridge.receive(Host, &foreign).is_empty());
        let stats = bridge.stats();
        assert_eq!(
            (stats.inputs, stats.acks, stats.misrouted, stats.discarded),
            (2, 1, 1, 2)
        );
    }

    #[test]
    fn digests_are_relayed_and_compared_once_despite_reordering_and_repeats() {
        let mut bridge = admitted();
        for (seat, poll, fill) in [
            (Host, 1, 4),
            (Host, 0, 3),
            (Guest, 0, 3),
            (Guest, 0, 3),
            (Guest, 1, 4),
            (Host, 1, 4),
            (Host, 2, 5),
            (Guest, 2, 6),
            (Host, 3, 7),
        ] {
            let bytes = digest(poll, fill);
            assert_eq!(bridge.receive(seat, &bytes), relayed(seat.other(), &bytes));
        }
        let digests = bridge.digests();
        assert_eq!((digests.compared(), digests.mismatches()), (3, 1));
        assert_eq!(
            digests.first_mismatch(),
            Some(ControllerPollOrdinal::new(2))
        );
    }

    #[test]
    fn a_disconnect_reaches_the_peer_and_closes_the_bridge() {
        let mut bridge = admitted();
        let bytes = WireDatagram::Disconnect {
            session: offer(identity()).session,
            reason: DisconnectReason::Finished,
        }
        .encode();
        assert_eq!(bridge.receive(Host, &bytes), relayed(Guest, &bytes));
        assert_eq!(
            bridge.disconnect(),
            Some((Host, DisconnectReason::Finished))
        );
        assert!(bridge.receive(Guest, &digest(0, 1)).is_empty());
    }
}

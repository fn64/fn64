//! Loopback UDP delivery. The host owns simulation advancement and digest comparison.

use super::wire::{
    DisconnectReason, HandshakeConfig, HandshakeMismatch, NetplayPeer, ReliableDatagramKind,
    WireDatagram, WireDecodeError,
};
use super::{
    bounded_input_loopback, BrokerConfigError, BrokeredInputSource, ControllerPollOrdinal,
    ControllerPortSet, InputBundle, InputBundleError, InputIngress, InputMailboxError,
    LockstepPollDigest, NetplaySessionId, SimulationStateDigest,
};
use crate::ContInput;
use std::collections::BTreeMap;
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::num::NonZeroU16;

const DEFAULT_MAX_TRANSMISSIONS: u16 = 12;
// Read the full UDP payload even on platforms that error on a truncated recv.
const UDP_RECEIVE_CAPACITY: usize = 65_536;

/// Bounded retransmission counts for handshake offers and post-handshake
/// reliable datagrams. Defaults match Stage 4's 12-attempt policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UdpRetryPolicy {
    pub handshake_max_transmissions: NonZeroU16,
    pub data_max_transmissions: NonZeroU16,
}

impl UdpRetryPolicy {
    pub const fn new(
        handshake_max_transmissions: NonZeroU16,
        data_max_transmissions: NonZeroU16,
    ) -> Self {
        Self {
            handshake_max_transmissions,
            data_max_transmissions,
        }
    }
}

impl Default for UdpRetryPolicy {
    fn default() -> Self {
        let default = NonZeroU16::new(DEFAULT_MAX_TRANSMISSIONS).expect("nonzero default");
        Self {
            handshake_max_transmissions: default,
            data_max_transmissions: default,
        }
    }
}

type DeliveryKey = (ReliableDatagramKind, ControllerPollOrdinal);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UdpTransportStats {
    pub sent: u64,
    pub duplicates: u64,
    pub discarded: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DatagramDiscard {
    Malformed(WireDecodeError),
    WrongSession { found: NetplaySessionId },
    BeforeHandshake,
    OutsideWindow { ordinal: ControllerPollOrdinal },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UdpTransportEvent {
    Idle,
    Progress,
    Established,
    RemoteDigest(LockstepPollDigest),
    Discarded(DatagramDiscard),
}

#[derive(Debug, thiserror::Error)]
pub enum UdpTransportError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    BrokerConfig(#[from] BrokerConfigError),
    #[error("UDP adapter requires two loopback addresses")]
    LoopbackRequired,
    #[error("netplay handshake rejected: {0}")]
    HandshakeRejected(HandshakeMismatch),
    #[error("netplay handshake exceeded its retry limit")]
    HandshakeTimeout,
    #[error("netplay handshake is still in progress")]
    HandshakePending,
    #[error("netplay transport is closed")]
    Closed,
    #[error("peer disconnected: {0:?}")]
    Disconnected(DisconnectReason),
    #[error("{kind:?} for poll {} exceeded its retry limit", ordinal.get())]
    RetryLimit {
        kind: ReliableDatagramKind,
        ordinal: ControllerPollOrdinal,
    },
    #[error("peer stopped responding: {ticks} retry intervals without a datagram")]
    PeerSilent { ticks: u16 },
    #[error("conflicting {kind:?} datagrams for poll {}", ordinal.get())]
    ConflictingDuplicate {
        kind: ReliableDatagramKind,
        ordinal: ControllerPollOrdinal,
    },
    #[error("expected controller ownership {expected:?}, received {found:?}")]
    PortOwnership {
        expected: ControllerPortSet,
        found: ControllerPortSet,
    },
    #[error("outbound datagram belongs to another session")]
    WrongSession,
    #[error("outbound datagram for poll {} is outside the window starting at {}", ordinal.get(), first.get())]
    OutsideWindow {
        ordinal: ControllerPollOrdinal,
        first: ControllerPollOrdinal,
    },
    #[error("{kind:?} send window is full at poll {}", ordinal.get())]
    SendWindowFull {
        kind: ReliableDatagramKind,
        ordinal: ControllerPollOrdinal,
    },
    #[error("commit report for poll {} is out of order or its input has not been submitted", ordinal.get())]
    UnsubmittedPoll { ordinal: ControllerPollOrdinal },
    #[error("netplay poll ordinal exhausted")]
    OrdinalExhausted,
    #[error(transparent)]
    InputBundle(#[from] InputBundleError),
    #[error(transparent)]
    InputMailbox(#[from] InputMailboxError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HandshakeState {
    Pending { attempts: u16 },
    Established,
    Closed,
}

#[derive(Default)]
struct PollInputs {
    local: Option<InputBundle>,
    remote: Option<InputBundle>,
    submitted: bool,
}

struct PendingSend {
    datagram: WireDatagram,
    attempts: u16,
}

/// The sole producer of a network session's input mailbox. Drive `tick` at
/// a host-chosen resend interval, and drain `receive` independently of guest time.
/// Forward each `RemoteDigest` to the host's digest tracker before receiving again.
pub struct LoopbackUdpTransport {
    socket: UdpSocket,
    receive_buffer: Box<[u8]>,
    config: HandshakeConfig,
    retry_policy: UdpRetryPolicy,
    peer: NetplayPeer,
    handshake: HandshakeState,
    ingress: InputIngress,
    pending: BTreeMap<DeliveryKey, PendingSend>,
    inputs: BTreeMap<ControllerPollOrdinal, PollInputs>,
    input_receipts: Vec<[ContInput; super::CONTROLLER_PORT_COUNT]>,
    digest_receipts: Vec<SimulationStateDigest>,
    reordered_digests: BTreeMap<ControllerPollOrdinal, SimulationStateDigest>,
    next_poll: ControllerPollOrdinal,
    /// Ticks since the established peer was last heard from.
    silent_ticks: u16,
    stats: UdpTransportStats,
}

impl LoopbackUdpTransport {
    pub fn connect(
        socket: UdpSocket,
        remote_address: SocketAddr,
        peer: NetplayPeer,
        config: HandshakeConfig,
    ) -> Result<(Self, BrokeredInputSource), UdpTransportError> {
        Self::connect_with_retry_policy(
            socket,
            remote_address,
            peer,
            config,
            UdpRetryPolicy::default(),
        )
    }

    pub fn connect_with_retry_policy(
        socket: UdpSocket,
        remote_address: SocketAddr,
        peer: NetplayPeer,
        config: HandshakeConfig,
        retry_policy: UdpRetryPolicy,
    ) -> Result<(Self, BrokeredInputSource), UdpTransportError> {
        config
            .validate_shape()
            .map_err(UdpTransportError::HandshakeRejected)?;
        if !socket.local_addr()?.ip().is_loopback() || !remote_address.ip().is_loopback() {
            return Err(UdpTransportError::LoopbackRequired);
        }
        socket.connect(remote_address)?;
        socket.set_nonblocking(true)?;
        let first = ControllerPollOrdinal::ZERO;
        let (ingress, source) = bounded_input_loopback(
            config.session,
            config.ports,
            config.lockstep_config().capacity,
            first,
        )?;
        Ok((
            Self {
                socket,
                receive_buffer: vec![0; UDP_RECEIVE_CAPACITY].into_boxed_slice(),
                config,
                retry_policy,
                peer,
                handshake: HandshakeState::Pending { attempts: 0 },
                ingress,
                pending: BTreeMap::new(),
                inputs: BTreeMap::new(),
                input_receipts: Vec::new(),
                digest_receipts: Vec::new(),
                reordered_digests: BTreeMap::new(),
                next_poll: first,
                silent_ticks: 0,
                stats: UdpTransportStats::default(),
            },
            source,
        ))
    }

    pub fn is_established(&self) -> bool {
        self.handshake == HandshakeState::Established
    }

    pub fn stats(&self) -> UdpTransportStats {
        self.stats
    }

    /// The peer's contribution to an uncommitted poll, as soon as it arrives.
    /// A bridge forwards it while the poll still waits for the other half.
    pub fn remote_contribution(&self, ordinal: ControllerPollOrdinal) -> Option<InputBundle> {
        self.inputs.get(&ordinal).and_then(|poll| poll.remote)
    }

    /// Queue the local peer's owned-port contribution for its target poll.
    /// Supply the startup prefix explicitly, then target `observed + input_delay`.
    /// A peer with empty ownership makes no calls to this method.
    pub fn queue_input(&mut self, contribution: InputBundle) -> Result<(), UdpTransportError> {
        self.require_established()?;
        if contribution.session() != self.config.session {
            return Err(UdpTransportError::WrongSession);
        }
        self.validate_port_ownership(self.peer, contribution.ports())?;
        let ordinal = contribution.poll_ordinal();
        if let Some(existing) = self.inputs.get(&ordinal).and_then(|poll| poll.local) {
            if existing == contribution {
                return Ok(());
            }
            return self.conflict(ReliableDatagramKind::Input, ordinal);
        }
        self.require_send_ordinal(self.next_poll, ordinal)?;
        self.queue_reliable(
            ReliableDatagramKind::Input,
            ordinal,
            WireDatagram::InputBundle(contribution),
        )?;
        self.inputs.entry(ordinal).or_default().local = Some(contribution);
        self.flush_inputs()?;
        Ok(())
    }

    /// Report a committed local poll exactly once, before starting the next poll.
    /// On send-window backpressure retry with the same report after receiving ACKs.
    pub fn queue_digest(&mut self, report: LockstepPollDigest) -> Result<(), UdpTransportError> {
        self.require_established()?;
        if report.session != self.config.session {
            return Err(UdpTransportError::WrongSession);
        }
        let ordinal = report.ordinal;
        let Some(poll) = self.inputs.get(&ordinal) else {
            return Err(UdpTransportError::UnsubmittedPoll { ordinal });
        };
        if ordinal != self.next_poll || !poll.submitted {
            return Err(UdpTransportError::UnsubmittedPoll { ordinal });
        }
        let remote = poll.remote;
        let next = ordinal
            .checked_next()
            .ok_or(UdpTransportError::OrdinalExhausted)?;
        self.queue_reliable(
            ReliableDatagramKind::Digest,
            ordinal,
            WireDatagram::PollDigest(report),
        )?;
        let remote_owns_ports = !self.config.ownership.ports(self.peer.other()).is_empty();
        if remote_owns_ports {
            let remote =
                remote.expect("submitted poll must hold remote input when remote owns ports");
            assert_eq!(
                self.input_receipts.len() as u64,
                ordinal.get(),
                "input receipts stay contiguous with committed poll ordinals"
            );
            let mut receipt = [ContInput::default(); super::CONTROLLER_PORT_COUNT];
            for (port, input) in remote.inputs() {
                receipt[port.index()] = input;
            }
            self.input_receipts.push(receipt);
        }
        self.inputs.remove(&ordinal);
        self.next_poll = next;
        Ok(())
    }

    /// Attempt one transmission of each unacknowledged datagram and flush assembled
    /// input to the mailbox. Call once per retry interval, even during a guest wait.
    pub fn tick(&mut self) -> Result<(), UdpTransportError> {
        match self.handshake {
            HandshakeState::Closed => return Err(UdpTransportError::Closed),
            HandshakeState::Pending { attempts }
                if attempts >= self.retry_policy.handshake_max_transmissions.get() =>
            {
                return self.close(
                    UdpTransportError::HandshakeTimeout,
                    DisconnectReason::RetryLimit,
                );
            }
            HandshakeState::Pending { attempts } => {
                send_datagram(
                    &self.socket,
                    &mut self.stats,
                    WireDatagram::HandshakeOffer {
                        peer: self.peer,
                        config: self.config,
                    },
                    true,
                )?;
                self.handshake = HandshakeState::Pending {
                    attempts: attempts + 1,
                };
                return Ok(());
            }
            HandshakeState::Established => {}
        }

        let max_data = self.retry_policy.data_max_transmissions.get();
        if let Some((&(kind, ordinal), _)) = self
            .pending
            .iter()
            .find(|(_, send)| send.attempts >= max_data)
        {
            return self.close(
                UdpTransportError::RetryLimit { kind, ordinal },
                DisconnectReason::RetryLimit,
            );
        }
        // Exact interleaving closed here: the peer acknowledges everything
        // outstanding, then dies before sending its own input. Nothing is left
        // to retransmit, so no retry limit can fire while the guest waits. A
        // live peer may also have nothing to send, so silence alone proves
        // nothing: repeat the offer, which an established peer must answer.
        if self.silent_ticks >= max_data {
            return self.close(
                UdpTransportError::PeerSilent {
                    ticks: self.silent_ticks,
                },
                DisconnectReason::RetryLimit,
            );
        }
        self.silent_ticks += 1;
        if self.silent_ticks > max_data / 4 {
            self.send(WireDatagram::HandshakeOffer {
                peer: self.peer,
                config: self.config,
            })?;
        }
        self.flush_inputs()?;
        for pending in self.pending.values_mut() {
            send_datagram(&self.socket, &mut self.stats, pending.datagram, false)?;
            pending.attempts += 1;
        }
        Ok(())
    }

    /// Consume at most one UDP datagram. Idle is the non-blocking socket boundary.
    pub fn receive(&mut self) -> Result<UdpTransportEvent, UdpTransportError> {
        if self.handshake == HandshakeState::Closed {
            return Err(UdpTransportError::Closed);
        }
        let handshake_pending = matches!(self.handshake, HandshakeState::Pending { .. });
        let size = match self.socket.recv(&mut self.receive_buffer) {
            Ok(size) => size,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) || (handshake_pending && error.kind() == io::ErrorKind::ConnectionRefused) =>
            {
                return Ok(UdpTransportEvent::Idle);
            }
            Err(error) => return Err(error.into()),
        };
        let datagram = match WireDatagram::decode(&self.receive_buffer[..size]) {
            Ok(datagram) => datagram,
            Err(error) => return Ok(self.discard(DatagramDiscard::Malformed(error))),
        };
        if datagram.session() != self.config.session {
            return Ok(self.discard(DatagramDiscard::WrongSession {
                found: datagram.session(),
            }));
        }
        self.silent_ticks = 0;
        match datagram {
            WireDatagram::HandshakeOffer { peer, config } => {
                self.receive_handshake(peer, config, true)
            }
            WireDatagram::HandshakeAccept { peer, config } => {
                self.receive_handshake(peer, config, false)
            }
            WireDatagram::HandshakeReject { reason, .. } => {
                self.handshake = HandshakeState::Closed;
                Err(UdpTransportError::HandshakeRejected(reason))
            }
            WireDatagram::Disconnect { reason, .. } => {
                self.handshake = HandshakeState::Closed;
                Err(UdpTransportError::Disconnected(reason))
            }
            _ if !self.is_established() => Ok(self.discard(DatagramDiscard::BeforeHandshake)),
            WireDatagram::InputBundle(bundle) => self.receive_input(bundle),
            WireDatagram::PollDigest(report) => self.receive_digest(report),
            WireDatagram::Ack { kind, ordinal, .. } => {
                let key = (kind, ordinal);
                if self
                    .pending
                    .get(&key)
                    .is_some_and(|pending| pending.attempts != 0)
                {
                    self.pending.remove(&key);
                }
                Ok(UdpTransportEvent::Progress)
            }
        }
    }

    /// Best-effort notification. Loss of this datagram is handled by the host's session policy.
    pub fn disconnect(&mut self, reason: DisconnectReason) -> Result<(), UdpTransportError> {
        self.handshake = HandshakeState::Closed;
        self.send(WireDatagram::Disconnect {
            session: self.config.session,
            reason,
        })
    }

    fn receive_handshake(
        &mut self,
        peer: NetplayPeer,
        config: HandshakeConfig,
        offer: bool,
    ) -> Result<UdpTransportEvent, UdpTransportError> {
        let compatibility = if peer == self.peer.other() {
            self.config.validate_compatibility(&config)
        } else {
            Err(HandshakeMismatch::PeerRole)
        };
        if let Err(reason) = compatibility {
            self.handshake = HandshakeState::Closed;
            let _ = self.send(WireDatagram::HandshakeReject {
                session: self.config.session,
                reason,
            });
            return Err(UdpTransportError::HandshakeRejected(reason));
        }
        if offer {
            self.send(WireDatagram::HandshakeAccept {
                peer: self.peer,
                config: self.config,
            })?;
            return Ok(UdpTransportEvent::Progress);
        }
        if self.is_established() {
            return Ok(UdpTransportEvent::Progress);
        }
        self.handshake = HandshakeState::Established;
        Ok(UdpTransportEvent::Established)
    }

    fn receive_input(
        &mut self,
        bundle: InputBundle,
    ) -> Result<UdpTransportEvent, UdpTransportError> {
        let ordinal = bundle.poll_ordinal();
        let kind = ReliableDatagramKind::Input;
        let expected_ports = self.config.ownership.ports(self.peer.other());
        let matches_receipt = receipt_at(&self.input_receipts, ordinal)
            .map(|receipt| {
                bundle.ports() == expected_ports
                    && bundle
                        .inputs()
                        .all(|(port, input)| receipt[port.index()] == input)
            })
            .or_else(|| {
                self.inputs
                    .get(&ordinal)
                    .and_then(|poll| poll.remote)
                    .map(|existing| existing == bundle)
            });
        if let Some(matches) = matches_receipt {
            return self.receive_duplicate(kind, ordinal, matches);
        }
        if !self.in_window(self.next_poll, ordinal) {
            return Ok(self.discard(DatagramDiscard::OutsideWindow { ordinal }));
        }
        if let Err(error) = self.validate_port_ownership(self.peer.other(), bundle.ports()) {
            return self.close(error, DisconnectReason::ProtocolError);
        }
        self.inputs.entry(ordinal).or_default().remote = Some(bundle);
        self.flush_inputs()?;
        self.ack(kind, ordinal)?;
        Ok(UdpTransportEvent::Progress)
    }

    fn receive_digest(
        &mut self,
        report: LockstepPollDigest,
    ) -> Result<UdpTransportEvent, UdpTransportError> {
        let ordinal = report.ordinal;
        let kind = ReliableDatagramKind::Digest;
        let existing = receipt_at(&self.digest_receipts, ordinal)
            .or_else(|| self.reordered_digests.get(&ordinal));
        if let Some(&existing) = existing {
            return self.receive_duplicate(kind, ordinal, existing == report.digest);
        }
        let first = self.next_poll.min(self.digest_prefix_end());
        if !self.in_window(first, ordinal) {
            return Ok(self.discard(DatagramDiscard::OutsideWindow { ordinal }));
        }
        // Send before publishing the receipt so an I/O error leaves delivery retryable.
        self.ack(kind, ordinal)?;
        self.reordered_digests.insert(ordinal, report.digest);
        while let Some(digest) = self.reordered_digests.remove(&self.digest_prefix_end()) {
            self.digest_receipts.push(digest);
        }
        Ok(UdpTransportEvent::RemoteDigest(report))
    }

    fn receive_duplicate(
        &mut self,
        kind: ReliableDatagramKind,
        ordinal: ControllerPollOrdinal,
        matches: bool,
    ) -> Result<UdpTransportEvent, UdpTransportError> {
        if !matches {
            return self.conflict(kind, ordinal);
        }
        self.stats.duplicates += 1;
        self.ack(kind, ordinal)?;
        Ok(UdpTransportEvent::Progress)
    }

    fn flush_inputs(&mut self) -> Result<(), UdpTransportError> {
        let local_empty = self.config.ownership.ports(self.peer).is_empty();
        let remote_empty = self.config.ownership.ports(self.peer.other()).is_empty();
        for (&ordinal, poll) in &mut self.inputs {
            if poll.submitted
                || (poll.local.is_none() && !local_empty)
                || (poll.remote.is_none() && !remote_empty)
            {
                continue;
            }
            let inputs = poll
                .local
                .into_iter()
                .chain(poll.remote)
                .flat_map(InputBundle::inputs);
            let bundle = InputBundle::try_new(self.config.session, ordinal, inputs)?;
            match self.ingress.try_submit(bundle) {
                Ok(()) => poll.submitted = true,
                Err(InputMailboxError::Full(_)) => break,
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    fn queue_reliable(
        &mut self,
        kind: ReliableDatagramKind,
        ordinal: ControllerPollOrdinal,
        datagram: WireDatagram,
    ) -> Result<(), UdpTransportError> {
        let capacity = self.capacity();
        let mut existing = self.pending.range(
            (kind, ControllerPollOrdinal::ZERO)..=(kind, ControllerPollOrdinal::new(u64::MAX)),
        );
        // A missing ACK pins the send window at its oldest outstanding ordinal.
        if let Some((&(_, first), _)) = existing.next() {
            let last = existing.next_back().map_or(first, |(&(_, last), _)| last);
            if ordinal.get().max(last.get()) - ordinal.get().min(first.get()) >= capacity {
                return Err(UdpTransportError::SendWindowFull { kind, ordinal });
            }
        }
        self.pending.insert(
            (kind, ordinal),
            PendingSend {
                datagram,
                attempts: 0,
            },
        );
        Ok(())
    }

    fn validate_port_ownership(
        &self,
        peer: NetplayPeer,
        found: ControllerPortSet,
    ) -> Result<(), UdpTransportError> {
        let expected = self.config.ownership.ports(peer);
        if expected != found {
            return Err(UdpTransportError::PortOwnership { expected, found });
        }
        Ok(())
    }

    fn require_established(&self) -> Result<(), UdpTransportError> {
        match self.handshake {
            HandshakeState::Established => Ok(()),
            HandshakeState::Pending { .. } => Err(UdpTransportError::HandshakePending),
            HandshakeState::Closed => Err(UdpTransportError::Closed),
        }
    }

    fn in_window(&self, first: ControllerPollOrdinal, ordinal: ControllerPollOrdinal) -> bool {
        ordinal.checked_next().is_some()
            && ordinal
                .get()
                .checked_sub(first.get())
                .is_some_and(|distance| distance < self.capacity())
    }

    fn require_send_ordinal(
        &self,
        first: ControllerPollOrdinal,
        ordinal: ControllerPollOrdinal,
    ) -> Result<(), UdpTransportError> {
        if ordinal.checked_next().is_none() {
            return Err(UdpTransportError::OrdinalExhausted);
        }
        if !self.in_window(first, ordinal) {
            return Err(UdpTransportError::OutsideWindow { ordinal, first });
        }
        Ok(())
    }

    fn capacity(&self) -> u64 {
        u64::from(self.config.capacity.get())
    }

    fn digest_prefix_end(&self) -> ControllerPollOrdinal {
        ControllerPollOrdinal::new(self.digest_receipts.len() as u64)
    }

    fn ack(
        &mut self,
        kind: ReliableDatagramKind,
        ordinal: ControllerPollOrdinal,
    ) -> Result<(), UdpTransportError> {
        self.send(WireDatagram::Ack {
            session: self.config.session,
            kind,
            ordinal,
        })
    }

    fn send(&mut self, datagram: WireDatagram) -> Result<(), UdpTransportError> {
        let allow_refused = matches!(self.handshake, HandshakeState::Pending { .. });
        send_datagram(&self.socket, &mut self.stats, datagram, allow_refused)
    }

    fn discard(&mut self, reason: DatagramDiscard) -> UdpTransportEvent {
        self.stats.discarded += 1;
        UdpTransportEvent::Discarded(reason)
    }

    fn close<T>(
        &mut self,
        error: UdpTransportError,
        reason: DisconnectReason,
    ) -> Result<T, UdpTransportError> {
        let _ = self.disconnect(reason);
        Err(error)
    }

    fn conflict<T>(
        &mut self,
        kind: ReliableDatagramKind,
        ordinal: ControllerPollOrdinal,
    ) -> Result<T, UdpTransportError> {
        self.close(
            UdpTransportError::ConflictingDuplicate { kind, ordinal },
            DisconnectReason::ProtocolError,
        )
    }
}

fn send_datagram(
    socket: &UdpSocket,
    stats: &mut UdpTransportStats,
    datagram: WireDatagram,
    allow_connection_refused: bool,
) -> Result<(), UdpTransportError> {
    let bytes = datagram.encode();
    match socket.send(&bytes) {
        Ok(size) if size == bytes.len() => stats.sent += 1,
        Ok(_) => {
            return Err(
                io::Error::new(io::ErrorKind::WriteZero, "partial UDP datagram send").into(),
            )
        }
        Err(error)
            if error.kind() == io::ErrorKind::WouldBlock
                || (allow_connection_refused
                    && error.kind() == io::ErrorKind::ConnectionRefused) => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn receipt_at<T>(receipts: &[T], ordinal: ControllerPollOrdinal) -> Option<&T> {
    let index = usize::try_from(ordinal.get()).ok()?;
    receipts.get(index)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::multiplayer::wire::{tests::config, MAX_NETPLAY_DATAGRAM_SIZE};
    use crate::{
        ControllerInputSource, ControllerPort, DesyncReport, InputPollRequest, InputSourceError,
        LockstepDesyncError, LockstepDigestTracker, LockstepSessionError,
    };
    use std::collections::BTreeSet;
    use std::time::Duration;

    const PEERS: [NetplayPeer; 2] = [NetplayPeer::Host, NetplayPeer::Guest];
    const SOCKET_TIMEOUT: Duration = Duration::from_millis(250);

    fn loopback_socket() -> UdpSocket {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_read_timeout(Some(SOCKET_TIMEOUT)).unwrap();
        socket
    }

    struct Endpoint {
        transport: LoopbackUdpTransport,
        source: BrokeredInputSource,
        digests: LockstepDigestTracker,
    }

    impl Endpoint {
        fn new(relay: &UdpSocket, peer: NetplayPeer, config: HandshakeConfig) -> Self {
            let (transport, source) = LoopbackUdpTransport::connect(
                loopback_socket(),
                relay.local_addr().unwrap(),
                peer,
                config,
            )
            .unwrap();
            // The relay knows the exact count it has sent. Use a bounded wait
            // for each expected packet so scheduling cannot change the fault script.
            transport.socket.set_nonblocking(false).unwrap();
            Self {
                transport,
                source,
                digests: LockstepDigestTracker::new(config.lockstep_config()),
            }
        }
    }

    #[derive(Default)]
    struct FaultCounts {
        dropped: usize,
        duplicated: usize,
        delayed: usize,
        reordered: usize,
        dropped_offers: usize,
        dropped_accepts: usize,
        dropped_acks: usize,
    }

    struct RelayPacket {
        from: usize,
        bytes: Vec<u8>,
    }

    struct LoopbackLab {
        config: HandshakeConfig,
        nodes: [Endpoint; 2],
        relay: UdpSocket,
        addresses: [SocketAddr; 2],
        tick: usize,
        captures: u64,
        first_transmissions: BTreeSet<(usize, Vec<u8>)>,
        deliveries: BTreeMap<usize, Vec<RelayPacket>>,
        forwarded_inputs: BTreeSet<(usize, ControllerPollOrdinal)>,
        furthest_input: [ControllerPollOrdinal; 2],
        faults: FaultCounts,
    }

    impl LoopbackLab {
        fn new(config: HandshakeConfig) -> Self {
            let relay = loopback_socket();
            let nodes = PEERS.map(|peer| Endpoint::new(&relay, peer, config));
            let addresses =
                std::array::from_fn(|i| nodes[i].transport.socket.local_addr().unwrap());
            Self {
                config,
                nodes,
                relay,
                addresses,
                tick: 0,
                captures: 0,
                first_transmissions: BTreeSet::new(),
                deliveries: BTreeMap::new(),
                forwarded_inputs: BTreeSet::new(),
                furthest_input: [ControllerPollOrdinal::ZERO; 2],
                faults: FaultCounts::default(),
            }
        }

        fn sent(&self) -> u64 {
            self.nodes
                .iter()
                .map(|node| node.transport.stats().sent)
                .sum()
        }

        /// Take every datagram the nodes have sent off the relay undelivered,
        /// waiting for the exact count. Returns the last one.
        fn drop_undelivered(&mut self) -> Option<WireDatagram> {
            let mut last = None;
            for _ in self.captures..self.sent() {
                let mut bytes = [0; MAX_NETPLAY_DATAGRAM_SIZE];
                let (size, _) = self.relay.recv_from(&mut bytes).unwrap();
                last = Some(WireDatagram::decode(&bytes[..size]).unwrap());
                self.captures += 1;
            }
            last
        }

        fn round(&mut self) {
            self.tick += 1;
            for node in &mut self.nodes {
                node.transport.tick().unwrap();
            }
            let mut captured = Vec::new();
            for _ in self.captures..self.sent() {
                let mut bytes = [0; MAX_NETPLAY_DATAGRAM_SIZE];
                let (size, address) = self.relay.recv_from(&mut bytes).unwrap();
                let from = self
                    .addresses
                    .iter()
                    .position(|&candidate| candidate == address)
                    .unwrap();
                captured.push((from, bytes[..size].to_vec()));
                self.captures += 1;
            }
            captured.sort();
            for (from, bytes) in captured {
                self.impair(from, bytes);
            }
            for packet in self
                .deliveries
                .remove(&self.tick)
                .unwrap_or_default()
                .into_iter()
                .rev()
            {
                let to = 1 - packet.from;
                if let WireDatagram::InputBundle(bundle) =
                    WireDatagram::decode(&packet.bytes).unwrap()
                {
                    let ordinal = bundle.poll_ordinal();
                    if self.forwarded_inputs.insert((packet.from, ordinal))
                        && ordinal < self.furthest_input[packet.from]
                    {
                        self.faults.reordered += 1;
                    }
                    self.furthest_input[packet.from] =
                        self.furthest_input[packet.from].max(ordinal);
                }
                match self.inject(to, &packet.bytes).unwrap() {
                    UdpTransportEvent::RemoteDigest(report) => self.nodes[to]
                        .digests
                        .receive_remote_digest(report)
                        .unwrap(),
                    UdpTransportEvent::Progress | UdpTransportEvent::Established => {}
                    event => panic!("unexpected relay delivery result: {event:?}"),
                }
            }
        }

        fn impair(&mut self, from: usize, bytes: Vec<u8>) {
            let datagram = WireDatagram::decode(&bytes).unwrap();
            let first = self.first_transmissions.insert((from, bytes.clone()));
            let mut delay = 0;
            let mut duplicate = false;
            if first {
                let drop = match datagram {
                    WireDatagram::HandshakeOffer { .. } if from == 0 => {
                        self.faults.dropped_offers += 1;
                        true
                    }
                    WireDatagram::HandshakeAccept { .. } if from == 1 => {
                        self.faults.dropped_accepts += 1;
                        true
                    }
                    WireDatagram::Ack { ordinal, .. } if ordinal.get() % 4 == 0 => {
                        self.faults.dropped_acks += 1;
                        true
                    }
                    WireDatagram::InputBundle(bundle) => {
                        let ordinal = bundle.poll_ordinal().get();
                        duplicate = ordinal % 4 == 1;
                        delay = usize::from(ordinal % 3 == 1) * 2;
                        ordinal % 5 == 0
                    }
                    WireDatagram::PollDigest(report) => {
                        duplicate = report.ordinal.get() % 3 == 1;
                        delay = usize::from(report.ordinal.get() % 5 == 1) * 2;
                        report.ordinal.get() % 7 == 0
                    }
                    _ => false,
                };
                if drop {
                    self.faults.dropped += 1;
                    return;
                }
            }
            if delay != 0 {
                self.faults.delayed += 1;
            }
            if duplicate {
                self.faults.duplicated += 1;
                self.deliveries
                    .entry(self.tick + delay + 1)
                    .or_default()
                    .push(RelayPacket {
                        from,
                        bytes: bytes.clone(),
                    });
            }
            self.deliveries
                .entry(self.tick + delay)
                .or_default()
                .push(RelayPacket { from, bytes });
        }

        fn inject(
            &mut self,
            to: usize,
            bytes: &[u8],
        ) -> Result<UdpTransportEvent, UdpTransportError> {
            assert_eq!(
                self.relay.send_to(bytes, self.addresses[to]).unwrap(),
                bytes.len()
            );
            self.nodes[to].transport.receive()
        }

        fn until(&mut self, ready: impl Fn(&Self) -> bool) {
            for _ in 0..24 {
                if ready(self) {
                    return;
                }
                self.round();
            }
            panic!("relay condition did not resolve by tick {}", self.tick);
        }

        fn start(&mut self) {
            self.until(|lab| lab.nodes.iter().all(|node| node.transport.is_established()));
            for ordinal in 0..self.config.input_delay.polls() {
                self.queue_input(ControllerPollOrdinal::new(ordinal));
            }
        }

        fn queue_input(&mut self, ordinal: ControllerPollOrdinal) {
            for (node, peer) in self.nodes.iter_mut().zip(PEERS) {
                if !self.config.ownership.ports(peer).is_empty() {
                    node.transport
                        .queue_input(contribution(self.config, peer, ordinal))
                        .unwrap();
                }
            }
        }

        fn commit_poll(
            &mut self,
            ordinal: ControllerPollOrdinal,
        ) -> ([LockstepPollDigest; 2], usize) {
            self.queue_input(ordinal.checked_after(self.config.input_delay).unwrap());
            let request = InputPollRequest::new(self.config.session, ordinal, self.config.ports);
            let expected = InputBundle::try_new(
                self.config.session,
                ordinal,
                self.config
                    .ports
                    .iter()
                    .map(|port| (port, input(port, ordinal))),
            )
            .unwrap();
            let mut ready = [false; 2];
            let mut waits = 0;
            for _ in 0..24 {
                for (slot, node) in ready.iter_mut().zip(&mut self.nodes) {
                    if *slot {
                        continue;
                    }
                    match node.source.take_for_poll(request) {
                        Ok(bundle) => {
                            assert_eq!(bundle, expected);
                            *slot = true;
                        }
                        Err(InputSourceError::Missing { ordinal: missing }) => {
                            assert_eq!(missing, ordinal);
                            waits += 1;
                        }
                        Err(error) => panic!("input source failed at {ordinal:?}: {error:?}"),
                    }
                }
                if ready == [true; 2] {
                    let reports = self.nodes.each_mut().map(|node| {
                        let report = node
                            .digests
                            .record_local_digest(ordinal, fixture_digest(expected))
                            .unwrap();
                        node.transport.queue_digest(report).unwrap();
                        report
                    });
                    return (reports, waits);
                }
                self.round();
            }
            panic!("input never arrived for {ordinal:?}");
        }

        fn settle(&mut self, compared: u64) {
            self.until(|lab| {
                lab.nodes.iter().all(|node| {
                    node.transport.pending.is_empty()
                        && node.digests.next_comparison_ordinal().get() == compared
                }) && lab.deliveries.is_empty()
                    && lab.captures == lab.sent()
            });
        }
    }

    fn input(port: ControllerPort, ordinal: ControllerPollOrdinal) -> ContInput {
        ContInput {
            button: 0x0100 << port.index() | ordinal.get() as u16,
            stick_x: ordinal.get() as i8 - 37,
            stick_y: 17 - port.wire_index() as i8,
        }
    }

    fn contribution(
        config: HandshakeConfig,
        peer: NetplayPeer,
        ordinal: ControllerPollOrdinal,
    ) -> InputBundle {
        InputBundle::try_new(
            config.session,
            ordinal,
            config
                .ownership
                .ports(peer)
                .iter()
                .map(|port| (port, input(port, ordinal))),
        )
        .unwrap()
    }

    fn fixture_digest(bundle: InputBundle) -> SimulationStateDigest {
        let mut bytes = [0; 32];
        bytes[..8].copy_from_slice(&bundle.poll_ordinal().get().to_le_bytes());
        for (port, input) in bundle.inputs() {
            let offset = 8 + port.index() * 4;
            bytes[offset..offset + 4].copy_from_slice(&input.read_data_response());
        }
        SimulationStateDigest::from_bytes(bytes)
    }

    #[test]
    fn fault_injected_loopback_exchanges_startup_delayed_inputs_and_digests() {
        let mut lab = LoopbackLab::new(config());
        lab.start();
        let (startup, mut waits) = lab.commit_poll(ControllerPollOrdinal::ZERO);
        for ordinal in 1..24 {
            waits += lab.commit_poll(ControllerPollOrdinal::new(ordinal)).1;
        }
        lab.settle(24);
        assert!(waits > 0);
        assert!(lab.faults.dropped > 0);
        assert_eq!(lab.faults.dropped_offers, 1);
        assert_eq!(lab.faults.dropped_accepts, 1);
        assert!(lab.faults.dropped_acks > 0);
        assert!(lab.faults.duplicated > 0);
        assert!(lab.faults.delayed > 0);
        assert!(lab.faults.reordered > 0);
        for node in &lab.nodes {
            assert!(node.transport.stats().duplicates > 0);
            assert_eq!(node.transport.stats().discarded, 0);
        }

        let ordinal = ControllerPollOrdinal::ZERO;
        let mut duplicate =
            WireDatagram::InputBundle(contribution(lab.config, NetplayPeer::Host, ordinal))
                .encode();
        assert_eq!(
            lab.inject(1, &duplicate).unwrap(),
            UdpTransportEvent::Progress
        );
        let button_low_byte = duplicate.len() - 4;
        duplicate[button_low_byte] ^= 1;
        assert!(
            matches!(lab.inject(1, &duplicate), Err(UdpTransportError::ConflictingDuplicate {
            kind: ReliableDatagramKind::Input,
            ordinal: conflicting,
        }) if conflicting == ordinal)
        );
        assert!(matches!(
            lab.nodes[1].transport.tick(),
            Err(UdpTransportError::Closed)
        ));

        let mut duplicate = WireDatagram::PollDigest(startup[1]).encode();
        assert_eq!(
            lab.inject(0, &duplicate).unwrap(),
            UdpTransportEvent::Progress
        );
        *duplicate.last_mut().unwrap() ^= 1;
        assert!(
            matches!(lab.inject(0, &duplicate), Err(UdpTransportError::ConflictingDuplicate {
            kind: ReliableDatagramKind::Digest,
            ordinal: conflicting,
        }) if conflicting == ordinal)
        );
    }

    #[test]
    fn loopback_mutated_digest_reports_the_exact_first_diverging_poll() {
        let mut lab = LoopbackLab::new(config());
        lab.start();
        for value in 0..4 {
            lab.commit_poll(ControllerPollOrdinal::new(value));
        }
        lab.settle(4);
        let ordinal = ControllerPollOrdinal::new(4);
        let ([host, guest], _) = lab.commit_poll(ordinal);
        let mut packet = WireDatagram::PollDigest(host).encode();
        *packet.last_mut().unwrap() ^= 1;
        let UdpTransportEvent::RemoteDigest(report) = lab.inject(1, &packet).unwrap() else {
            panic!("expected the mutated remote digest");
        };
        let mut mutated = *host.digest.as_bytes();
        mutated[31] ^= 1;
        assert_eq!(
            lab.nodes[1].digests.receive_remote_digest(report),
            Err(LockstepSessionError::Desync(LockstepDesyncError(
                DesyncReport {
                    ordinal,
                    local: guest.digest,
                    remote: SimulationStateDigest::from_bytes(mutated),
                }
            )))
        );
        assert_eq!(lab.nodes[1].digests.next_comparison_ordinal(), ordinal);
    }

    #[test]
    fn loopback_receive_is_nonblocking_and_sends_an_offer_on_tick() {
        let config = config();
        let relay = loopback_socket();
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let address = socket.local_addr().unwrap();
        let (mut transport, _) = LoopbackUdpTransport::connect(
            socket,
            relay.local_addr().unwrap(),
            NetplayPeer::Host,
            config,
        )
        .unwrap();
        assert_eq!(transport.receive().unwrap(), UdpTransportEvent::Idle);
        transport.tick().unwrap();
        let mut buffer = [0; MAX_NETPLAY_DATAGRAM_SIZE];
        let (size, from) = relay.recv_from(&mut buffer).unwrap();
        assert_eq!(from, address);
        assert_eq!(
            WireDatagram::decode(&buffer[..size]),
            Ok(WireDatagram::HandshakeOffer {
                peer: NetplayPeer::Host,
                config
            })
        );
    }

    #[test]
    fn loopback_filters_bad_packets_and_rejects_unowned_ports() {
        let mut lab = LoopbackLab::new(config());
        let session = lab.config.session;
        let wrong_session = NetplaySessionId::from_bytes([0x88; 16]);
        let ordinal = ControllerPollOrdinal::new(88);
        let before_handshake =
            WireDatagram::InputBundle(contribution(lab.config, NetplayPeer::Host, ordinal));
        assert_eq!(
            lab.inject(1, &before_handshake.encode()).unwrap(),
            UdpTransportEvent::Discarded(DatagramDiscard::BeforeHandshake)
        );
        lab.start();
        let oversized = [0; 2_048];
        assert_eq!(
            lab.inject(1, &oversized).unwrap(),
            UdpTransportEvent::Discarded(DatagramDiscard::Malformed(WireDecodeError::Oversized {
                size: oversized.len()
            }))
        );
        let wrong = WireDatagram::Disconnect {
            session: wrong_session,
            reason: DisconnectReason::Finished,
        };
        assert_eq!(
            lab.inject(1, &wrong.encode()).unwrap(),
            UdpTransportEvent::Discarded(DatagramDiscard::WrongSession {
                found: wrong_session
            })
        );
        let impossible = WireDatagram::PollDigest(LockstepPollDigest {
            session,
            ordinal,
            digest: SimulationStateDigest::from_bytes([0; 32]),
        });
        assert_eq!(
            lab.inject(1, &impossible.encode()).unwrap(),
            UdpTransportEvent::Discarded(DatagramDiscard::OutsideWindow { ordinal })
        );
        let wrong_owner = WireDatagram::InputBundle(contribution(
            lab.config,
            NetplayPeer::Guest,
            ControllerPollOrdinal::ZERO,
        ));
        assert!(matches!(
            lab.inject(1, &wrong_owner.encode()),
            Err(UdpTransportError::PortOwnership { .. })
        ));
        assert_eq!(lab.nodes[1].transport.stats().discarded, 4);
        assert!(!lab.nodes[1].transport.is_established());
    }

    #[test]
    fn loopback_handshake_rejects_an_incompatible_offer_and_notifies_the_peer() {
        let config = config();
        let mut lab = LoopbackLab::new(config);
        let offer = WireDatagram::HandshakeOffer {
            peer: NetplayPeer::Host,
            config: HandshakeConfig {
                runtime_build: [0x23; 32],
                ..config
            },
        };
        assert!(matches!(
            lab.inject(1, &offer.encode()),
            Err(UdpTransportError::HandshakeRejected(
                HandshakeMismatch::RuntimeBuild
            ))
        ));
        let mut buffer = [0; MAX_NETPLAY_DATAGRAM_SIZE];
        let (size, from) = lab.relay.recv_from(&mut buffer).unwrap();
        assert_eq!(from, lab.addresses[1]);
        let rejection = WireDatagram::HandshakeReject {
            session: config.session,
            reason: HandshakeMismatch::RuntimeBuild,
        };
        assert_eq!(WireDatagram::decode(&buffer[..size]), Ok(rejection));
        assert!(matches!(
            lab.inject(0, &buffer[..size]),
            Err(UdpTransportError::HandshakeRejected(
                HandshakeMismatch::RuntimeBuild
            ))
        ));
        assert!(lab
            .nodes
            .iter()
            .all(|node| !node.transport.is_established()));
    }

    #[test]
    fn loopback_empty_ownership_needs_no_contribution_from_that_peer() {
        let mut config = config();
        config.ownership.host = config.ports;
        config.ownership.guest = ControllerPortSet::empty();
        let mut lab = LoopbackLab::new(config);
        lab.start();
        lab.commit_poll(ControllerPollOrdinal::ZERO);
        lab.commit_poll(ControllerPollOrdinal::new(1));
        lab.settle(2);
    }

    #[test]
    fn loopback_retransmission_is_bounded_for_handshake_and_reliable_data() {
        let mut lab = LoopbackLab::new(config());
        for _ in 0..DEFAULT_MAX_TRANSMISSIONS {
            lab.nodes[0].transport.tick().unwrap();
        }
        assert!(matches!(
            lab.nodes[0].transport.tick(),
            Err(UdpTransportError::HandshakeTimeout)
        ));
        assert_eq!(
            lab.nodes[0].transport.stats().sent,
            u64::from(DEFAULT_MAX_TRANSMISSIONS) + 1
        );

        let mut lab = LoopbackLab::new(config());
        lab.start();
        for _ in 0..DEFAULT_MAX_TRANSMISSIONS {
            lab.nodes[0].transport.tick().unwrap();
        }
        assert!(matches!(
            lab.nodes[0].transport.tick(),
            Err(UdpTransportError::RetryLimit {
                kind: ReliableDatagramKind::Input,
                ordinal: ControllerPollOrdinal::ZERO,
            })
        ));
        assert!(matches!(
            lab.nodes[0].transport.tick(),
            Err(UdpTransportError::Closed)
        ));
    }

    #[test]
    fn loopback_rejects_pre_commit_conflicting_input_and_reordered_digest() {
        // Pre-commit conflicting remote input: poll 0 remote contribution arrives
        // and sits pending (uncommitted), then a mutated copy arrives for poll 0.
        let mut lab = LoopbackLab::new(config());
        lab.start();
        let poll0 = ControllerPollOrdinal::ZERO;
        let first_input =
            WireDatagram::InputBundle(contribution(lab.config, NetplayPeer::Host, poll0)).encode();
        assert_eq!(
            lab.inject(1, &first_input).unwrap(),
            UdpTransportEvent::Progress
        );
        let mut mutated_input = first_input;
        let button_low_byte = mutated_input.len() - 4;
        mutated_input[button_low_byte] ^= 1;
        assert!(matches!(
            lab.inject(1, &mutated_input),
            Err(UdpTransportError::ConflictingDuplicate {
                kind: ReliableDatagramKind::Input,
                ordinal,
            }) if ordinal == poll0
        ));

        // Pre-commit conflicting reordered remote digest: poll 1 digest arrives
        // out of order (above digest_prefix_end == 0), then a mutated copy arrives.
        let mut lab = LoopbackLab::new(config());
        lab.start();
        let poll1 = ControllerPollOrdinal::new(1);
        let digest_report = LockstepPollDigest {
            session: lab.config.session,
            ordinal: poll1,
            digest: SimulationStateDigest::from_bytes([0x42; 32]),
        };
        let first_digest = WireDatagram::PollDigest(digest_report).encode();
        assert_eq!(
            lab.inject(0, &first_digest).unwrap(),
            UdpTransportEvent::RemoteDigest(digest_report)
        );
        let mut mutated_digest = first_digest;
        *mutated_digest.last_mut().unwrap() ^= 1;
        assert!(matches!(
            lab.inject(0, &mutated_digest),
            Err(UdpTransportError::ConflictingDuplicate {
                kind: ReliableDatagramKind::Digest,
                ordinal,
            }) if ordinal == poll1
        ));
    }

    #[test]
    fn custom_retry_policy_honors_extended_handshake_and_data_budgets() {
        let host_socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let peer_socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let peer_addr = peer_socket.local_addr().unwrap();
        let policy =
            UdpRetryPolicy::new(NonZeroU16::new(20).unwrap(), NonZeroU16::new(15).unwrap());
        let (mut transport, _source) = LoopbackUdpTransport::connect_with_retry_policy(
            host_socket,
            peer_addr,
            NetplayPeer::Host,
            config(),
            policy,
        )
        .unwrap();
        for _ in 0..20 {
            transport.tick().unwrap();
        }
        assert!(matches!(
            transport.tick(),
            Err(UdpTransportError::HandshakeTimeout)
        ));
        assert_eq!(transport.stats().sent, 21);

        // Verify custom data retry budget exceeds the default 12 attempts.
        let host_socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let guest_socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let host_addr = host_socket.local_addr().unwrap();
        let guest_addr = guest_socket.local_addr().unwrap();
        let (mut host, _hs) = LoopbackUdpTransport::connect_with_retry_policy(
            host_socket,
            guest_addr,
            NetplayPeer::Host,
            config(),
            policy,
        )
        .unwrap();
        let (mut guest, _gs) = LoopbackUdpTransport::connect_with_retry_policy(
            guest_socket,
            host_addr,
            NetplayPeer::Guest,
            config(),
            policy,
        )
        .unwrap();
        // `tick` spends one transmission of the 20-attempt handshake budget per call and the
        // sockets are non-blocking. Ticking again straight after an empty `receive` spent the
        // whole budget before the peer's offer was readable when the host was loaded (#397), so
        // each round waits, up to a wall-clock limit, for the in-flight offers before it ticks.
        for _round in 0..3 {
            if host.is_established() && guest.is_established() {
                break;
            }
            host.tick().unwrap();
            guest.tick().unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !(host.is_established() && guest.is_established())
                && std::time::Instant::now() < deadline
            {
                let mut idle = true;
                for transport in [&mut host, &mut guest] {
                    while transport.receive().unwrap() != UdpTransportEvent::Idle {
                        idle = false;
                    }
                }
                if idle {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
        assert!(
            host.is_established() && guest.is_established(),
            "loopback handshake did not complete within three offer rounds"
        );
        host.queue_input(contribution(
            config(),
            NetplayPeer::Host,
            ControllerPollOrdinal::ZERO,
        ))
        .unwrap();
        // Drop peer ACKs by not calling guest.receive(); 15 ticks succeed, 16th fails.
        for _ in 0..15 {
            host.tick().unwrap();
        }
        assert!(matches!(
            host.tick(),
            Err(UdpTransportError::RetryLimit {
                kind: ReliableDatagramKind::Input,
                ordinal: ControllerPollOrdinal::ZERO,
            })
        ));
    }

    /// Both peers hold every acknowledgment; only the guest's next input is
    /// missing, and the relay is empty.
    fn fully_acknowledged_pair() -> (LoopbackLab, InputPollRequest) {
        let config = config();
        let mut lab = LoopbackLab::new(config);
        lab.start();
        lab.until(|lab| {
            lab.nodes
                .iter()
                .all(|node| node.transport.pending.is_empty())
        });
        for poll in 0..config.input_delay.polls() {
            let ordinal = ControllerPollOrdinal::new(poll);
            let request = InputPollRequest::new(config.session, ordinal, config.ports);
            for node in &mut lab.nodes {
                node.source.take_for_poll(request).unwrap();
            }
        }
        let next = ControllerPollOrdinal::new(config.input_delay.polls());
        lab.drop_undelivered();
        let request = InputPollRequest::new(config.session, next, config.ports);
        (lab, request)
    }

    #[test]
    fn a_peer_that_dies_after_acknowledging_everything_times_out_the_survivor() {
        let (mut lab, request) = fully_acknowledged_pair();
        // The guest is dead: nothing takes the host's datagrams off the relay.
        let survivor = &mut lab.nodes[0];
        survivor.transport.socket.set_nonblocking(true).unwrap();
        assert!(survivor.transport.pending.is_empty());
        assert!(matches!(
            survivor.source.take_for_poll(request),
            Err(InputSourceError::Missing { .. })
        ));
        survivor.transport.silent_ticks = 0;
        for _ in 0..DEFAULT_MAX_TRANSMISSIONS {
            survivor.transport.tick().unwrap();
            assert_eq!(
                survivor.transport.receive().unwrap(),
                UdpTransportEvent::Idle
            );
        }
        assert!(matches!(
            survivor.transport.tick(),
            Err(UdpTransportError::PeerSilent {
                ticks: DEFAULT_MAX_TRANSMISSIONS
            })
        ));
        assert!(matches!(
            survivor.transport.tick(),
            Err(UdpTransportError::Closed)
        ));

        assert_eq!(
            lab.drop_undelivered(),
            Some(WireDatagram::Disconnect {
                session: request.session,
                reason: DisconnectReason::RetryLimit,
            })
        );
    }

    #[test]
    fn a_live_peer_with_nothing_to_send_never_times_out() {
        let (mut lab, _) = fully_acknowledged_pair();
        for _ in 0..4 * DEFAULT_MAX_TRANSMISSIONS {
            // Only the host ticks, so the guest speaks only when probed.
            let before = lab.nodes.each_ref().map(|node| node.transport.stats().sent);
            lab.nodes[0].transport.tick().unwrap();
            let mut bytes = [0; MAX_NETPLAY_DATAGRAM_SIZE];
            if lab.nodes[0].transport.stats().sent != before[0] {
                let (size, _) = lab.relay.recv_from(&mut bytes).unwrap();
                lab.inject(1, &bytes[..size]).unwrap();
                assert_eq!(lab.nodes[1].transport.stats().sent, before[1] + 1);
                let (size, _) = lab.relay.recv_from(&mut bytes).unwrap();
                assert_eq!(
                    lab.inject(0, &bytes[..size]).unwrap(),
                    UdpTransportEvent::Progress
                );
            }
            assert!(lab.nodes[0].transport.silent_ticks <= DEFAULT_MAX_TRANSMISSIONS / 4 + 1);
        }
    }
}

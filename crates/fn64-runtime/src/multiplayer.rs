//! Deterministic controller-input transport for local replay and delayed lockstep.
//!
//! This module owns no socket, executor, RDRAM, clock, or renderer. A transport
//! producer can submit immutable future input bundles through the bounded
//! ingress, while the simulation thread exclusively owns the consumer and
//! asks for one exact controller-poll ordinal at the authoritative SI poll.
//! Missing input is an error and never becomes an inferred neutral input.
//!
//! This is not rollback netcode. The whole-function execution lane cannot
//! serialize an arbitrary native coroutine continuation; see `docs/DESIGN.md`
//! "Instruction-exact savestate transplant is NOT REPRESENTABLE here".

use crate::si::ContInput;
use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::num::NonZeroUsize;
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};

mod lockstep;
pub use lockstep::{
    DesyncReport, LockstepDesyncError, LockstepPollDigest, LockstepSessionConfig,
    LockstepSessionError, LoopbackLockstepSession, SimulationStateDigest,
};

pub const CONTROLLER_PORT_COUNT: usize = 4;

/// One physical N64 controller port, indexed exactly as the PIF model indexes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ControllerPort(u8);

impl ControllerPort {
    pub const PORT_1: Self = Self(0);
    pub const PORT_2: Self = Self(1);
    pub const PORT_3: Self = Self(2);
    pub const PORT_4: Self = Self(3);
    pub const ALL: [Self; CONTROLLER_PORT_COUNT] =
        [Self::PORT_1, Self::PORT_2, Self::PORT_3, Self::PORT_4];

    pub const fn index(self) -> usize {
        self.0 as usize
    }

    pub const fn wire_index(self) -> u8 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("controller port {index} is outside physical ports 0..=3")]
pub struct ControllerPortError {
    pub index: usize,
}

impl TryFrom<usize> for ControllerPort {
    type Error = ControllerPortError;

    fn try_from(index: usize) -> Result<Self, Self::Error> {
        if index < CONTROLLER_PORT_COUNT {
            Ok(Self(index as u8))
        } else {
            Err(ControllerPortError { index })
        }
    }
}

impl TryFrom<u8> for ControllerPort {
    type Error = ControllerPortError;

    fn try_from(index: u8) -> Result<Self, Self::Error> {
        Self::try_from(usize::from(index))
    }
}

impl From<ControllerPort> for usize {
    fn from(port: ControllerPort) -> Self {
        port.index()
    }
}

impl From<ControllerPort> for u8 {
    fn from(port: ControllerPort) -> Self {
        port.wire_index()
    }
}

/// A compact set of physical controller ports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ControllerPortSet(u8);

impl ControllerPortSet {
    const VALID_BITS: u8 = (1 << CONTROLLER_PORT_COUNT) - 1;

    pub const fn empty() -> Self {
        Self(0)
    }

    pub fn from_ports(ports: impl IntoIterator<Item = ControllerPort>) -> Self {
        let mut set = Self::empty();
        for port in ports {
            set.insert(port);
        }
        set
    }

    pub const fn from_bits(bits: u8) -> Option<Self> {
        if bits & !Self::VALID_BITS == 0 {
            Some(Self(bits))
        } else {
            None
        }
    }

    pub const fn bits(self) -> u8 {
        self.0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub const fn len(self) -> usize {
        self.0.count_ones() as usize
    }

    pub const fn contains(self, port: ControllerPort) -> bool {
        self.0 & (1 << port.0) != 0
    }

    pub fn insert(&mut self, port: ControllerPort) {
        self.0 |= 1 << port.0;
    }

    pub fn iter(self) -> impl Iterator<Item = ControllerPort> {
        ControllerPort::ALL
            .into_iter()
            .filter(move |port| self.contains(*port))
    }
}

/// Successful-read ordinal for one physical port.
///
/// Scripted evidence counts these independently per port. It is intentionally
/// distinct from [`ControllerPollOrdinal`]: channel prefixes and port
/// presence can make the per-port counters diverge.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ControllerReadOrdinal(u64);

impl ControllerReadOrdinal {
    pub const ZERO: Self = Self(0);

    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Authoritative SI/PIF read-transaction ordinal for a fixed session port set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ControllerPollOrdinal(u64);

impl ControllerPollOrdinal {
    pub const ZERO: Self = Self(0);

    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    pub const fn get(self) -> u64 {
        self.0
    }

    pub const fn checked_next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }

    pub const fn checked_after(self, delay: InputDelay) -> Option<Self> {
        match self.0.checked_add(delay.0) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }
}

/// Delayed-lockstep lead measured in authoritative SI/PIF polls.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InputDelay(u64);

impl InputDelay {
    pub const fn new(polls: u64) -> Self {
        Self(polls)
    }

    pub const fn polls(self) -> u64 {
        self.0
    }
}

/// Opaque session identity supplied by the session layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NetplaySessionId([u8; 16]);

impl NetplaySessionId {
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }
}

/// Complete input for the session's fixed port set at one SI/PIF poll.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputBundle {
    session: NetplaySessionId,
    poll_ordinal: ControllerPollOrdinal,
    inputs: [Option<ContInput>; CONTROLLER_PORT_COUNT],
    ports: ControllerPortSet,
}

impl InputBundle {
    pub fn try_new(
        session: NetplaySessionId,
        poll_ordinal: ControllerPollOrdinal,
        inputs: impl IntoIterator<Item = (ControllerPort, ContInput)>,
    ) -> Result<Self, InputBundleError> {
        let mut slots = [None; CONTROLLER_PORT_COUNT];
        let mut ports = ControllerPortSet::empty();
        for (port, input) in inputs {
            if ports.contains(port) {
                return Err(InputBundleError::DuplicatePort { port });
            }
            ports.insert(port);
            slots[port.index()] = Some(input);
        }
        if ports.is_empty() {
            return Err(InputBundleError::Empty);
        }
        Ok(Self {
            session,
            poll_ordinal,
            inputs: slots,
            ports,
        })
    }

    pub const fn session(self) -> NetplaySessionId {
        self.session
    }

    pub const fn poll_ordinal(self) -> ControllerPollOrdinal {
        self.poll_ordinal
    }

    pub const fn ports(self) -> ControllerPortSet {
        self.ports
    }

    pub fn input(self, port: ControllerPort) -> Option<ContInput> {
        self.inputs[port.index()]
    }

    pub fn inputs(self) -> impl Iterator<Item = (ControllerPort, ContInput)> {
        self.ports.iter().map(move |port| {
            (
                port,
                self.inputs[port.index()].expect("port set and slots agree"),
            )
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InputBundleError {
    #[error("input bundle names no controller ports")]
    Empty,
    #[error(
        "input bundle names controller port {} more than once",
        port.wire_index()
    )]
    DuplicatePort { port: ControllerPort },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputPollRequest {
    pub session: NetplaySessionId,
    pub poll_ordinal: ControllerPollOrdinal,
    pub ports: ControllerPortSet,
}

impl InputPollRequest {
    pub const fn new(
        session: NetplaySessionId,
        poll_ordinal: ControllerPollOrdinal,
        ports: ControllerPortSet,
    ) -> Self {
        Self {
            session,
            poll_ordinal,
            ports,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BrokerConfigError {
    #[error("input broker requires at least one active port")]
    EmptyPortSet,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BrokerSubmitError {
    #[error("input bundle belongs to another session")]
    WrongSession {
        expected: NetplaySessionId,
        found: NetplaySessionId,
    },
    #[error(
        "input bundle port set {:#06b} does not match session port set {:#06b}",
        found.bits(),
        expected.bits()
    )]
    WrongPorts {
        expected: ControllerPortSet,
        found: ControllerPortSet,
    },
    #[error(
        "input ordinal {} is stale; next expected ordinal is {}",
        found.get(),
        expected.get()
    )]
    Stale {
        expected: ControllerPollOrdinal,
        found: ControllerPollOrdinal,
    },
    #[error(
        "input ordinal {} is outside the {capacity}-poll window beginning at {}",
        found.get(),
        expected.get()
    )]
    OutsideWindow {
        expected: ControllerPollOrdinal,
        found: ControllerPollOrdinal,
        capacity: usize,
    },
    #[error("input ordinal {} was submitted twice", ordinal.get())]
    Duplicate {
        ordinal: ControllerPollOrdinal,
    },
    #[error(
        "input ordinal {} was resubmitted with different input",
        ordinal.get()
    )]
    ConflictingDuplicate {
        ordinal: ControllerPollOrdinal,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitDisposition {
    Ready,
    QueuedAhead {
        first_missing: ControllerPollOrdinal,
    },
}

/// Simulation-owned bounded reorder buffer.
#[derive(Debug)]
pub struct DeterministicInputBroker {
    session: NetplaySessionId,
    ports: ControllerPortSet,
    capacity: NonZeroUsize,
    next: ControllerPollOrdinal,
    pending: BTreeMap<ControllerPollOrdinal, InputBundle>,
}

impl DeterministicInputBroker {
    pub fn new(
        session: NetplaySessionId,
        ports: ControllerPortSet,
        capacity: NonZeroUsize,
        first: ControllerPollOrdinal,
    ) -> Result<Self, BrokerConfigError> {
        if ports.is_empty() {
            return Err(BrokerConfigError::EmptyPortSet);
        }
        Ok(Self {
            session,
            ports,
            capacity,
            next: first,
            pending: BTreeMap::new(),
        })
    }

    pub fn submit(&mut self, bundle: InputBundle) -> Result<SubmitDisposition, BrokerSubmitError> {
        if bundle.session != self.session {
            return Err(BrokerSubmitError::WrongSession {
                expected: self.session,
                found: bundle.session,
            });
        }
        if bundle.ports != self.ports {
            return Err(BrokerSubmitError::WrongPorts {
                expected: self.ports,
                found: bundle.ports,
            });
        }
        let ordinal = bundle.poll_ordinal;
        if ordinal < self.next {
            return Err(BrokerSubmitError::Stale {
                expected: self.next,
                found: ordinal,
            });
        }
        let distance = ordinal.get() - self.next.get();
        let outside_window =
            u64::try_from(self.capacity.get()).is_ok_and(|capacity| distance >= capacity);
        if outside_window {
            return Err(BrokerSubmitError::OutsideWindow {
                expected: self.next,
                found: ordinal,
                capacity: self.capacity.get(),
            });
        }
        if let Some(existing) = self.pending.get(&ordinal) {
            return Err(if existing == &bundle {
                BrokerSubmitError::Duplicate { ordinal }
            } else {
                BrokerSubmitError::ConflictingDuplicate { ordinal }
            });
        }
        self.pending.insert(ordinal, bundle);
        Ok(if ordinal == self.next {
            SubmitDisposition::Ready
        } else {
            SubmitDisposition::QueuedAhead {
                first_missing: self.next,
            }
        })
    }

    fn take(&mut self, request: InputPollRequest) -> Result<InputBundle, InputSourceError> {
        validate_request(self.session, self.ports, self.next, request)?;
        let next = self
            .next
            .checked_next()
            .ok_or(InputSourceError::OrdinalExhausted)?;
        let bundle = self
            .pending
            .remove(&self.next)
            .ok_or(InputSourceError::Missing { ordinal: self.next })?;
        self.next = next;
        Ok(bundle)
    }
}

impl ControllerInputSource for DeterministicInputBroker {
    fn take_for_poll(
        &mut self,
        request: InputPollRequest,
    ) -> Result<InputBundle, InputSourceError> {
        self.take(request)
    }
}

fn validate_request(
    session: NetplaySessionId,
    ports: ControllerPortSet,
    next: ControllerPollOrdinal,
    request: InputPollRequest,
) -> Result<(), InputSourceError> {
    if request.session != session {
        return Err(InputSourceError::WrongSession {
            expected: session,
            found: request.session,
        });
    }
    if request.ports != ports {
        return Err(InputSourceError::WrongPorts {
            expected: ports,
            found: request.ports,
        });
    }
    if request.poll_ordinal != next {
        return Err(InputSourceError::UnexpectedOrdinal {
            expected: next,
            found: request.poll_ordinal,
        });
    }
    Ok(())
}

/// Common authoritative-SI input seam. Implementations return one exact
/// bundle or an explicit error; there is no default/prediction method.
pub trait ControllerInputSource {
    fn take_for_poll(&mut self, request: InputPollRequest)
        -> Result<InputBundle, InputSourceError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InputSourceError {
    #[error("controller poll belongs to another session")]
    WrongSession {
        expected: NetplaySessionId,
        found: NetplaySessionId,
    },
    #[error(
        "controller poll port set {:#06b} does not match source port set {:#06b}",
        found.bits(),
        expected.bits()
    )]
    WrongPorts {
        expected: ControllerPortSet,
        found: ControllerPortSet,
    },
    #[error(
        "controller poll requested ordinal {}; source requires {}",
        found.get(),
        expected.get()
    )]
    UnexpectedOrdinal {
        expected: ControllerPollOrdinal,
        found: ControllerPollOrdinal,
    },
    #[error("controller input for ordinal {} has not arrived", ordinal.get())]
    Missing {
        ordinal: ControllerPollOrdinal,
    },
    #[error("input ingress rejected: {0}")]
    IngressRejected(BrokerSubmitError),
    #[error(
        "input ingress disconnected before ordinal {} arrived",
        ordinal.get()
    )]
    Disconnected {
        ordinal: ControllerPollOrdinal,
    },
    #[error("input replay ended before ordinal {}", ordinal.get())]
    ReplayExhausted {
        ordinal: ControllerPollOrdinal,
    },
    #[error("controller-poll ordinal exhausted u64")]
    OrdinalExhausted,
    #[error("input recording invariant: {0}")]
    RecordingInvariant(InputRecordingError),
}

/// Producer half of a bounded SPSC mailbox. A network/input coordinator may
/// own this value; it can submit immutable bundles but has no executor access.
pub struct InputIngress {
    sender: SyncSender<InputBundle>,
    _single_producer: PhantomData<std::cell::Cell<()>>,
}

impl InputIngress {
    pub fn try_submit(&self, bundle: InputBundle) -> Result<(), InputMailboxError> {
        self.sender.try_send(bundle).map_err(|error| match error {
            TrySendError::Full(bundle) => InputMailboxError::Full(bundle),
            TrySendError::Disconnected(bundle) => InputMailboxError::Disconnected(bundle),
        })
    }
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum InputMailboxError {
    #[error(
        "input mailbox is full while submitting ordinal {}",
        .0.poll_ordinal.get()
    )]
    Full(InputBundle),
    #[error(
        "input mailbox disconnected while submitting ordinal {}",
        .0.poll_ordinal.get()
    )]
    Disconnected(InputBundle),
}

/// Consumer half of the bounded mailbox plus its deterministic reorder buffer.
/// This value is intended to remain exclusively simulation-thread owned.
pub struct BrokeredInputSource {
    receiver: Receiver<InputBundle>,
    broker: DeterministicInputBroker,
    ingress_disconnected: bool,
    protocol_failure: Option<BrokerSubmitError>,
}

impl BrokeredInputSource {
    fn drain_ingress(&mut self) -> Result<(), InputSourceError> {
        if let Some(error) = self.protocol_failure {
            return Err(InputSourceError::IngressRejected(error));
        }
        loop {
            match self.receiver.try_recv() {
                Ok(bundle) => {
                    if let Err(error) = self.broker.submit(bundle) {
                        self.protocol_failure = Some(error);
                        return Err(InputSourceError::IngressRejected(error));
                    }
                }
                Err(TryRecvError::Empty) => return Ok(()),
                Err(TryRecvError::Disconnected) => {
                    self.ingress_disconnected = true;
                    return Ok(());
                }
            }
        }
    }
}

impl ControllerInputSource for BrokeredInputSource {
    fn take_for_poll(
        &mut self,
        request: InputPollRequest,
    ) -> Result<InputBundle, InputSourceError> {
        self.drain_ingress()?;
        match self.broker.take(request) {
            Err(InputSourceError::Missing { ordinal }) if self.ingress_disconnected => {
                Err(InputSourceError::Disconnected { ordinal })
            }
            result => result,
        }
    }
}

/// Construct the in-memory loopback used by tests and future transport
/// adapters. Both the mailbox and simulation reorder window are bounded.
pub fn bounded_input_loopback(
    session: NetplaySessionId,
    ports: ControllerPortSet,
    capacity: NonZeroUsize,
    first: ControllerPollOrdinal,
) -> Result<(InputIngress, BrokeredInputSource), BrokerConfigError> {
    let broker = DeterministicInputBroker::new(session, ports, capacity, first)?;
    let (sender, receiver) = mpsc::sync_channel(capacity.get());
    Ok((
        InputIngress {
            sender,
            _single_producer: PhantomData,
        },
        BrokeredInputSource {
            receiver,
            broker,
            ingress_disconnected: false,
            protocol_failure: None,
        },
    ))
}

/// Contiguous authoritative input history suitable for deterministic replay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputRecording {
    session: NetplaySessionId,
    ports: ControllerPortSet,
    first: ControllerPollOrdinal,
    next: ControllerPollOrdinal,
    bundles: Vec<InputBundle>,
}

impl InputRecording {
    pub fn new(
        session: NetplaySessionId,
        ports: ControllerPortSet,
        first: ControllerPollOrdinal,
    ) -> Result<Self, BrokerConfigError> {
        if ports.is_empty() {
            return Err(BrokerConfigError::EmptyPortSet);
        }
        Ok(Self {
            session,
            ports,
            first,
            next: first,
            bundles: Vec::new(),
        })
    }

    pub const fn session(&self) -> NetplaySessionId {
        self.session
    }

    pub const fn ports(&self) -> ControllerPortSet {
        self.ports
    }

    pub const fn first_ordinal(&self) -> ControllerPollOrdinal {
        self.first
    }

    pub fn bundles(&self) -> &[InputBundle] {
        &self.bundles
    }

    pub fn append(&mut self, bundle: InputBundle) -> Result<(), InputRecordingError> {
        if bundle.session != self.session {
            return Err(InputRecordingError::WrongSession);
        }
        if bundle.ports != self.ports {
            return Err(InputRecordingError::WrongPorts);
        }
        if bundle.poll_ordinal != self.next {
            return Err(InputRecordingError::NonContiguous {
                expected: self.next,
                found: bundle.poll_ordinal,
            });
        }
        let next = self
            .next
            .checked_next()
            .ok_or(InputRecordingError::OrdinalExhausted)?;
        self.bundles.push(bundle);
        self.next = next;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InputRecordingError {
    #[error("recorded bundle belongs to another session")]
    WrongSession,
    #[error("recorded bundle has a different port set")]
    WrongPorts,
    #[error(
        "recorded input ordinal {} is not next ordinal {}",
        found.get(),
        expected.get()
    )]
    NonContiguous {
        expected: ControllerPollOrdinal,
        found: ControllerPollOrdinal,
    },
    #[error("controller-poll ordinal exhausted u64")]
    OrdinalExhausted,
}

/// Decorator that records only bundles actually committed by an input source.
pub struct RecordingInputSource<S> {
    source: S,
    recording: InputRecording,
}

impl<S> RecordingInputSource<S> {
    pub fn new(
        source: S,
        session: NetplaySessionId,
        ports: ControllerPortSet,
        first: ControllerPollOrdinal,
    ) -> Result<Self, BrokerConfigError> {
        Ok(Self {
            source,
            recording: InputRecording::new(session, ports, first)?,
        })
    }

    pub fn recording(&self) -> &InputRecording {
        &self.recording
    }

    pub fn into_parts(self) -> (S, InputRecording) {
        (self.source, self.recording)
    }
}

impl<S: ControllerInputSource> ControllerInputSource for RecordingInputSource<S> {
    fn take_for_poll(
        &mut self,
        request: InputPollRequest,
    ) -> Result<InputBundle, InputSourceError> {
        let bundle = self.source.take_for_poll(request)?;
        self.recording
            .append(bundle)
            .map_err(InputSourceError::RecordingInvariant)?;
        Ok(bundle)
    }
}

/// Deterministic source backed by a completed contiguous recording.
pub struct ReplayInputSource {
    recording: InputRecording,
    cursor: usize,
}

impl ReplayInputSource {
    pub fn new(recording: InputRecording) -> Self {
        Self {
            recording,
            cursor: 0,
        }
    }
}

impl ControllerInputSource for ReplayInputSource {
    fn take_for_poll(
        &mut self,
        request: InputPollRequest,
    ) -> Result<InputBundle, InputSourceError> {
        let next_cursor = self
            .cursor
            .checked_add(1)
            .ok_or(InputSourceError::OrdinalExhausted)?;
        let offset = u64::try_from(self.cursor).map_err(|_| InputSourceError::OrdinalExhausted)?;
        let next = self
            .recording
            .first
            .checked_after(InputDelay::new(offset))
            .ok_or(InputSourceError::OrdinalExhausted)?;
        validate_request(self.recording.session, self.recording.ports, next, request)?;
        let bundle = self
            .recording
            .bundles
            .get(self.cursor)
            .copied()
            .ok_or(InputSourceError::ReplayExhausted { ordinal: next })?;
        self.cursor = next_cursor;
        Ok(bundle)
    }
}

/// Host wait reason: the next authoritative SI/PIF controller-read poll has
/// no input yet. Nothing was committed, no ordinal advanced, and no previous
/// or neutral input was substituted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "simulation is waiting for controller input for poll ordinal {}",
    ordinal.get()
)]
pub struct ControllerInputWait {
    pub ordinal: ControllerPollOrdinal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PollAdmission {
    /// The bundle for this ordinal is latched; every port read of the poll
    /// samples it until [`AuthoritativeControllerPolls::commit`].
    Latched(ControllerPollOrdinal),
    Waiting(ControllerInputWait),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ControllerPollError {
    #[error("authoritative controller input failed: {0}")]
    Source(InputSourceError),
    #[error("authoritative controller input delivered a bundle that does not match poll request {request:?}: {bundle:?}")]
    BundleMismatch {
        request: InputPollRequest,
        bundle: InputBundle,
    },
    #[error(
        "controller read ports {:#06b} are outside session port set {:#06b}",
        reads.bits(),
        session.bits()
    )]
    PortsOutsideSession {
        session: ControllerPortSet,
        reads: ControllerPortSet,
    },
    #[error("controller poll admission requires at least one read port")]
    NoReadPorts,
    #[error("controller poll ordinal {} is still latched", ordinal.get())]
    AlreadyLatched { ordinal: ControllerPollOrdinal },
    #[error("controller read on port {} executed without an admitted poll", port.wire_index())]
    NoAdmittedPoll { port: ControllerPort },
    #[error(
        "controller poll executed read ports {:#06b}; admission latched {:#06b}",
        executed.bits(),
        admitted.bits()
    )]
    ReadSetMismatch {
        admitted: ControllerPortSet,
        executed: ControllerPortSet,
    },
    #[error("controller poll commit has no admitted poll")]
    NothingToCommit,
}

/// Evidence for the single most recently committed authoritative poll.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommittedControllerPoll {
    pub ordinal: ControllerPollOrdinal,
    pub at: crate::Cycles,
    pub bundle: InputBundle,
    pub ports_read: ControllerPortSet,
    /// Zero-based per-port read ordinal each read port took at this poll;
    /// ports not in `ports_read` hold the ordinal they will take next.
    pub port_read_ordinals: [ControllerReadOrdinal; CONTROLLER_PORT_COUNT],
}

#[derive(Clone, Copy, Debug)]
struct LatchedPoll {
    bundle: InputBundle,
    reads: ControllerPortSet,
}

/// Executor/ABI-owned authoritative controller-poll clock.
///
/// One committed SI/PIF controller-read transaction consumes exactly one
/// [`InputBundle`] and advances [`ControllerPollOrdinal`] exactly once,
/// independent of the per-port [`ControllerReadOrdinal`] counters. Admission
/// is two-phase so a wait leaves no trace: `admit` may take the bundle only
/// when the transaction is about to commit, `commit` advances the ordinal
/// after every port read sampled that one bundle.
///
/// A protocol error from the source is terminal: the gate refuses all later
/// admissions with the same error rather than continuing from an ambiguous
/// stream.
pub struct AuthoritativeControllerPolls {
    source: Box<dyn ControllerInputSource>,
    session: NetplaySessionId,
    ports: ControllerPortSet,
    next: ControllerPollOrdinal,
    latched: Option<LatchedPoll>,
    port_reads: [ControllerReadOrdinal; CONTROLLER_PORT_COUNT],
    last_committed: Option<CommittedControllerPoll>,
    committed: u64,
    failure: Option<InputSourceError>,
}

impl AuthoritativeControllerPolls {
    pub fn new(
        source: Box<dyn ControllerInputSource>,
        session: NetplaySessionId,
        ports: ControllerPortSet,
        first: ControllerPollOrdinal,
    ) -> Result<Self, BrokerConfigError> {
        if ports.is_empty() {
            return Err(BrokerConfigError::EmptyPortSet);
        }
        Ok(Self {
            source,
            session,
            ports,
            next: first,
            latched: None,
            port_reads: [ControllerReadOrdinal::ZERO; CONTROLLER_PORT_COUNT],
            last_committed: None,
            committed: 0,
            failure: None,
        })
    }

    pub const fn ports(&self) -> ControllerPortSet {
        self.ports
    }

    pub const fn session(&self) -> NetplaySessionId {
        self.session
    }

    /// The ordinal the next committed poll will consume.
    pub const fn next_ordinal(&self) -> ControllerPollOrdinal {
        self.next
    }

    pub const fn committed_polls(&self) -> u64 {
        self.committed
    }

    pub const fn last_committed(&self) -> Option<CommittedControllerPoll> {
        self.last_committed
    }

    pub const fn failure(&self) -> Option<InputSourceError> {
        self.failure
    }

    pub const fn port_read_ordinal(&self, port: ControllerPort) -> ControllerReadOrdinal {
        self.port_reads[port.index()]
    }

    pub const fn is_latched(&self) -> bool {
        self.latched.is_some()
    }

    /// Latch the bundle for the next poll, or report a typed wait. Idempotent
    /// while latched, so a retried boundary cannot consume a second bundle.
    pub fn admit(
        &mut self,
        reads: ControllerPortSet,
    ) -> Result<PollAdmission, ControllerPollError> {
        if let Some(error) = self.failure {
            return Err(ControllerPollError::Source(error));
        }
        if reads.is_empty() {
            self.latched = None;
            return Err(ControllerPollError::NoReadPorts);
        }
        let outside = ControllerPortSet::from_bits(reads.bits() & !self.ports.bits())
            .expect("subset of valid port bits is valid");
        if !outside.is_empty() {
            self.latched = None;
            return Err(ControllerPollError::PortsOutsideSession {
                session: self.ports,
                reads: outside,
            });
        }
        if let Some(latched) = self.latched {
            if latched.reads != reads {
                // The read set the preflight admitted no longer matches what
                // the transaction will read (the PIF image changed between
                // admission and execution). The latched bundle was taken for
                // a different transaction shape, so it must not survive to
                // answer this one.
                self.latched = None;
                return Err(ControllerPollError::ReadSetMismatch {
                    admitted: latched.reads,
                    executed: reads,
                });
            }
            return Ok(PollAdmission::Latched(self.next));
        }
        self.next.checked_next().ok_or(ControllerPollError::Source(
            InputSourceError::OrdinalExhausted,
        ))?;
        let request = InputPollRequest::new(self.session, self.next, self.ports);
        match self.source.take_for_poll(request) {
            Ok(bundle) => {
                let mismatch = if bundle.session != self.session {
                    Some(InputSourceError::WrongSession {
                        expected: self.session,
                        found: bundle.session,
                    })
                } else if bundle.ports != self.ports {
                    Some(InputSourceError::WrongPorts {
                        expected: self.ports,
                        found: bundle.ports,
                    })
                } else if bundle.poll_ordinal != self.next {
                    Some(InputSourceError::UnexpectedOrdinal {
                        expected: self.next,
                        found: bundle.poll_ordinal,
                    })
                } else {
                    None
                };
                if let Some(error) = mismatch {
                    self.failure = Some(error);
                    self.latched = None;
                    return Err(ControllerPollError::Source(error));
                }
                self.latched = Some(LatchedPoll { bundle, reads });
                Ok(PollAdmission::Latched(self.next))
            }
            Err(InputSourceError::Missing { ordinal }) => {
                Ok(PollAdmission::Waiting(ControllerInputWait { ordinal }))
            }
            Err(error) => {
                self.failure = Some(error);
                Err(ControllerPollError::Source(error))
            }
        }
    }

    /// Input for one port read of the admitted poll. Every port of the poll
    /// reads the same latched bundle.
    pub fn latched_input(&self, port: ControllerPort) -> Result<ContInput, ControllerPollError> {
        if let Some(error) = self.failure {
            return Err(ControllerPollError::Source(error));
        }
        let latched = self
            .latched
            .ok_or(ControllerPollError::NoAdmittedPoll { port })?;
        latched
            .bundle
            .input(port)
            .filter(|_| latched.reads.contains(port))
            .ok_or(ControllerPollError::NoAdmittedPoll { port })
    }

    /// Commit the admitted poll after the transaction read exactly `executed`.
    pub fn commit(
        &mut self,
        executed: ControllerPortSet,
        at: crate::Cycles,
    ) -> Result<CommittedControllerPoll, ControllerPollError> {
        if let Some(error) = self.failure {
            self.latched = None;
            return Err(ControllerPollError::Source(error));
        }
        let latched = self.latched.ok_or(ControllerPollError::NothingToCommit)?;
        if latched.reads != executed {
            self.latched = None;
            return Err(ControllerPollError::ReadSetMismatch {
                admitted: latched.reads,
                executed,
            });
        }
        let next = self.next.checked_next().ok_or(ControllerPollError::Source(
            InputSourceError::OrdinalExhausted,
        ))?;
        let mut port_read_ordinals = self.port_reads;
        for port in executed.iter() {
            let slot = &mut self.port_reads[port.index()];
            port_read_ordinals[port.index()] = *slot;
            *slot = ControllerReadOrdinal::new(
                slot.get()
                    .checked_add(1)
                    .expect("per-port controller read ordinal exhausted u64"),
            );
        }
        let committed = CommittedControllerPoll {
            ordinal: self.next,
            at,
            bundle: latched.bundle,
            ports_read: executed,
            port_read_ordinals,
        };
        self.latched = None;
        self.next = next;
        self.committed += 1;
        self.last_committed = Some(committed);
        Ok(committed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use static_assertions::{assert_impl_all, assert_not_impl_any};
    use std::sync::{Arc, Barrier};
    use std::thread;

    const SESSION: NetplaySessionId = NetplaySessionId::from_bytes([0x5a; 16]);

    assert_impl_all!(InputIngress: Send);
    assert_not_impl_any!(InputIngress: Sync, Clone);

    fn ports() -> ControllerPortSet {
        ControllerPortSet::from_ports([ControllerPort::PORT_1, ControllerPort::PORT_2])
    }

    fn bundle(ordinal: u64, button: u16) -> InputBundle {
        InputBundle::try_new(
            SESSION,
            ControllerPollOrdinal::new(ordinal),
            [
                (
                    ControllerPort::PORT_1,
                    ContInput {
                        button,
                        stick_x: -7,
                        stick_y: 9,
                    },
                ),
                (ControllerPort::PORT_2, ContInput::default()),
            ],
        )
        .unwrap()
    }

    fn request(ordinal: u64) -> InputPollRequest {
        InputPollRequest::new(SESSION, ControllerPollOrdinal::new(ordinal), ports())
    }

    #[test]
    fn strong_port_and_bundle_types_reject_invalid_shapes() {
        assert!(ControllerPort::try_from(4usize).is_err());
        assert!(ControllerPortSet::from_bits(0x10).is_none());
        assert_eq!(
            InputBundle::try_new(SESSION, ControllerPollOrdinal::ZERO, []),
            Err(InputBundleError::Empty)
        );
        assert!(matches!(
            InputBundle::try_new(
                SESSION,
                ControllerPollOrdinal::ZERO,
                [
                    (ControllerPort::PORT_1, ContInput::default()),
                    (ControllerPort::PORT_1, ContInput::default())
                ]
            ),
            Err(InputBundleError::DuplicatePort {
                port: ControllerPort::PORT_1
            })
        ));
    }

    #[test]
    fn missing_input_never_predicts_or_advances() {
        let (_ingress, mut source) = bounded_input_loopback(
            SESSION,
            ports(),
            NonZeroUsize::new(4).unwrap(),
            ControllerPollOrdinal::ZERO,
        )
        .unwrap();
        assert_eq!(
            source.take_for_poll(request(0)),
            Err(InputSourceError::Missing {
                ordinal: ControllerPollOrdinal::ZERO
            })
        );
        assert_eq!(
            source.take_for_poll(request(1)),
            Err(InputSourceError::UnexpectedOrdinal {
                expected: ControllerPollOrdinal::ZERO,
                found: ControllerPollOrdinal::new(1)
            })
        );
    }

    #[test]
    fn reordered_future_bundles_commit_in_ordinal_order() {
        let (ingress, mut source) = bounded_input_loopback(
            SESSION,
            ports(),
            NonZeroUsize::new(4).unwrap(),
            ControllerPollOrdinal::ZERO,
        )
        .unwrap();
        ingress.try_submit(bundle(1, 0x4000)).unwrap();
        ingress.try_submit(bundle(0, 0x8000)).unwrap();
        assert_eq!(source.take_for_poll(request(0)).unwrap(), bundle(0, 0x8000));
        assert_eq!(source.take_for_poll(request(1)).unwrap(), bundle(1, 0x4000));
    }

    #[test]
    fn duplicate_conflict_stale_and_window_fail_loudly() {
        let mut broker = DeterministicInputBroker::new(
            SESSION,
            ports(),
            NonZeroUsize::new(2).unwrap(),
            ControllerPollOrdinal::ZERO,
        )
        .unwrap();
        assert_eq!(broker.submit(bundle(0, 1)), Ok(SubmitDisposition::Ready));
        assert_eq!(
            broker.submit(bundle(0, 1)),
            Err(BrokerSubmitError::Duplicate {
                ordinal: ControllerPollOrdinal::ZERO
            })
        );
        assert_eq!(
            broker.submit(bundle(0, 2)),
            Err(BrokerSubmitError::ConflictingDuplicate {
                ordinal: ControllerPollOrdinal::ZERO
            })
        );
        assert!(matches!(
            broker.submit(bundle(2, 2)),
            Err(BrokerSubmitError::OutsideWindow { .. })
        ));
        broker.take(request(0)).unwrap();
        assert!(matches!(
            broker.submit(bundle(0, 1)),
            Err(BrokerSubmitError::Stale { .. })
        ));
    }

    #[test]
    fn session_and_fixed_port_set_are_part_of_broker_identity() {
        let mut broker = DeterministicInputBroker::new(
            SESSION,
            ports(),
            NonZeroUsize::new(2).unwrap(),
            ControllerPollOrdinal::ZERO,
        )
        .unwrap();
        let other_session = InputBundle::try_new(
            NetplaySessionId::from_bytes([0x6b; 16]),
            ControllerPollOrdinal::ZERO,
            [
                (ControllerPort::PORT_1, ContInput::default()),
                (ControllerPort::PORT_2, ContInput::default()),
            ],
        )
        .unwrap();
        assert!(matches!(
            broker.submit(other_session),
            Err(BrokerSubmitError::WrongSession { .. })
        ));
        let one_port = InputBundle::try_new(
            SESSION,
            ControllerPollOrdinal::ZERO,
            [(ControllerPort::PORT_1, ContInput::default())],
        )
        .unwrap();
        assert!(matches!(
            broker.submit(one_port),
            Err(BrokerSubmitError::WrongPorts { .. })
        ));
    }

    #[test]
    fn ingress_protocol_failure_poison_is_terminal() {
        let (ingress, mut source) = bounded_input_loopback(
            SESSION,
            ports(),
            NonZeroUsize::new(2).unwrap(),
            ControllerPollOrdinal::ZERO,
        )
        .unwrap();
        ingress.try_submit(bundle(0, 1)).unwrap();
        ingress.try_submit(bundle(0, 1)).unwrap();
        let expected = Err(InputSourceError::IngressRejected(
            BrokerSubmitError::Duplicate {
                ordinal: ControllerPollOrdinal::ZERO,
            },
        ));
        assert_eq!(source.take_for_poll(request(0)), expected);
        assert_eq!(source.take_for_poll(request(0)), expected);
    }

    #[test]
    fn mailbox_capacity_is_a_hard_bound() {
        let (ingress, _source) = bounded_input_loopback(
            SESSION,
            ports(),
            NonZeroUsize::new(1).unwrap(),
            ControllerPollOrdinal::ZERO,
        )
        .unwrap();
        ingress.try_submit(bundle(0, 1)).unwrap();
        assert_eq!(
            ingress.try_submit(bundle(1, 2)),
            Err(InputMailboxError::Full(bundle(1, 2)))
        );
    }

    #[test]
    fn committed_input_records_and_replays_exactly() {
        let (ingress, source) = bounded_input_loopback(
            SESSION,
            ports(),
            NonZeroUsize::new(3).unwrap(),
            ControllerPollOrdinal::ZERO,
        )
        .unwrap();
        ingress.try_submit(bundle(0, 0x8000)).unwrap();
        ingress.try_submit(bundle(1, 0x4000)).unwrap();
        let mut recording_source =
            RecordingInputSource::new(source, SESSION, ports(), ControllerPollOrdinal::ZERO)
                .unwrap();
        recording_source.take_for_poll(request(0)).unwrap();
        recording_source.take_for_poll(request(1)).unwrap();
        let (_, recording) = recording_source.into_parts();
        assert_eq!(recording.bundles(), &[bundle(0, 0x8000), bundle(1, 0x4000)]);

        let mut replay = ReplayInputSource::new(recording);
        assert_eq!(replay.take_for_poll(request(0)).unwrap(), bundle(0, 0x8000));
        assert_eq!(replay.take_for_poll(request(1)).unwrap(), bundle(1, 0x4000));
        assert_eq!(
            replay.take_for_poll(request(2)),
            Err(InputSourceError::ReplayExhausted {
                ordinal: ControllerPollOrdinal::new(2)
            })
        );
    }

    #[test]
    fn ordinal_overflow_rejects_before_consuming_or_recording_input() {
        let maximum = ControllerPollOrdinal::new(u64::MAX);
        let maximum_bundle = InputBundle::try_new(
            SESSION,
            maximum,
            [
                (ControllerPort::PORT_1, ContInput::default()),
                (ControllerPort::PORT_2, ContInput::default()),
            ],
        )
        .unwrap();
        let maximum_request = InputPollRequest::new(SESSION, maximum, ports());

        let mut broker =
            DeterministicInputBroker::new(SESSION, ports(), NonZeroUsize::new(1).unwrap(), maximum)
                .unwrap();
        broker.submit(maximum_bundle).unwrap();
        assert_eq!(
            broker.take_for_poll(maximum_request),
            Err(InputSourceError::OrdinalExhausted)
        );
        assert_eq!(
            broker.submit(maximum_bundle),
            Err(BrokerSubmitError::Duplicate { ordinal: maximum })
        );

        let mut recording = InputRecording::new(SESSION, ports(), maximum).unwrap();
        assert_eq!(
            recording.append(maximum_bundle),
            Err(InputRecordingError::OrdinalExhausted)
        );
        assert!(recording.bundles().is_empty());

        let mut replay = ReplayInputSource::new(recording);
        replay.cursor = usize::MAX;
        assert_eq!(
            replay.take_for_poll(maximum_request),
            Err(InputSourceError::OrdinalExhausted)
        );
        assert_eq!(replay.cursor, usize::MAX);
    }

    #[test]
    fn producer_consumer_interleavings_preserve_bundle_identity() {
        for pass in 0..64u16 {
            let (ingress, mut source) = bounded_input_loopback(
                SESSION,
                ports(),
                NonZeroUsize::new(2).unwrap(),
                ControllerPollOrdinal::ZERO,
            )
            .unwrap();
            let barrier = Arc::new(Barrier::new(2));
            let producer_barrier = Arc::clone(&barrier);
            let producer = thread::spawn(move || {
                producer_barrier.wait();
                ingress.try_submit(bundle(0, pass)).unwrap();
            });
            barrier.wait();
            let observed = loop {
                match source.take_for_poll(request(0)) {
                    Ok(bundle) => break bundle,
                    Err(InputSourceError::Missing { .. }) => thread::yield_now(),
                    Err(error) => panic!("unexpected input source error: {error}"),
                }
            };
            producer.join().unwrap();
            assert_eq!(observed.input(ControllerPort::PORT_1).unwrap().button, pass);
        }
    }

    fn gate_over(source: impl ControllerInputSource + 'static) -> AuthoritativeControllerPolls {
        AuthoritativeControllerPolls::new(
            Box::new(source),
            SESSION,
            ports(),
            ControllerPollOrdinal::ZERO,
        )
        .unwrap()
    }

    fn both() -> ControllerPortSet {
        ports()
    }

    #[test]
    fn gate_wait_leaves_ordinal_latch_and_source_untouched() {
        let (ingress, source) = bounded_input_loopback(
            SESSION,
            ports(),
            NonZeroUsize::new(4).unwrap(),
            ControllerPollOrdinal::ZERO,
        )
        .unwrap();
        let mut gate = gate_over(source);
        for _ in 0..3 {
            assert_eq!(
                gate.admit(both()),
                Ok(PollAdmission::Waiting(ControllerInputWait {
                    ordinal: ControllerPollOrdinal::ZERO
                }))
            );
            assert_eq!(gate.next_ordinal(), ControllerPollOrdinal::ZERO);
            assert!(!gate.is_latched());
            assert_eq!(gate.committed_polls(), 0);
        }
        assert_eq!(
            gate.latched_input(ControllerPort::PORT_1),
            Err(ControllerPollError::NoAdmittedPoll {
                port: ControllerPort::PORT_1
            })
        );
        ingress.try_submit(bundle(0, 0x8000)).unwrap();
        assert_eq!(
            gate.admit(both()),
            Ok(PollAdmission::Latched(ControllerPollOrdinal::ZERO))
        );
    }

    #[test]
    fn gate_latches_all_ports_from_one_bundle_and_commits_once() {
        let (ingress, source) = bounded_input_loopback(
            SESSION,
            ports(),
            NonZeroUsize::new(4).unwrap(),
            ControllerPollOrdinal::ZERO,
        )
        .unwrap();
        ingress.try_submit(bundle(0, 0x8000)).unwrap();
        ingress.try_submit(bundle(1, 0x4000)).unwrap();
        let mut gate = gate_over(source);
        assert_eq!(
            gate.admit(both()),
            Ok(PollAdmission::Latched(ControllerPollOrdinal::ZERO))
        );
        // A retried boundary re-admits without consuming bundle 1.
        assert_eq!(
            gate.admit(both()),
            Ok(PollAdmission::Latched(ControllerPollOrdinal::ZERO))
        );
        assert_eq!(gate.next_ordinal(), ControllerPollOrdinal::ZERO);
        assert_eq!(
            gate.latched_input(ControllerPort::PORT_1).unwrap().button,
            0x8000
        );
        assert_eq!(
            gate.latched_input(ControllerPort::PORT_2).unwrap(),
            ContInput::default()
        );
        let committed = gate.commit(both(), crate::Cycles::new(7)).unwrap();
        assert_eq!(committed.bundle, bundle(0, 0x8000));
        assert_eq!(committed.ordinal, ControllerPollOrdinal::ZERO);
        assert_eq!(gate.next_ordinal(), ControllerPollOrdinal::new(1));
        assert_eq!(gate.committed_polls(), 1);
        assert_eq!(
            gate.commit(both(), crate::Cycles::new(8)),
            Err(ControllerPollError::NothingToCommit)
        );
        assert_eq!(
            gate.admit(both()),
            Ok(PollAdmission::Latched(ControllerPollOrdinal::new(1)))
        );
        assert_eq!(
            gate.latched_input(ControllerPort::PORT_1).unwrap().button,
            0x4000
        );
    }

    #[test]
    fn gate_separates_poll_ordinal_from_per_port_read_ordinals() {
        let (ingress, source) = bounded_input_loopback(
            SESSION,
            ports(),
            NonZeroUsize::new(4).unwrap(),
            ControllerPollOrdinal::ZERO,
        )
        .unwrap();
        for ordinal in 0..3 {
            ingress.try_submit(bundle(ordinal, 1)).unwrap();
        }
        let mut gate = gate_over(source);
        let only_port_two = ControllerPortSet::from_ports([ControllerPort::PORT_2]);
        // Poll 0 reads both ports, poll 1 only port 2 (a channel prefix would
        // not do this, but a raw packet can), poll 2 both again.
        for (reads, expect) in [(both(), [0, 0]), (only_port_two, [1, 1]), (both(), [1, 2])] {
            assert!(matches!(gate.admit(reads), Ok(PollAdmission::Latched(_))));
            let committed = gate.commit(reads, crate::Cycles::new(1)).unwrap();
            if reads == only_port_two {
                assert_eq!(committed.port_read_ordinals[1].get(), expect[1]);
            } else {
                assert_eq!(committed.port_read_ordinals[0].get(), expect[0]);
                assert_eq!(committed.port_read_ordinals[1].get(), expect[1]);
            }
        }
        assert_eq!(gate.next_ordinal(), ControllerPollOrdinal::new(3));
        assert_eq!(gate.port_read_ordinal(ControllerPort::PORT_1).get(), 2);
        assert_eq!(gate.port_read_ordinal(ControllerPort::PORT_2).get(), 3);
    }

    #[test]
    fn gate_rejects_reads_outside_session_ports_and_mismatched_commits() {
        let (ingress, source) = bounded_input_loopback(
            SESSION,
            ports(),
            NonZeroUsize::new(2).unwrap(),
            ControllerPollOrdinal::ZERO,
        )
        .unwrap();
        ingress.try_submit(bundle(0, 1)).unwrap();
        let mut gate = gate_over(source);
        let outside = ControllerPortSet::from_ports([ControllerPort::PORT_3]);
        assert_eq!(
            gate.admit(outside),
            Err(ControllerPollError::PortsOutsideSession {
                session: ports(),
                reads: outside
            })
        );
        assert_eq!(
            gate.admit(ControllerPortSet::empty()),
            Err(ControllerPollError::NoReadPorts)
        );
        let first_only = ControllerPortSet::from_ports([ControllerPort::PORT_1]);
        assert!(matches!(
            gate.admit(first_only),
            Ok(PollAdmission::Latched(_))
        ));
        assert_eq!(
            gate.admit(both()),
            Err(ControllerPollError::ReadSetMismatch {
                admitted: first_only,
                executed: both()
            })
        );
        assert_eq!(
            gate.latched_input(ControllerPort::PORT_2),
            Err(ControllerPollError::NoAdmittedPoll {
                port: ControllerPort::PORT_2
            })
        );
        assert!(
            !gate.is_latched(),
            "a read-set mismatch must invalidate the latched bundle"
        );
        assert_eq!(
            gate.commit(both(), crate::Cycles::new(1)),
            Err(ControllerPollError::NothingToCommit)
        );
        assert_eq!(gate.committed_polls(), 0);
    }

    #[test]
    fn commit_read_set_mismatch_invalidates_the_latch() {
        let (ingress, source) = bounded_input_loopback(
            SESSION,
            ports(),
            NonZeroUsize::new(2).unwrap(),
            ControllerPollOrdinal::ZERO,
        )
        .unwrap();
        ingress.try_submit(bundle(0, 1)).unwrap();
        let mut gate = gate_over(source);
        let first_only = ControllerPortSet::from_ports([ControllerPort::PORT_1]);
        assert!(matches!(
            gate.admit(first_only),
            Ok(PollAdmission::Latched(_))
        ));
        assert_eq!(
            gate.commit(both(), crate::Cycles::new(1)),
            Err(ControllerPollError::ReadSetMismatch {
                admitted: first_only,
                executed: both()
            })
        );
        assert!(!gate.is_latched());
        assert_eq!(
            gate.latched_input(ControllerPort::PORT_1),
            Err(ControllerPollError::NoAdmittedPoll {
                port: ControllerPort::PORT_1
            })
        );
        assert_eq!(gate.committed_polls(), 0);
    }

    #[test]
    fn gate_source_protocol_errors_are_terminal() {
        let (ingress, source) = bounded_input_loopback(
            SESSION,
            ports(),
            NonZeroUsize::new(2).unwrap(),
            ControllerPollOrdinal::ZERO,
        )
        .unwrap();
        ingress.try_submit(bundle(0, 1)).unwrap();
        ingress.try_submit(bundle(0, 2)).unwrap();
        let mut gate = gate_over(source);
        let expected = InputSourceError::IngressRejected(BrokerSubmitError::ConflictingDuplicate {
            ordinal: ControllerPollOrdinal::ZERO,
        });
        assert_eq!(
            gate.admit(both()),
            Err(ControllerPollError::Source(expected))
        );
        assert_eq!(gate.failure(), Some(expected));
        assert_eq!(
            gate.admit(both()),
            Err(ControllerPollError::Source(expected))
        );
        assert!(!gate.is_latched());
    }

    struct WrongOrdinalSource;

    impl ControllerInputSource for WrongOrdinalSource {
        fn take_for_poll(
            &mut self,
            _request: InputPollRequest,
        ) -> Result<InputBundle, InputSourceError> {
            Ok(bundle(9, 1))
        }
    }

    #[test]
    fn gate_rejects_a_source_bundle_for_the_wrong_ordinal() {
        let mut gate = gate_over(WrongOrdinalSource);
        let terminal = ControllerPollError::Source(InputSourceError::UnexpectedOrdinal {
            expected: ControllerPollOrdinal::ZERO,
            found: ControllerPollOrdinal::new(9),
        });
        assert_eq!(gate.admit(both()), Err(terminal));
        assert_eq!(
            gate.failure(),
            Some(InputSourceError::UnexpectedOrdinal {
                expected: ControllerPollOrdinal::ZERO,
                found: ControllerPollOrdinal::new(9)
            })
        );
        assert_eq!(gate.admit(both()), Err(terminal));
        assert_eq!(gate.latched_input(ControllerPort::PORT_1), Err(terminal));
        assert_eq!(gate.commit(both(), crate::Cycles::new(1)), Err(terminal));
        assert!(!gate.is_latched());
    }

    #[test]
    fn empty_or_out_of_session_readmit_invalidates_existing_latch() {
        let mut gate = gate_over(FixedBundleSource(bundle(0, 7)));
        assert_eq!(
            gate.admit(both()),
            Ok(PollAdmission::Latched(ControllerPollOrdinal::ZERO))
        );
        assert!(gate.is_latched());
        assert_eq!(
            gate.admit(ControllerPortSet::empty()),
            Err(ControllerPollError::NoReadPorts)
        );
        assert!(!gate.is_latched());
        assert_eq!(
            gate.latched_input(ControllerPort::PORT_1),
            Err(ControllerPollError::NoAdmittedPoll {
                port: ControllerPort::PORT_1,
            })
        );
        assert_eq!(
            gate.commit(both(), crate::Cycles::new(1)),
            Err(ControllerPollError::NothingToCommit)
        );

        let mut gate2 = gate_over(FixedBundleSource(bundle(0, 8)));
        assert_eq!(
            gate2.admit(both()),
            Ok(PollAdmission::Latched(ControllerPollOrdinal::ZERO))
        );
        let outside = ControllerPortSet::from_ports([ControllerPort::PORT_3]);
        assert_eq!(
            gate2.admit(outside),
            Err(ControllerPollError::PortsOutsideSession {
                session: ports(),
                reads: outside,
            })
        );
        assert!(!gate2.is_latched());
        assert_eq!(
            gate2.latched_input(ControllerPort::PORT_1),
            Err(ControllerPollError::NoAdmittedPoll {
                port: ControllerPort::PORT_1,
            })
        );
    }

    struct FixedBundleSource(InputBundle);

    impl ControllerInputSource for FixedBundleSource {
        fn take_for_poll(
            &mut self,
            _request: InputPollRequest,
        ) -> Result<InputBundle, InputSourceError> {
            Ok(self.0)
        }
    }

    #[test]
    fn gate_preserves_the_specific_wrong_session_and_wrong_ports_failure() {
        let other_session = NetplaySessionId::from_bytes([0x11; 16]);
        let wrong_session = InputBundle::try_new(
            other_session,
            ControllerPollOrdinal::ZERO,
            ports().iter().map(|port| (port, ContInput::default())),
        )
        .unwrap();
        let mut gate = gate_over(FixedBundleSource(wrong_session));
        let expected_session_err = InputSourceError::WrongSession {
            expected: SESSION,
            found: other_session,
        };
        assert_eq!(
            gate.admit(both()),
            Err(ControllerPollError::Source(expected_session_err))
        );
        assert_eq!(gate.failure(), Some(expected_session_err));
        assert_eq!(
            gate.admit(both()),
            Err(ControllerPollError::Source(expected_session_err))
        );

        let other_ports = ControllerPortSet::from_ports([ControllerPort::PORT_3]);
        let wrong_ports = InputBundle::try_new(
            SESSION,
            ControllerPollOrdinal::ZERO,
            other_ports.iter().map(|port| (port, ContInput::default())),
        )
        .unwrap();
        let mut gate = gate_over(FixedBundleSource(wrong_ports));
        let expected_ports_err = InputSourceError::WrongPorts {
            expected: ports(),
            found: other_ports,
        };
        assert_eq!(
            gate.admit(both()),
            Err(ControllerPollError::Source(expected_ports_err))
        );
        assert_eq!(gate.failure(), Some(expected_ports_err));
        assert_eq!(
            gate.admit(both()),
            Err(ControllerPollError::Source(expected_ports_err))
        );
    }
}

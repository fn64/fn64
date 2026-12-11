//! The emulation thread owns the UDP session and its authoritative SI gate.

use std::net::{SocketAddr, UdpSocket};
use std::num::NonZeroU16;
use std::time::{Duration, Instant};

use fn64_abi::{
    AuthoritativeControllerInput, AuthoritativeInputInstallError, SimulationStateDigestError,
};
use fn64_boot_harness::CartridgeSaveChip;
use fn64_runtime::multiplayer::transport::{
    LoopbackUdpTransport, UdpRetryPolicy, UdpTransportError, UdpTransportEvent, UdpTransportStats,
};
use fn64_runtime::multiplayer::wire::{
    DisconnectReason, HandshakeConfig, HandshakeMismatch, NetplayPeer, PortOwnership,
    SimulationPolicyDigest, NETPLAY_PROTOCOL_VERSION,
};
use fn64_runtime::multiplayer::{
    LockstepDesyncError, LockstepDigestTracker, LockstepPollDigest, LockstepSessionError,
    SimulationStateDigest,
};
use fn64_runtime::{
    ContInput, ControllerPollOrdinal, ControllerPort, ControllerPortSet, InputBundle,
    InputBundleError, InputDelay, InputSourceError, NetplaySessionId, PortState, TvType,
};
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, Default, PartialEq, Eq, clap::Args, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct NetplayCliRaw {
    /// Role in a two-peer loopback netplay session.
    #[arg(long = "netplay-role", value_name = "host|guest", value_parser = ["host", "guest"])]
    role: Option<String>,
    /// Local loopback UDP address.
    #[arg(long = "netplay-bind", value_name = "SOCKET_ADDR")]
    bind: Option<SocketAddr>,
    /// Remote loopback UDP address.
    #[arg(long = "netplay-peer", value_name = "SOCKET_ADDR")]
    peer: Option<SocketAddr>,
    /// Shared session identity, exactly 32 hexadecimal digits.
    #[arg(long = "netplay-session", value_name = "HEX32")]
    session: Option<String>,
    /// Input delay in controller polls (default 2).
    #[arg(long = "netplay-delay", value_name = "POLLS")]
    delay: Option<u64>,
    /// Lockstep window size (minimum twice the input delay plus two).
    #[arg(long = "netplay-capacity", value_name = "SLOTS")]
    capacity: Option<u16>,
    /// Host-owned physical ports, comma-separated or "none" (default 1).
    #[arg(long = "netplay-host-ports", value_name = "PORT_LIST")]
    host_ports: Option<String>,
    /// Guest-owned physical ports, comma-separated or "none" (default 2).
    #[arg(long = "netplay-guest-ports", value_name = "PORT_LIST")]
    guest_ports: Option<String>,
    /// UDP retry interval in milliseconds (default 25).
    #[arg(long = "netplay-retry-ms", value_name = "MS")]
    retry_ms: Option<u32>,
    /// Wall-clock handshake timeout in milliseconds (default 10000).
    #[arg(long = "netplay-handshake-timeout-ms", value_name = "MS")]
    handshake_timeout_ms: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetplayConfig {
    role: NetplayPeer,
    bind: SocketAddr,
    peer: SocketAddr,
    session: NetplaySessionId,
    input_delay: InputDelay,
    capacity: NonZeroU16,
    ownership: PortOwnership,
    retry_interval: Duration,
    handshake_timeout: Duration,
}

#[derive(Debug, thiserror::Error)]
pub enum NetplayConfigError {
    #[error("--netplay-{0} is required for netplay")]
    Missing(&'static str),
    #[error("--netplay-role must be host or guest")]
    Role,
    #[error("--netplay-{0} must be a loopback socket address")]
    Loopback(&'static str),
    #[error("--netplay-bind and --netplay-peer must be different")]
    SameAddress,
    #[error("--netplay-peer must have a nonzero port")]
    PeerPort,
    #[error("--netplay-session must be exactly 32 hexadecimal digits")]
    Session,
    #[error("--netplay-{0}-ports must list unique ports in 1..=4 or be 'none'")]
    Ports(&'static str),
    #[error("--netplay-capacity must be at least twice --netplay-delay plus two and fit in u16")]
    Capacity,
    #[error("--netplay-{0} must be nonzero")]
    ZeroInterval(&'static str),
    #[error("invalid netplay handshake configuration: {0}")]
    Handshake(#[from] HandshakeMismatch),
}

impl NetplayCliRaw {
    pub fn resolve(self, file: Option<Self>) -> Result<Option<NetplayConfig>, NetplayConfigError> {
        use NetplayConfigError::*;
        let file_present = file.is_some();
        let file = file.unwrap_or_default();
        let role = self.role.or(file.role);
        let bind = self.bind.or(file.bind);
        let peer = self.peer.or(file.peer);
        let session = self.session.or(file.session);
        let delay = self.delay.or(file.delay);
        let capacity = self.capacity.or(file.capacity);
        let host_ports = self.host_ports.or(file.host_ports);
        let guest_ports = self.guest_ports.or(file.guest_ports);
        let retry_ms = self.retry_ms.or(file.retry_ms);
        let handshake_timeout_ms = self.handshake_timeout_ms.or(file.handshake_timeout_ms);

        if !file_present
            && ![
                role.is_some(),
                bind.is_some(),
                peer.is_some(),
                session.is_some(),
                delay.is_some(),
                capacity.is_some(),
                host_ports.is_some(),
                guest_ports.is_some(),
                retry_ms.is_some(),
                handshake_timeout_ms.is_some(),
            ]
            .into_iter()
            .any(|specified| specified)
        {
            return Ok(None);
        }

        let role = match role.as_deref().ok_or(Missing("role"))? {
            "host" => NetplayPeer::Host,
            "guest" => NetplayPeer::Guest,
            _ => return Err(Role),
        };
        let bind = bind.ok_or(Missing("bind"))?;
        let peer = peer.ok_or(Missing("peer"))?;
        validate_addresses(bind, peer)?;
        let session = session.ok_or(Missing("session"))?;
        let session = NetplaySessionId::from_bytes(parse_hex(&session).ok_or(Session)?);
        let input_delay = InputDelay::new(delay.unwrap_or(2));
        let minimum = input_delay
            .polls()
            .checked_mul(2)
            .and_then(|n| n.checked_add(2))
            .and_then(|n| u16::try_from(n).ok())
            .ok_or(Capacity)?;
        let capacity = capacity.unwrap_or(minimum.max(8));
        if capacity < minimum {
            return Err(Capacity);
        }
        let ownership = PortOwnership {
            host: parse_ports(host_ports.as_deref().unwrap_or("1")).ok_or(Ports("host"))?,
            guest: parse_ports(guest_ports.as_deref().unwrap_or("2")).ok_or(Ports("guest"))?,
        };
        let retry_ms = retry_ms.unwrap_or(25);
        let handshake_timeout_ms = handshake_timeout_ms.unwrap_or(10_000);
        if retry_ms == 0 {
            return Err(ZeroInterval("retry-ms"));
        }
        if handshake_timeout_ms == 0 {
            return Err(ZeroInterval("handshake-timeout-ms"));
        }
        let config = NetplayConfig {
            role,
            bind,
            peer,
            session,
            input_delay,
            capacity: NonZeroU16::new(capacity).expect("minimum capacity is at least two"),
            ownership,
            retry_interval: Duration::from_millis(u64::from(retry_ms)),
            handshake_timeout: Duration::from_millis(u64::from(handshake_timeout_ms)),
        };
        // The public compatibility check includes the runtime's shape checks.
        let shape = config.handshake(
            [0; 32],
            [0; 32],
            SimulationPolicyDigest::from_bytes([0; 32]),
            TvType::Ntsc,
        );
        shape.validate_compatibility(&shape)?;
        Ok(Some(config))
    }
}

fn validate_addresses(bind: SocketAddr, peer: SocketAddr) -> Result<(), NetplayConfigError> {
    use NetplayConfigError::*;
    if !bind.ip().is_loopback() {
        return Err(Loopback("bind"));
    }
    if !peer.ip().is_loopback() {
        return Err(Loopback("peer"));
    }
    if peer.port() == 0 {
        return Err(PeerPort);
    }
    if bind == peer && bind.port() != 0 {
        return Err(SameAddress);
    }
    Ok(())
}

fn parse_ports(value: &str) -> Option<ControllerPortSet> {
    let mut ports = ControllerPortSet::empty();
    if value == "none" {
        return Some(ports);
    }
    for entry in value.split(',') {
        let port = match entry.trim() {
            "1" => ControllerPort::PORT_1,
            "2" => ControllerPort::PORT_2,
            "3" => ControllerPort::PORT_3,
            "4" => ControllerPort::PORT_4,
            _ => return None,
        };
        if ports.contains(port) {
            return None;
        }
        ports.insert(port);
    }
    Some(ports)
}

pub fn parse_hex<const N: usize>(value: &str) -> Option<[u8; N]> {
    if value.len() != 2 * N || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut bytes = [0; N];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(bytes)
}

pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(output, "{byte:02x}").expect("writing to String cannot fail");
    }
    output
}

impl NetplayConfig {
    pub fn role(self) -> NetplayPeer {
        self.role
    }

    pub fn local_ports(self) -> ControllerPortSet {
        self.ownership.ports(self.role)
    }

    /// Map an owned physical N64 port to the local host pad slot (0 = primary
    /// keyboard + first gamepad, 1 = second gamepad, ...) in ascending port
    /// order. A guest that owns only P2 therefore drives P2 from its primary
    /// keyboard/gamepad slot rather than requiring a second local controller.
    pub fn local_pad_slot(self, port: ControllerPort) -> Option<usize> {
        self.local_ports().iter().position(|owned| owned == port)
    }

    /// Bounded retransmission policy sized from `--netplay-handshake-timeout-ms`
    /// and `--netplay-retry-ms` so the transport does not close before the
    /// configured handshake window or a brief post-handshake shader/prewarm stall.
    pub fn retry_policy(self) -> UdpRetryPolicy {
        const DATA_STALL_BUDGET_MS: u128 = 5_000;
        const MIN_TRANSMISSIONS: u128 = 12;
        let retry_ms = self.retry_interval.as_millis().max(1);
        let handshake_ms = self.handshake_timeout.as_millis();
        let ceil_div = |num: u128, den: u128| num.div_ceil(den);
        let handshake = ceil_div(handshake_ms, retry_ms)
            .clamp(MIN_TRANSMISSIONS, u128::from(u16::MAX)) as u16;
        let data = ceil_div(DATA_STALL_BUDGET_MS, retry_ms)
            .clamp(MIN_TRANSMISSIONS, u128::from(u16::MAX)) as u16;
        UdpRetryPolicy::new(
            NonZeroU16::new(handshake).expect("clamped >= 12"),
            NonZeroU16::new(data).expect("clamped >= 12"),
        )
    }

    pub fn ports(self) -> ControllerPortSet {
        ControllerPortSet::from_ports(
            self.ownership
                .host
                .iter()
                .chain(self.ownership.guest.iter()),
        )
    }

    pub fn handshake(
        self,
        rom_sha256: [u8; 32],
        runtime_build: [u8; 32],
        simulation_policy: SimulationPolicyDigest,
        tv_type: TvType,
    ) -> HandshakeConfig {
        HandshakeConfig {
            session: self.session,
            protocol_version: NETPLAY_PROTOCOL_VERSION,
            rom_sha256,
            runtime_build,
            tv_type,
            ports: self.ports(),
            ownership: self.ownership,
            input_delay: self.input_delay,
            capacity: self.capacity,
            simulation_policy,
        }
    }

    pub fn to_toml(self) -> String {
        let port_list = |ports: ControllerPortSet| {
            if ports.is_empty() {
                return "none".to_owned();
            }
            ports
                .iter()
                .map(|port| (port.index() + 1).to_string())
                .collect::<Vec<_>>()
                .join(",")
        };
        let raw = NetplayCliRaw {
            role: Some(
                match self.role {
                    NetplayPeer::Host => "host",
                    NetplayPeer::Guest => "guest",
                }
                .into(),
            ),
            bind: Some(self.bind),
            peer: Some(self.peer),
            session: Some(hex(self.session.as_bytes())),
            delay: Some(self.input_delay.polls()),
            capacity: Some(self.capacity.get()),
            host_ports: Some(port_list(self.ownership.host)),
            guest_ports: Some(port_list(self.ownership.guest)),
            retry_ms: Some(
                self.retry_interval
                    .as_millis()
                    .try_into()
                    .expect("validated retry interval"),
            ),
            handshake_timeout_ms: Some(
                self.handshake_timeout
                    .as_millis()
                    .try_into()
                    .expect("validated handshake timeout"),
            ),
        };
        toml::to_string(&raw).expect("serialize validated netplay config")
    }
}

fn hash_fields(domain: &[u8], fields: &[&[u8]]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(domain);
    for field in fields {
        hash.update((field.len() as u64).to_le_bytes());
        hash.update(field);
    }
    hash.finalize().into()
}

pub fn runtime_fingerprint(lane: &str, program_identity: &[u8], renderer: &str) -> [u8; 32] {
    hash_fields(
        b"fn64-shell-netplay-build-v1",
        &[
            env!("CARGO_PKG_VERSION").as_bytes(),
            lane.as_bytes(),
            program_identity,
            renderer.as_bytes(),
        ],
    )
}

pub fn simulation_policy(
    title_digest: Option<[u8; 32]>,
    ports: ControllerPortSet,
    controller_pak: bool,
    save_chip: CartridgeSaveChip,
    tv_type: TvType,
    boot_policy: &[u8],
) -> SimulationPolicyDigest {
    let save_tag = match save_chip {
        CartridgeSaveChip::None => 0,
        CartridgeSaveChip::Eeprom4k => 1,
        CartridgeSaveChip::Eeprom16k => 2,
        CartridgeSaveChip::SramBanked => 3,
        CartridgeSaveChip::FlashRam => 4,
    };
    SimulationPolicyDigest::from_bytes(hash_fields(
        b"fn64-shell-netplay-policy-v1",
        &[
            title_digest.as_ref().map_or(&[][..], |digest| &digest[..]),
            &[
                ports.bits(),
                u8::from(controller_pak),
                save_tag,
                tv_type as u8,
            ],
            boot_policy,
        ],
    ))
}

#[derive(Debug, thiserror::Error)]
pub enum NetplayError {
    #[error(transparent)]
    Config(#[from] NetplayConfigError),
    #[error("netplay socket setup failed: {0}")]
    Socket(#[from] std::io::Error),
    #[error("netplay handshake does not describe the session config")]
    HandshakeConfig,
    #[error(transparent)]
    Transport(#[from] UdpTransportError),
    #[error(transparent)]
    Install(#[from] AuthoritativeInputInstallError),
    #[error("netplay handshake timed out after {0:?}")]
    HandshakeTimeout(Duration),
    #[error("authoritative controller source failed: {0}")]
    InputSource(InputSourceError),
    #[error(transparent)]
    InputBundle(#[from] InputBundleError),
    #[error(transparent)]
    Lockstep(LockstepSessionError),
    #[error("LockstepDesyncError poll={} local={} remote={}", .0.0.ordinal.get(), hex(.0.0.local.as_bytes()), hex(.0.0.remote.as_bytes()))]
    Desync(LockstepDesyncError),
    #[error("expected committed controller poll {}, found {}", expected.get(), found.get())]
    PollOrdinal {
        expected: ControllerPollOrdinal,
        found: ControllerPollOrdinal,
    },
    #[error("poll {} advanced while the previous poll's network output was stalled", .0.get())]
    AdvanceWhileStalled(ControllerPollOrdinal),
    #[error("simulation digest capture for poll {} failed: {source:?}", ordinal.get())]
    DigestCapture {
        ordinal: ControllerPollOrdinal,
        source: SimulationStateDigestError,
    },
    #[error("netplay poll ordinal exhausted")]
    OrdinalExhausted,
    #[error("netplay session has already stopped")]
    Stopped,
}

impl NetplayError {
    pub fn disconnect_reason(&self) -> DisconnectReason {
        match self {
            Self::Desync(_) => DisconnectReason::Desync,
            Self::HandshakeTimeout(_) => DisconnectReason::RetryLimit,
            _ => DisconnectReason::ProtocolError,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetplayStatus {
    Handshaking,
    Stalled,
    /// Normal advancement, or permission to retry the ABI's held time target
    /// after driving the transport. The ABI alone can resolve an SI wait.
    Ready,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdvanceDisposition {
    Stalled,
    Ready,
}

#[derive(Clone, Copy)]
enum PendingDigest {
    Record(LockstepPollDigest),
    Send(LockstepPollDigest),
}

pub struct NetplaySession {
    config: NetplayConfig,
    transport: LoopbackUdpTransport,
    tracker: LockstepDigestTracker,
    _input: AuthoritativeControllerInput,
    pending_digest: Option<PendingDigest>,
    pending_input: Option<InputBundle>,
    prefix_queued: bool,
    first_poll_at: Option<Instant>,
    next_tick_at: Option<Instant>,
    next_commit: ControllerPollOrdinal,
    last_local_digest: Option<SimulationStateDigest>,
    stopped: bool,
}

impl NetplaySession {
    pub fn install(
        config: NetplayConfig,
        handshake: HandshakeConfig,
    ) -> Result<Self, NetplayError> {
        Self::install_with_socket(UdpSocket::bind(config.bind)?, config, handshake)
    }

    pub fn install_with_socket(
        socket: UdpSocket,
        config: NetplayConfig,
        handshake: HandshakeConfig,
    ) -> Result<Self, NetplayError> {
        validate_addresses(socket.local_addr()?, config.peer)?;
        if handshake
            != config.handshake(
                handshake.rom_sha256,
                handshake.runtime_build,
                handshake.simulation_policy,
                handshake.tv_type,
            )
        {
            return Err(NetplayError::HandshakeConfig);
        }
        let (transport, source) = LoopbackUdpTransport::connect_with_retry_policy(
            socket,
            config.peer,
            config.role,
            handshake,
            config.retry_policy(),
        )?;
        let input = AuthoritativeControllerInput::install(
            Box::new(source),
            handshake.session,
            handshake.ports,
            ControllerPollOrdinal::ZERO,
        )?;
        for port in ControllerPort::ALL {
            let state = if handshake.ports.contains(port) {
                PortState::StandardControllerNoPak
            } else {
                PortState::Absent
            };
            fn64_abi::set_controller_port_state(port.index(), state);
        }
        Ok(Self {
            config,
            transport,
            tracker: LockstepDigestTracker::new(handshake.lockstep_config()),
            _input: input,
            pending_digest: None,
            pending_input: None,
            prefix_queued: false,
            first_poll_at: None,
            next_tick_at: None,
            next_commit: ControllerPollOrdinal::ZERO,
            last_local_digest: None,
            stopped: false,
        })
    }

    pub fn poll_network(
        &mut self,
        now: Instant,
        mut sample_local: impl FnMut(ControllerPort) -> ContInput,
    ) -> Result<NetplayStatus, NetplayError> {
        let result = self.drive_network(now, &mut sample_local);
        self.finish_operation(result)
    }

    fn drive_network(
        &mut self,
        now: Instant,
        sample_local: &mut impl FnMut(ControllerPort) -> ContInput,
    ) -> Result<NetplayStatus, NetplayError> {
        self.check_active()?;
        let first_poll = *self.first_poll_at.get_or_insert(now);
        let tick_due = self.next_tick_at.is_none_or(|at| now >= at);
        // Start immediately. On later polls drain ACKs before a retry can
        // exhaust its budget for a datagram already acknowledged in the socket.
        if self.next_tick_at.is_none() {
            self.tick(now)?;
        }
        let mut network_progress = false;
        loop {
            match self.transport.receive()? {
                UdpTransportEvent::Idle => break,
                UdpTransportEvent::RemoteDigest(report) => {
                    self.tracker
                        .receive_remote_digest(report)
                        .map_err(Self::lockstep_error)?;
                }
                UdpTransportEvent::Progress | UdpTransportEvent::Established => {
                    network_progress = true
                }
                UdpTransportEvent::Discarded(_) => {}
            }
        }
        if !self.is_established() {
            if now.saturating_duration_since(first_poll) >= self.config.handshake_timeout {
                return Err(NetplayError::HandshakeTimeout(
                    self.config.handshake_timeout,
                ));
            }
            if tick_due && self.next_tick_at.is_some_and(|at| now >= at) {
                self.tick(now)?;
            }
            return Ok(NetplayStatus::Handshaking);
        }
        if !self.prefix_queued {
            self.queue_startup(sample_local)?;
        }
        self.flush_pending()?;
        if tick_due && self.next_tick_at.is_some_and(|at| now >= at) {
            self.tick(now)?;
        }
        if self.has_backpressure()
            || (fn64_abi::controller_input_wait().is_some() && !network_progress && !tick_due)
        {
            return Ok(NetplayStatus::Stalled);
        }
        Ok(NetplayStatus::Ready)
    }

    fn tick(&mut self, now: Instant) -> Result<(), NetplayError> {
        self.transport.tick()?;
        self.next_tick_at = Some(now + self.config.retry_interval);
        Ok(())
    }

    fn queue_startup(
        &mut self,
        sample_local: &mut impl FnMut(ControllerPort) -> ContInput,
    ) -> Result<(), NetplayError> {
        if !self.config.local_ports().is_empty() {
            let delay = self.config.input_delay.polls();
            for poll in 0..delay {
                let neutral = self.local_input(ControllerPollOrdinal::new(poll), &mut |_| {
                    ContInput::default()
                })?;
                self.transport.queue_input(neutral)?;
            }
            self.pending_input =
                Some(self.local_input(ControllerPollOrdinal::new(delay), sample_local)?);
        }
        self.prefix_queued = true;
        Ok(())
    }

    fn local_input(
        &self,
        ordinal: ControllerPollOrdinal,
        sample_local: &mut impl FnMut(ControllerPort) -> ContInput,
    ) -> Result<InputBundle, InputBundleError> {
        InputBundle::try_new(
            self.config.session,
            ordinal,
            self.config
                .local_ports()
                .iter()
                .map(|port| (port, sample_local(port))),
        )
    }

    pub fn local_ports(&self) -> ControllerPortSet {
        self.config.local_ports()
    }

    pub fn on_after_advance(
        &mut self,
        mut sample_local: impl FnMut(ControllerPort) -> ContInput,
    ) -> Result<AdvanceDisposition, NetplayError> {
        let result = self.capture_advance(&mut sample_local);
        self.finish_operation(result)
    }

    fn capture_advance(
        &mut self,
        sample_local: &mut impl FnMut(ControllerPort) -> ContInput,
    ) -> Result<AdvanceDisposition, NetplayError> {
        self.check_active()?;
        if let Some(poll) = fn64_abi::last_committed_controller_poll() {
            if self.next_commit.get().checked_sub(1) != Some(poll.ordinal.get()) {
                if poll.ordinal != self.next_commit {
                    return Err(NetplayError::PollOrdinal {
                        expected: self.next_commit,
                        found: poll.ordinal,
                    });
                }
                if self.has_backpressure() {
                    return Err(NetplayError::AdvanceWhileStalled(poll.ordinal));
                }
                let digest = fn64_abi::simulation_state_digest().map_err(|source| {
                    NetplayError::DigestCapture {
                        ordinal: poll.ordinal,
                        source,
                    }
                })?;
                self.last_local_digest = Some(digest);
                self.next_commit = poll
                    .ordinal
                    .checked_next()
                    .ok_or(NetplayError::OrdinalExhausted)?;
                self.pending_digest = Some(PendingDigest::Record(LockstepPollDigest {
                    session: self.config.session,
                    ordinal: poll.ordinal,
                    digest,
                }));
                self.flush_pending()?;
                if !self.config.local_ports().is_empty() {
                    let target = self
                        .next_commit
                        .checked_after(self.config.input_delay)
                        .ok_or(NetplayError::OrdinalExhausted)?;
                    self.pending_input = Some(self.local_input(target, sample_local)?);
                    if self.pending_digest.is_none() {
                        self.flush_pending()?;
                    }
                }
            }
        }
        Ok(if self.is_stalled() {
            AdvanceDisposition::Stalled
        } else {
            AdvanceDisposition::Ready
        })
    }

    fn flush_pending(&mut self) -> Result<(), NetplayError> {
        if let Some(PendingDigest::Record(report)) = self.pending_digest {
            match self
                .tracker
                .record_local_digest(report.ordinal, report.digest)
            {
                Ok(report) => self.pending_digest = Some(PendingDigest::Send(report)),
                Err(LockstepSessionError::DigestOutsideWindow { .. }) => return Ok(()),
                Err(error) => return Err(Self::lockstep_error(error)),
            }
        }
        if let Some(PendingDigest::Send(report)) = self.pending_digest {
            match self.transport.queue_digest(report) {
                Ok(()) => self.pending_digest = None,
                Err(UdpTransportError::SendWindowFull { .. }) => return Ok(()),
                Err(error) => return Err(error.into()),
            }
        }
        if let Some(bundle) = self.pending_input {
            match self.transport.queue_input(bundle) {
                Ok(()) => self.pending_input = None,
                Err(
                    UdpTransportError::SendWindowFull { .. }
                    | UdpTransportError::OutsideWindow { .. },
                ) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    fn lockstep_error(error: LockstepSessionError) -> NetplayError {
        match error {
            LockstepSessionError::Desync(error) => NetplayError::Desync(error),
            error => NetplayError::Lockstep(error),
        }
    }

    fn check_active(&self) -> Result<(), NetplayError> {
        if self.stopped {
            return Err(NetplayError::Stopped);
        }
        if let Some(error) = fn64_abi::authoritative_controller_input_failure() {
            return Err(NetplayError::InputSource(error));
        }
        Ok(())
    }

    fn finish_operation<T>(&mut self, result: Result<T, NetplayError>) -> Result<T, NetplayError> {
        if let Err(error) = &result {
            if let NetplayError::Desync(_) = error {
                // When the remote digest arrived first, the tracker detects
                // divergence before returning the local report. Send our
                // evidence before the terminal notice so both peers can compare.
                if let Some(PendingDigest::Record(report) | PendingDigest::Send(report)) =
                    self.pending_digest
                {
                    if let Err(error) = self.transport.queue_digest(report) {
                        eprintln!("[fn64-netplay] could not queue terminal digest: {error}");
                    }
                }
                if let Err(error) = self.transport.tick() {
                    eprintln!("[fn64-netplay] could not send terminal digest: {error}");
                }
            }
            match error {
                NetplayError::Stopped => {}
                NetplayError::Transport(
                    UdpTransportError::HandshakeRejected(_)
                    | UdpTransportError::HandshakeTimeout
                    | UdpTransportError::Disconnected(_)
                    | UdpTransportError::RetryLimit { .. }
                    | UdpTransportError::ConflictingDuplicate { .. }
                    | UdpTransportError::Closed,
                ) => self.stopped = true,
                _ => self.shutdown(error.disconnect_reason()),
            }
        }
        result
    }

    pub fn next_poll_deadline(&self, now: Instant) -> Instant {
        let Some(next_tick) = self.next_tick_at else {
            return now;
        };
        let deadline = (now + Duration::from_millis(2)).min(next_tick);
        if !self.is_established() {
            if let Some(started) = self.first_poll_at {
                return deadline.min(started + self.config.handshake_timeout);
            }
        }
        deadline
    }

    pub fn shutdown(&mut self, reason: DisconnectReason) {
        if !std::mem::replace(&mut self.stopped, true) {
            if let Err(error) = self.transport.disconnect(reason) {
                eprintln!("[fn64-netplay] disconnect notice failed: {error}");
            }
        }
    }

    pub fn committed_polls(&self) -> u64 {
        self.next_commit.get()
    }

    pub fn matched_polls(&self) -> u64 {
        self.tracker.next_comparison_ordinal().get()
    }

    pub fn last_local_digest(&self) -> Option<SimulationStateDigest> {
        self.last_local_digest
    }

    pub fn stats(&self) -> UdpTransportStats {
        self.transport.stats()
    }

    pub fn config(&self) -> &NetplayConfig {
        &self.config
    }

    pub fn is_established(&self) -> bool {
        self.transport.is_established()
    }

    pub fn is_stalled(&self) -> bool {
        !self.is_established()
            || self.has_backpressure()
            || fn64_abi::controller_input_wait().is_some()
    }

    fn has_backpressure(&self) -> bool {
        self.pending_digest.is_some() || self.pending_input.is_some()
    }
}

impl Drop for NetplaySession {
    fn drop(&mut self) {
        self.shutdown(DisconnectReason::Finished);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw() -> NetplayCliRaw {
        NetplayCliRaw {
            role: Some("host".into()),
            bind: Some("127.0.0.1:7000".parse().unwrap()),
            peer: Some("127.0.0.1:7001".parse().unwrap()),
            session: Some("0123456789aBCDEF0123456789abcdef".into()),
            ..NetplayCliRaw::default()
        }
    }

    #[test]
    fn resolved_netplay_settings_round_trip_and_cli_overrides_file() {
        let mut file = raw();
        file.delay = Some(5);
        file.guest_ports = Some("none".into());
        file.host_ports = Some("3,1".into());
        let cli = NetplayCliRaw {
            retry_ms: Some(9),
            ..NetplayCliRaw::default()
        };
        let config = cli.resolve(Some(file)).unwrap().unwrap();
        assert_eq!(config.capacity.get(), 12);
        assert_eq!(config.retry_interval, Duration::from_millis(9));
        assert_eq!(config.ports().bits(), 0b0101);
        let roundtrip: NetplayCliRaw = toml::from_str(&config.to_toml()).unwrap();
        assert_eq!(roundtrip.resolve(None).unwrap(), Some(config));
    }

    #[test]
    fn configuration_rejects_invalid_window_intervals_and_port_ownership() {
        use NetplayConfigError::*;
        for (raw, expected) in [
            (
                NetplayCliRaw {
                    delay: Some(u64::MAX),
                    ..raw()
                },
                Capacity,
            ),
            (
                NetplayCliRaw {
                    capacity: Some(5),
                    ..raw()
                },
                Capacity,
            ),
            (
                NetplayCliRaw {
                    retry_ms: Some(0),
                    ..raw()
                },
                ZeroInterval("retry-ms"),
            ),
            (
                NetplayCliRaw {
                    handshake_timeout_ms: Some(0),
                    ..raw()
                },
                ZeroInterval("handshake-timeout-ms"),
            ),
            (
                NetplayCliRaw {
                    host_ports: Some("1,1".into()),
                    ..raw()
                },
                Ports("host"),
            ),
            (
                NetplayCliRaw {
                    guest_ports: Some("0".into()),
                    ..raw()
                },
                Ports("guest"),
            ),
            (
                NetplayCliRaw {
                    host_ports: Some("1,2".into()),
                    ..raw()
                },
                Handshake(HandshakeMismatch::PortOwnership),
            ),
            (
                NetplayCliRaw {
                    host_ports: Some("none".into()),
                    guest_ports: Some("none".into()),
                    ..raw()
                },
                Handshake(HandshakeMismatch::PortSet),
            ),
        ] {
            assert_eq!(
                raw.resolve(None).unwrap_err().to_string(),
                expected.to_string()
            );
        }
        assert!(matches!(
            NetplayCliRaw {
                session: Some("é".repeat(16)),
                ..raw()
            }
            .resolve(None),
            Err(Session)
        ));
        assert!(matches!(
            NetplayCliRaw {
                peer: raw().bind,
                ..raw()
            }
            .resolve(None),
            Err(SameAddress)
        ));
    }

    #[test]
    fn build_and_simulation_fingerprints_bind_their_declared_inputs() {
        let build = runtime_fingerprint("c", b"program", "reference");
        for distinct in [
            runtime_fingerprint("rs", b"program", "reference"),
            runtime_fingerprint("c", b"other-program", "reference"),
            runtime_fingerprint("c", b"program", "wgpu"),
        ] {
            assert_ne!(build, distinct);
        }
        let ports = ControllerPortSet::from_ports([ControllerPort::PORT_1]);
        let other_ports = ControllerPortSet::from_ports([ControllerPort::PORT_2]);
        let policy = |title, ports, pak, save, tv| {
            simulation_policy(Some([title; 32]), ports, pak, save, tv, &[])
        };
        let base = policy(1, ports, false, CartridgeSaveChip::None, TvType::Ntsc);
        for distinct in [
            policy(2, ports, false, CartridgeSaveChip::None, TvType::Ntsc),
            policy(1, other_ports, false, CartridgeSaveChip::None, TvType::Ntsc),
            policy(1, ports, true, CartridgeSaveChip::None, TvType::Ntsc),
            policy(1, ports, false, CartridgeSaveChip::FlashRam, TvType::Ntsc),
            policy(1, ports, false, CartridgeSaveChip::None, TvType::Pal),
        ] {
            assert_ne!(base, distinct);
        }
    }

    #[test]
    fn retry_policy_scales_with_handshake_timeout_and_local_pad_slot_maps_owned_ports() {
        let host = raw().resolve(None).unwrap().unwrap();
        let policy = host.retry_policy();
        // Default 10_000ms / 25ms = 400 offers, 5_000ms / 25ms = 200 data retries.
        assert_eq!(policy.handshake_max_transmissions.get(), 400);
        assert_eq!(policy.data_max_transmissions.get(), 200);
        assert_eq!(host.local_pad_slot(ControllerPort::PORT_1), Some(0));
        assert_eq!(host.local_pad_slot(ControllerPort::PORT_2), None);

        let guest = NetplayCliRaw {
            role: Some("guest".into()),
            host_ports: Some("1".into()),
            guest_ports: Some("2,4".into()),
            retry_ms: Some(100),
            handshake_timeout_ms: Some(500),
            ..raw()
        }
        .resolve(None)
        .unwrap()
        .unwrap();
        // Clamped to at least 12 attempts even for short timeouts.
        assert_eq!(guest.retry_policy().handshake_max_transmissions.get(), 12);
        assert_eq!(guest.retry_policy().data_max_transmissions.get(), 50);
        assert_eq!(guest.local_pad_slot(ControllerPort::PORT_1), None);
        assert_eq!(guest.local_pad_slot(ControllerPort::PORT_2), Some(0));
        assert_eq!(guest.local_pad_slot(ControllerPort::PORT_4), Some(1));
    }
}

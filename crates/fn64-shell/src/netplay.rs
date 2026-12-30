//! The emulation thread owns the UDP session and its authoritative SI gate.

use std::net::{SocketAddr, UdpSocket};
use std::num::{NonZeroU16, NonZeroU64};
use std::time::{Duration, Instant};

use fn64_abi::{
    AuthoritativeControllerInput, AuthoritativeInputInstallError, SimulationStateDigestError,
};
use fn64_boot_harness::CartridgeSaveChip;
pub use fn64_net::{hex, parse_hex};
use fn64_net::{AudioWaitFade, SaveTypeMode, SemanticIdentity};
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

/// How long a finished soak keeps answering its peer.
const SOAK_LINGER: Duration = Duration::from_secs(1);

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
    /// Unattended determinism soak: drive the owned ports from a fixed input
    /// script, then exit after this many VI fields once every digest matched.
    #[arg(long = "netplay-soak-fields", value_name = "FIELDS")]
    #[serde(skip_serializing_if = "Option::is_none")]
    soak_fields: Option<NonZeroU64>,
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
    soak_fields: Option<NonZeroU64>,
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
        let soak_fields = self.soak_fields.or(file.soak_fields);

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
                soak_fields.is_some(),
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
            soak_fields,
        };
        // The public compatibility check includes the runtime's shape checks.
        let shape = config.handshake_with(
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

impl NetplayConfig {
    pub fn role(self) -> NetplayPeer {
        self.role
    }

    pub fn session(&self) -> &[u8; 16] {
        self.session.as_bytes()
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

    /// The offer for a game with this identity. The runtime-build field
    /// carries its semantic fingerprint, not a hash of this executable.
    pub fn handshake(self, identity: SemanticIdentity) -> HandshakeConfig {
        self.handshake_with(
            identity.rom_sha256,
            *identity.fingerprint().as_bytes(),
            identity.simulation_settings,
            identity.tv_type,
        )
    }

    fn handshake_with(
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
            soak_fields: self.soak_fields,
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

/// How guest instructions execute. Lanes charge guest time at different block
/// boundaries, so peers must run the same one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // Each build constructs only the lanes it can run.
pub enum ExecutionLane {
    LinkedC,
    LinkedRust,
    Dynamic,
    /// Compiled resident code; overlays run dynamically.
    NativeResident,
    /// Compiled resident code and overlays.
    NativeOverlays,
}

impl ExecutionLane {
    pub fn clock(
        self,
        revision: fn64_runtime::TimingRevision,
    ) -> fn64_boot_harness::field_replay::ReplayClock {
        use fn64_boot_harness::field_replay::ReplayClock;
        match self {
            Self::LinkedC => ReplayClock::LinkedC,
            Self::LinkedRust | Self::Dynamic | Self::NativeResident | Self::NativeOverlays => {
                ReplayClock::Rust(revision)
            }
        }
    }

    #[cfg(any(fn64_game_linked, test))]
    pub fn replay_stamp(
        self,
        file: &str,
        policy: [u8; 32],
    ) -> fn64_boot_harness::field_replay::TimingStamp {
        fn64_boot_harness::field_replay::TimingStamp::current(
            file,
            policy,
            self.clock(fn64_runtime::TimingRevision::PLAY),
        )
        .expect("computed file digest")
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::LinkedC => "linked-c",
            Self::LinkedRust => "linked-rs",
            Self::Dynamic => "dynamic",
            // Never "native" again: builds with and without overlays both used it.
            Self::NativeResident => "native-resident",
            Self::NativeOverlays => "native-overlays",
        }
    }
}

/// Host choices that change guest-visible state or timing. Values the
/// handshake compares on its own (ROM, TV type, save type) stay out, so that a
/// mismatch in one of them is reported by name.
pub struct SimulationSettings<'a> {
    pub title_digest: Option<[u8; 32]>,
    pub ports: ControllerPortSet,
    pub controller_pak: bool,
    pub lane: ExecutionLane,
    pub renderer: &'a str,
    pub boot_policy: &'a [u8],
    pub rdp_retirement: fn64_render::RdpRetirementPolicyId,
    /// Separate tagged `fn64.mod.sim.v1` digest appended ONLY when a mod
    /// profile is active; `None` leaves unprofiled digests byte-identical.
    pub mod_profile_sim_policy: Option<[u8; 32]>,
}

impl SimulationSettings<'_> {
    pub fn digest(&self) -> SimulationPolicyDigest {
        self.digest_for(fn64_runtime::TimingRevision::PLAY)
    }

    fn digest_for(&self, revision: fn64_runtime::TimingRevision) -> SimulationPolicyDigest {
        let clock = self.lane.clock(revision);
        let ports = [self.ports.bits(), u8::from(self.controller_pak)];
        let mut fields = vec![
            clock.name().as_bytes(),
            self.title_digest
                .as_ref()
                .map_or(&[][..], |digest| &digest[..]),
            &ports,
            self.lane.name().as_bytes(),
            self.renderer.as_bytes(),
            self.boot_policy,
        ];
        fields.extend(self.rdp_retirement.stamp().map(str::as_bytes));
        if let Some(sim_policy) = self.mod_profile_sim_policy.as_ref() {
            fields.push(b"fn64.mod.sim.v1");
            fields.push(sim_policy.as_slice());
        }
        SimulationPolicyDigest::from_bytes(hash_fields(b"fn64-shell-netplay-policy-v3", &fields))
    }
}

pub fn save_type_mode(chip: CartridgeSaveChip) -> SaveTypeMode {
    match chip {
        CartridgeSaveChip::None => SaveTypeMode::None,
        CartridgeSaveChip::Eeprom4k => SaveTypeMode::Eeprom4k,
        CartridgeSaveChip::Eeprom16k => SaveTypeMode::Eeprom16k,
        CartridgeSaveChip::SramBanked => SaveTypeMode::SramBanked,
        CartridgeSaveChip::FlashRam => SaveTypeMode::FlashRam,
    }
}

/// Presentation gain while the game waits for another player's input. Short
/// waits are ordinary jitter that the audio buffer already hides.
#[derive(Default)]
pub struct StallFade {
    stalled_since: Option<Instant>,
    fade: AudioWaitFade,
}

impl StallFade {
    const PATIENCE: Duration = Duration::from_millis(100);

    /// Returns the gain, `0.0..=1.0`, for this instant.
    pub fn update(&mut self, stalled: bool, now: Instant) -> f32 {
        let since = if stalled {
            Some(*self.stalled_since.get_or_insert(now))
        } else {
            self.stalled_since = None;
            None
        };
        let waiting =
            since.is_some_and(|since| now.saturating_duration_since(since) >= Self::PATIENCE);
        self.fade.update(waiting, now)
    }
}

/// Input for `port` at one poll of an unattended soak: a new stick direction
/// every half second or so, with Start and A tapped to move through menus.
fn soak_pad(port: ControllerPort, ordinal: ControllerPollOrdinal) -> ContInput {
    const START: u16 = 0x1000;
    const BUTTONS: [u16; 6] = [0x8000, 0x4000, 0x8000, 0x2000, 0x0010, 0x0008];
    let poll = ordinal.get();
    let step = poll / 32;
    // SplitMix64, so the script needs no state and each port differs.
    let mut mix = (step * 4 + port.index() as u64).wrapping_add(1);
    mix = mix.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    mix = (mix ^ (mix >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    mix ^= mix >> 27;
    let held = poll % 32 < 8;
    let button = match (held, step % 8) {
        (false, _) => 0,
        (true, 0) => START,
        (true, _) => BUTTONS[(mix % BUTTONS.len() as u64) as usize],
    };
    let axis = |byte: u64| (byte % 161) as i16 - 80;
    ContInput {
        button,
        stick_x: axis(mix >> 32 & 0xff) as i8,
        stick_y: axis(mix >> 40 & 0xff) as i8,
    }
}

/// Cost of the committed-state digest, one sample per poll.
#[derive(Default)]
struct DigestCost {
    samples_us: Vec<u32>,
}

impl DigestCost {
    fn record(&mut self, elapsed: Duration) {
        self.samples_us
            .push(u32::try_from(elapsed.as_micros()).unwrap_or(u32::MAX));
    }

    /// Mean, median, 99th percentile and maximum, in microseconds.
    fn summary(&self) -> Option<[u32; 4]> {
        let mut sorted = self.samples_us.clone();
        sorted.sort_unstable();
        let last = sorted.len().checked_sub(1)?;
        let total: u64 = sorted.iter().copied().map(u64::from).sum();
        let mean = u32::try_from(total / sorted.len() as u64).expect("a mean of u32 values");
        let at = |index: usize| sorted[index];
        Some([mean, at(last / 2), at(last * 99 / 100), at(last)])
    }
}

/// Where an unattended soak stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SoakStatus {
    Running,
    /// Every field ran; still exchanging the last digests. Do not advance.
    Draining,
    Finished,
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
    #[error("netplay cannot start while memory rules are active")]
    MemoryRulesActive,
    #[error(transparent)]
    HostCheats(#[from] fn64_abi::memory_rules::MemoryRuleError),
    #[error("netplay cannot start while a mod profile is active")]
    ModProfileActive,
}

std::thread_local! {
    static MOD_PROFILE_SESSION_ACTIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static NETPLAY_SESSION_ACTIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Mark or clear the calling simulation thread's active mod-profile session.
/// Refuses the reverse transition if netplay is already active on this thread.
pub fn set_mod_profile_session_active(active: bool) -> Result<(), NetplayError> {
    if active && NETPLAY_SESSION_ACTIVE.with(std::cell::Cell::get) {
        return Err(NetplayError::ModProfileActive);
    }
    MOD_PROFILE_SESSION_ACTIVE.with(|cell| cell.set(active));
    Ok(())
}

/// Whether the calling simulation thread currently runs an active mod profile.
pub fn is_mod_profile_session_active() -> bool {
    MOD_PROFILE_SESSION_ACTIVE.with(std::cell::Cell::get)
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
    /// Something was queued since the last transmission.
    unsent: bool,
    first_poll_at: Option<Instant>,
    next_tick_at: Option<Instant>,
    next_commit: ControllerPollOrdinal,
    last_local_digest: Option<SimulationStateDigest>,
    digest_cost: DigestCost,
    commit_span: Option<(Instant, Instant)>,
    completed_fields: u64,
    /// When a finished soak first saw every digest matched.
    drained_at: Option<Instant>,
    stopped: bool,
}

impl NetplaySession {
    pub fn install(
        config: NetplayConfig,
        handshake: HandshakeConfig,
    ) -> Result<Self, NetplayError> {
        if is_mod_profile_session_active() {
            return Err(NetplayError::ModProfileActive);
        }
        Self::install_with_socket(UdpSocket::bind(config.bind)?, config, handshake)
    }

    pub fn install_with_socket(
        socket: UdpSocket,
        config: NetplayConfig,
        handshake: HandshakeConfig,
    ) -> Result<Self, NetplayError> {
        Self::install_inner(socket, config, None, || handshake)
    }

    pub(crate) fn install_room(
        config: NetplayConfig,
        cheats: &fn64_net::room::HostSyncedCheats,
        offer: impl FnOnce() -> HandshakeConfig,
    ) -> Result<Self, NetplayError> {
        Self::install_inner(UdpSocket::bind(config.bind)?, config, Some(cheats), offer)
    }

    fn install_inner(
        socket: UdpSocket,
        config: NetplayConfig,
        cheats: Option<&fn64_net::room::HostSyncedCheats>,
        offer: impl FnOnce() -> HandshakeConfig,
    ) -> Result<Self, NetplayError> {
        if is_mod_profile_session_active() {
            return Err(NetplayError::ModProfileActive);
        }
        validate_addresses(socket.local_addr()?, config.peer)?;
        if let Some(cheats) = cheats {
            fn64_abi::memory_rules::install_synced_netplay_rule_group(
                cheats.source(),
                cheats.digest().0,
            )?;
        } else {
            fn64_abi::memory_rules::set_netplay_session_active(true)
                .map_err(|_| NetplayError::MemoryRulesActive)?;
        }
        let handshake = offer();
        if handshake
            != config.handshake_with(
                handshake.rom_sha256,
                handshake.runtime_build,
                handshake.simulation_policy,
                handshake.tv_type,
            )
        {
            let _ = fn64_abi::memory_rules::set_netplay_session_active(false);
            return Err(NetplayError::HandshakeConfig);
        }
        NETPLAY_SESSION_ACTIVE.with(|cell| cell.set(true));
        let (transport, source) = match LoopbackUdpTransport::connect_with_retry_policy(
            socket,
            config.peer,
            config.role,
            handshake,
            config.retry_policy(),
        ) {
            Ok(pair) => pair,
            Err(error) => {
                NETPLAY_SESSION_ACTIVE.with(|cell| cell.set(false));
                let _ = fn64_abi::memory_rules::set_netplay_session_active(false);
                return Err(error.into());
            }
        };
        let input = match AuthoritativeControllerInput::install(
            Box::new(source),
            handshake.session,
            handshake.ports,
            ControllerPollOrdinal::ZERO,
        ) {
            Ok(input) => input,
            Err(error) => {
                NETPLAY_SESSION_ACTIVE.with(|cell| cell.set(false));
                let _ = fn64_abi::memory_rules::set_netplay_session_active(false);
                return Err(error.into());
            }
        };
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
            unsent: false,
            first_poll_at: None,
            next_tick_at: None,
            next_commit: ControllerPollOrdinal::ZERO,
            last_local_digest: None,
            digest_cost: DigestCost::default(),
            commit_span: None,
            completed_fields: 0,
            drained_at: None,
            stopped: false,
        })
    }

    pub fn poll_network(
        &mut self,
        now: Instant,
        mut sample_local: impl FnMut(ControllerPort) -> ContInput,
    ) -> Result<NetplayStatus, NetplayError> {
        let result = self.drive_network(now, &mut sample_local);
        if self.soak_ran_every_field()
            && self.matched_polls() == self.committed_polls()
            && matches!(
                result,
                Err(NetplayError::Transport(UdpTransportError::Disconnected(
                    DisconnectReason::Finished
                )))
            )
        {
            // The peer finished the same soak first; nothing is left to compare.
            self.stopped = true;
            self.drained_at = now.checked_sub(SOAK_LINGER);
            return Ok(NetplayStatus::Stalled);
        }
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
        if self.unsent || (tick_due && self.next_tick_at.is_some_and(|at| now >= at)) {
            self.tick(now)?;
        }
        if self.has_backpressure()
            || (fn64_abi::controller_input_wait().is_some() && !network_progress && !tick_due)
        {
            return Ok(NetplayStatus::Stalled);
        }
        Ok(NetplayStatus::Ready)
    }

    /// Count one completed VI field.
    pub fn note_field(&mut self) {
        self.completed_fields += 1;
    }

    fn soak_ran_every_field(&self) -> bool {
        self.config
            .soak_fields
            .is_some_and(|fields| self.completed_fields >= fields.get())
    }

    /// Call after `poll_network`. A soak ends only once every committed poll
    /// has been compared, and stays a little longer so the peer can finish.
    pub fn soak_status(&mut self, now: Instant) -> SoakStatus {
        if !self.soak_ran_every_field() {
            return SoakStatus::Running;
        }
        if self.matched_polls() != self.committed_polls() || self.has_backpressure() {
            return SoakStatus::Draining;
        }
        let drained_at = *self.drained_at.get_or_insert(now);
        if now.saturating_duration_since(drained_at) >= SOAK_LINGER {
            SoakStatus::Finished
        } else {
            SoakStatus::Draining
        }
    }

    fn tick(&mut self, now: Instant) -> Result<(), NetplayError> {
        self.transport.tick()?;
        self.unsent = false;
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
                self.unsent = true;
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
        let soaking = self.config.soak_fields.is_some();
        InputBundle::try_new(
            self.config.session,
            ordinal,
            self.config.local_ports().iter().map(|port| {
                let pad = if soaking {
                    soak_pad(port, ordinal)
                } else {
                    sample_local(port)
                };
                (port, pad)
            }),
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
                let started = Instant::now();
                let digest = fn64_abi::simulation_state_digest().map_err(|source| {
                    NetplayError::DigestCapture {
                        ordinal: poll.ordinal,
                        source,
                    }
                })?;
                let finished = Instant::now();
                self.digest_cost.record(finished - started);
                self.commit_span.get_or_insert((started, started)).1 = started;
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
                // The peer may already be waiting for this input. The retry
                // interval paces only repeats.
                if self.unsent {
                    self.tick(Instant::now())?;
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
                Ok(()) => {
                    self.pending_digest = None;
                    self.unsent = true;
                }
                Err(UdpTransportError::SendWindowFull { .. }) => return Ok(()),
                Err(error) => return Err(error.into()),
            }
        }
        if let Some(bundle) = self.pending_input {
            match self.transport.queue_input(bundle) {
                Ok(()) => {
                    self.pending_input = None;
                    self.unsent = true;
                }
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
                    | UdpTransportError::PeerSilent { .. }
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

    /// Digest cost and poll rate for the exit report.
    pub fn cost_report(&self) -> Option<String> {
        let [mean, p50, p99, max] = self.digest_cost.summary()?;
        let (first, last) = self.commit_span?;
        let seconds = (last - first).as_secs_f64();
        let intervals = self.digest_cost.samples_us.len() - 1;
        let rate = if seconds > 0.0 {
            intervals as f64 / seconds
        } else {
            0.0
        };
        Some(format!(
            "digest_us mean={mean} p50={p50} p99={p99} max={max} polls_per_second={rate:.2} \
             poll_seconds={seconds:.1} fields={}",
            self.completed_fields
        ))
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
            || self.soak_ran_every_field()
            || fn64_abi::controller_input_wait().is_some()
    }

    fn has_backpressure(&self) -> bool {
        self.pending_digest.is_some() || self.pending_input.is_some()
    }
}

impl Drop for NetplaySession {
    fn drop(&mut self) {
        self.shutdown(DisconnectReason::Finished);
        NETPLAY_SESSION_ACTIVE.with(|cell| cell.set(false));
        let _ = fn64_abi::memory_rules::set_netplay_session_active(false);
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
    fn linked_c_policy_is_independent_of_rust_clock_and_build_features() {
        let settings = SimulationSettings {
            title_digest: Some([1; 32]),
            ports: ControllerPortSet::from_ports([ControllerPort::PORT_1]),
            controller_pak: false,
            lane: ExecutionLane::LinkedC,
            renderer: "wgpu",
            boot_policy: &[],
            rdp_retirement: fn64_render::RdpRetirementPolicyId::CompatibilityV2,
            mod_profile_sim_policy: None,
        };
        use fn64_runtime::TimingRevision::{Block, Issue};
        assert_eq!(settings.digest_for(Block), settings.digest_for(Issue));
        let file = "a".repeat(64);
        let stamp = settings
            .lane
            .replay_stamp(&file, *settings.digest().as_bytes());
        assert_eq!(
            serde_json::to_value(stamp).unwrap()["timing_revision"],
            "linked-c"
        );
        for lane in [
            ExecutionLane::Dynamic,
            ExecutionLane::NativeResident,
            ExecutionLane::NativeOverlays,
            ExecutionLane::LinkedRust,
        ] {
            let other = SimulationSettings { lane, ..settings };
            assert_ne!(other.digest_for(Block), other.digest_for(Issue));
        }
        // One fixed v3 digest across default and --no-default-features builds.
        assert_eq!(
            settings.digest().as_bytes(),
            &[
                136, 244, 182, 55, 174, 29, 25, 249, 12, 140, 121, 47, 31, 146, 66, 147, 92, 244,
                48, 143, 14, 126, 60, 81, 72, 62, 141, 252, 168, 25, 145, 56
            ]
        );
    }

    #[test]
    fn simulation_settings_bind_every_declared_input() {
        let ports = ControllerPortSet::from_ports([ControllerPort::PORT_1]);
        let base = || SimulationSettings {
            title_digest: Some([1; 32]),
            ports,
            controller_pak: false,
            lane: ExecutionLane::Dynamic,
            renderer: "wgpu",
            boot_policy: &[],
            rdp_retirement: fn64_render::RdpRetirementPolicyId::CompatibilityV2,
            mod_profile_sim_policy: None,
        };
        assert_eq!(base().digest(), base().digest());
        for distinct in [
            SimulationSettings {
                title_digest: Some([2; 32]),
                ..base()
            },
            SimulationSettings {
                ports: ControllerPortSet::from_ports([ControllerPort::PORT_2]),
                ..base()
            },
            SimulationSettings {
                controller_pak: true,
                ..base()
            },
            SimulationSettings {
                lane: ExecutionLane::NativeResident,
                ..base()
            },
            SimulationSettings {
                renderer: "reference",
                ..base()
            },
            SimulationSettings {
                boot_policy: &[1],
                ..base()
            },
            SimulationSettings {
                rdp_retirement: fn64_render::RdpRetirementPolicyId::WorkV3,
                ..base()
            },
        ] {
            assert_ne!(base().digest(), distinct.digest());
        }
        use ExecutionLane::{Dynamic, LinkedC, LinkedRust, NativeOverlays, NativeResident};
        let lanes = [LinkedC, LinkedRust, Dynamic, NativeResident, NativeOverlays];
        let digests = lanes.map(|lane| SimulationSettings { lane, ..base() }.digest());
        for (at, digest) in digests.iter().enumerate() {
            assert!(!digests[..at].contains(digest), "{:?}", lanes[at]);
        }
    }

    #[test]
    fn the_offer_carries_a_fingerprint_of_the_game_and_not_of_the_executable() {
        let identity = SemanticIdentity {
            rom_sha256: [3; 32],
            tv_type: TvType::Pal,
            save_type: save_type_mode(CartridgeSaveChip::FlashRam),
            simulation_settings: SimulationPolicyDigest::from_bytes([4; 32]),
        };
        let offer = raw().resolve(None).unwrap().unwrap().handshake(identity);
        assert_eq!(offer.runtime_build, *identity.fingerprint().as_bytes());
        assert_eq!((offer.rom_sha256, offer.tv_type), ([3; 32], TvType::Pal));
        assert_eq!(offer.simulation_policy, identity.simulation_settings);
    }

    #[test]
    fn audio_fades_only_after_a_stall_of_100_ms_and_returns_smoothly() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut fade = StallFade::default();
        for ms in (0..100).step_by(5) {
            assert_eq!(fade.update(true, at(ms)), 1.0, "{ms} ms");
        }
        // Another short wait starts its own 100 ms.
        assert_eq!(fade.update(false, at(100)), 1.0);
        for ms in [105, 150, 200] {
            assert_eq!(fade.update(true, at(ms)), 1.0, "{ms} ms");
        }
        assert_eq!(fade.update(true, at(205)), 1.0);
        let fading = fade.update(true, at(225));
        assert!((0.0..1.0).contains(&fading) && fading > 0.0, "{fading}");
        assert_eq!(fade.update(true, at(300)), 0.0);
        assert_eq!(fade.update(false, at(301)), 0.0);
        let returning = fade.update(false, at(315));
        assert!(returning > 0.0 && returning < 1.0, "{returning}");
        assert_eq!(fade.update(false, at(400)), 1.0);
    }

    #[test]
    fn soak_input_is_a_pure_function_of_port_and_poll() {
        let pads = |port| {
            (0..512)
                .map(|poll| soak_pad(port, ControllerPollOrdinal::new(poll)))
                .collect::<Vec<_>>()
        };
        let first = pads(ControllerPort::PORT_1);
        assert_eq!(first, pads(ControllerPort::PORT_1));
        assert_ne!(first, pads(ControllerPort::PORT_2));
        assert!(first.iter().any(|pad| pad.button == 0x1000));
        assert!(first.iter().any(|pad| pad.button == 0));
    }

    #[test]
    fn digest_cost_reports_mean_median_tail_and_maximum() {
        let mut cost = DigestCost::default();
        assert_eq!(cost.summary(), None);
        for us in 1..=101 {
            cost.record(Duration::from_micros(us));
        }
        assert_eq!(cost.summary(), Some([51, 51, 100, 101]));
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

    #[test]
    fn mod_profile_sim_policy_changes_digest_and_interlock_blocks_netplay() {
        let ports = ControllerPortSet::from_ports([ControllerPort::PORT_1]);
        let plain = SimulationSettings {
            title_digest: Some([1; 32]),
            ports,
            controller_pak: false,
            lane: ExecutionLane::Dynamic,
            renderer: "wgpu",
            boot_policy: &[],
            rdp_retirement: fn64_render::RdpRetirementPolicyId::CompatibilityV2,
            mod_profile_sim_policy: None,
        };
        let profiled = SimulationSettings {
            mod_profile_sim_policy: Some([0x5A; 32]),
            ..plain
        };
        assert_ne!(plain.digest(), profiled.digest());

        // Bidirectional thread-local interlock blocks NetplaySession::install
        // while a mod profile session is active, and restores cleanly on clear.
        assert!(!is_mod_profile_session_active());
        set_mod_profile_session_active(true).unwrap();
        assert!(is_mod_profile_session_active());
        let config = raw().resolve(None).unwrap().unwrap();
        let handshake = config.handshake(SemanticIdentity {
            rom_sha256: [0; 32],
            tv_type: TvType::Ntsc,
            save_type: save_type_mode(CartridgeSaveChip::None),
            simulation_settings: plain.digest(),
        });
        let err = match NetplaySession::install(config, handshake) {
            Ok(_) => panic!("expected NetplaySession::install to fail while mod profile is active"),
            Err(err) => err,
        };
        assert!(
            matches!(err, NetplayError::ModProfileActive),
            "expected ModProfileActive, got {err:?}"
        );
        set_mod_profile_session_active(false).unwrap();
        assert!(!is_mod_profile_session_active());
    }
}

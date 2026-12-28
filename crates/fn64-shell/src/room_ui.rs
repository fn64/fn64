//! Shows a [`RoomView`] through `fn64-ui`'s Couch types, and turns the
//! player's Couch commands into room commands. The home window and the in-game
//! drawer share both directions.
#![allow(dead_code)]

use std::sync::Arc;

use fn64_net::admission::{IdentityField, IdentityMismatch};
use fn64_net::fingerprint::{SaveTypeMode, SemanticIdentity, SIMULATION_PROTOCOL_VERSION};
use fn64_net::room::{
    ChatText, GameRef, GoneReason, Invite, MatchOutcome, MatchPhase, MemberName, RomStatus,
    RoomCommand, RoomView, Seat,
};
use fn64_runtime::multiplayer::wire::{SimulationPolicyDigest, NETPLAY_PROTOCOL_VERSION};
use fn64_runtime::TvType;
use fn64_ui::couch::{
    ChatLine, CouchCommand, CouchPort, LinkQuality, MemberGame, PortOccupant, RoomInfo, RoomMember,
    RoomNotice, RoomPhase,
};

/// Round trips a delay-based lockstep match hides well, and barely.
pub const PREFLIGHT_GOOD_PING_MS: u32 = 90;
pub const PREFLIGHT_FAIR_PING_MS: u32 = 180;

/// One domain checked during pre-join netplay invite preflight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreflightCheckKind {
    BuildProtocol,
    LocalRom,
    SimulationSettings,
    PortAvailability,
    HostSavePolicy,
    RelayLatency,
}

impl PreflightCheckKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::BuildProtocol => "Build & protocol",
            Self::LocalRom => "Local ROM identity",
            Self::SimulationSettings => "Simulation settings",
            Self::PortAvailability => "Ports & seats",
            Self::HostSavePolicy => "Host save policy",
            Self::RelayLatency => "Relay & latency",
        }
    }
}

/// Outcome of one pre-join check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreflightStatus {
    Pass,
    Warning,
    Fail,
}

/// One structured check row inside [`InvitePreflightReport`].
/// Invariant: every `PreflightStatus::Fail` carries `remedy: Some(non_empty)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreflightCheck {
    pub kind: PreflightCheckKind,
    pub status: PreflightStatus,
    pub summary: String,
    /// Exactly one concrete actionable remedy when `status == PreflightStatus::Fail`
    /// (and optional guidance when `status == PreflightStatus::Warning`).
    pub remedy: Option<String>,
}

impl PreflightCheck {
    pub fn pass(kind: PreflightCheckKind, summary: impl Into<String>) -> Self {
        Self {
            kind,
            status: PreflightStatus::Pass,
            summary: summary.into(),
            remedy: None,
        }
    }

    pub fn warn(
        kind: PreflightCheckKind,
        summary: impl Into<String>,
        remedy: Option<String>,
    ) -> Self {
        Self {
            kind,
            status: PreflightStatus::Warning,
            summary: summary.into(),
            remedy,
        }
    }

    pub fn fail(
        kind: PreflightCheckKind,
        summary: impl Into<String>,
        remedy: impl Into<String>,
    ) -> Self {
        let remedy = remedy.into();
        debug_assert!(
            !remedy.trim().is_empty(),
            "every failed invite preflight check must provide one concrete remedy"
        );
        Self {
            kind,
            status: PreflightStatus::Fail,
            summary: summary.into(),
            remedy: Some(remedy),
        }
    }
}

/// Build and protocol snapshot for local vs expected remote peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildCompatInput {
    pub local_wire_protocol: u16,
    pub expected_wire_protocol: u16,
    pub local_sim_protocol: u16,
    pub expected_sim_protocol: u16,
    pub local_fingerprint: Option<[u8; 32]>,
    pub expected_fingerprint: Option<[u8; 32]>,
}

impl Default for BuildCompatInput {
    fn default() -> Self {
        Self {
            local_wire_protocol: NETPLAY_PROTOCOL_VERSION,
            expected_wire_protocol: NETPLAY_PROTOCOL_VERSION,
            local_sim_protocol: SIMULATION_PROTOCOL_VERSION,
            expected_sim_protocol: SIMULATION_PROTOCOL_VERSION,
            local_fingerprint: None,
            expected_fingerprint: None,
        }
    }
}

/// Local ROM match result for invite preflight. Never contains or sends ROM bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalRomPreflight {
    /// The host has not selected a game yet; local library is ready to check once chosen.
    PendingHostSelection,
    /// Exact normalized SHA-256 match found locally.
    Matched { title: String, sha256_prefix: String },
    /// Same cartridge family found locally, but normalized SHA-256 differs.
    DifferentVersion { title: String, expected_sha256_prefix: String },
    /// No matching ROM found in the local library.
    Missing { title: String, expected_sha256_prefix: String },
}

impl LocalRomPreflight {
    pub fn from_status(game: &GameRef, status: RomStatus) -> Self {
        let title = game.title.as_str().to_owned();
        let prefix = fn64_net::hex(&game.rom_sha256.0)[..12].to_owned();
        match status {
            RomStatus::HasGame => Self::Matched {
                title,
                sha256_prefix: prefix,
            },
            RomStatus::DifferentVersion => Self::DifferentVersion {
                title,
                expected_sha256_prefix: prefix,
            },
            RomStatus::MissingGame | RomStatus::Checking => Self::Missing {
                title,
                expected_sha256_prefix: prefix,
            },
        }
    }
}

/// Simulation settings digest and offline-modifier status for invite preflight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimulationSettingsPreflight {
    pub local_digest: SimulationPolicyDigest,
    pub expected_digest: Option<SimulationPolicyDigest>,
    pub local_tv_type: TvType,
    pub expected_tv_type: Option<TvType>,
    pub local_save_type: SaveTypeMode,
    pub expected_save_type: Option<SaveTypeMode>,
    pub local_patch_active: bool,
    pub local_memory_rules_active: bool,
}

impl Default for SimulationSettingsPreflight {
    fn default() -> Self {
        Self {
            local_digest: SimulationPolicyDigest::from_bytes([0; 32]),
            expected_digest: None,
            local_tv_type: TvType::Ntsc,
            expected_tv_type: None,
            local_save_type: SaveTypeMode::None,
            expected_save_type: None,
            local_patch_active: false,
            local_memory_rules_active: false,
        }
    }
}

/// Seat/port capacity and seat-loss visibility for 2-seat and 4-seat rooms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortAvailabilityPreflight {
    /// Maximum playable seats in this room (typically 2 or 4).
    pub seat_capacity: u8,
    /// Seats currently occupied by existing room members (`0..=seat_capacity`).
    pub occupied_seats: u8,
    /// Whether the player intends to watch as a spectator if all seats are full.
    pub join_as_spectator: bool,
    /// Local gamepads currently detected (keyboard still covers P1 when 0).
    pub local_gamepads: u8,
    /// Seats lost/dropped in the current or previous match (become idle until next match).
    pub lost_seats: Vec<u8>,
}

impl Default for PortAvailabilityPreflight {
    fn default() -> Self {
        Self {
            seat_capacity: 4,
            occupied_seats: 1,
            join_as_spectator: false,
            local_gamepads: 0,
            lost_seats: Vec::new(),
        }
    }
}

/// Host save policy disclosure checked before entering a room.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostSavePolicyPreflight {
    pub is_host: bool,
    pub host_uses_controller_pak: bool,
    /// Non-empty if the host's save is locked by another window or has an unsupported size.
    pub blocker: Option<String>,
}

impl Default for HostSavePolicyPreflight {
    fn default() -> Self {
        Self {
            is_host: false,
            host_uses_controller_pak: false,
            blocker: None,
        }
    }
}

/// Relay endpoint reachability and peer RTT status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayLatencyPreflight {
    Reachable {
        endpoint: String,
        relay_rtt_ms: u32,
        slowest_peer_ping_ms: Option<u32>,
    },
    Unreachable {
        endpoint: String,
        error: String,
    },
    InvalidUrl {
        raw: String,
        error: String,
    },
}

/// Complete input for pre-join invite preflight evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvitePreflightInput {
    pub invite_code: String,
    pub relay_url: String,
    pub requires_join_key: bool,
    pub build: BuildCompatInput,
    pub rom: LocalRomPreflight,
    pub settings: SimulationSettingsPreflight,
    pub ports: PortAvailabilityPreflight,
    pub host_save: HostSavePolicyPreflight,
    pub relay: RelayLatencyPreflight,
}

/// Result of pre-join invite preflight ("Join with Confidence").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvitePreflightReport {
    pub invite_code: String,
    pub relay_url: String,
    /// Always `false`: fn64 netplay preflight verifies SHA-256 locally and never sends ROM bytes.
    pub rom_bytes_transmitted: bool,
    pub host_save_disclosure: String,
    pub checks: Vec<PreflightCheck>,
}

impl InvitePreflightReport {
    pub fn ready_to_join(&self) -> bool {
        self.checks
            .iter()
            .all(|check| check.status != PreflightStatus::Fail)
    }

    pub fn failed_count(&self) -> usize {
        self.checks
            .iter()
            .filter(|check| check.status == PreflightStatus::Fail)
            .count()
    }

    pub fn warning_count(&self) -> usize {
        self.checks
            .iter()
            .filter(|check| check.status == PreflightStatus::Warning)
            .count()
    }

    pub fn check(&self, kind: PreflightCheckKind) -> Option<&PreflightCheck> {
        self.checks.iter().find(|check| check.kind == kind)
    }
}

/// Estimate delayed-lockstep input delay in milliseconds using the room rule
/// (`half slowest RTT + 8 ms + one 60 Hz poll`, clamped to `2..=15` polls).
pub fn estimate_lockstep_delay_ms(rtt_ms: u32) -> u32 {
    let raw_ms = rtt_ms / 2 + 8 + 17;
    let polls = raw_ms.div_ceil(17).clamp(2, 15);
    polls * 1000 / 60
}

/// Build a local [`SemanticIdentity`] fingerprint for preflight comparison.
pub fn local_semantic_fingerprint(
    rom_sha256: [u8; 32],
    tv_type: TvType,
    save_type: SaveTypeMode,
    simulation_settings: SimulationPolicyDigest,
) -> [u8; 32] {
    let identity = SemanticIdentity {
        rom_sha256,
        tv_type,
        save_type,
        simulation_settings,
    };
    *identity.fingerprint().as_bytes()
}

/// Evaluate all six pre-join invite preflight checks before entering a room.
/// Pure and deterministic: callers supply local library lookup and relay probe
/// results computed off the UI thread.
pub fn evaluate_invite_preflight(input: &InvitePreflightInput) -> InvitePreflightReport {
    let mut checks = Vec::with_capacity(6);

    // 1. Build & protocol compatibility.
    let build_check = if input.build.local_wire_protocol != input.build.expected_wire_protocol {
        PreflightCheck::fail(
            PreflightCheckKind::BuildProtocol,
            format!(
                "Netplay wire protocol mismatch: local v{}, room expects v{}.",
                input.build.local_wire_protocol, input.build.expected_wire_protocol
            ),
            format!(
                "Install the fn64 release speaking netplay wire protocol v{} before joining.",
                input.build.expected_wire_protocol
            ),
        )
    } else if input.build.local_sim_protocol != input.build.expected_sim_protocol {
        PreflightCheck::fail(
            PreflightCheckKind::BuildProtocol,
            format!(
                "Simulation protocol mismatch: local v{}, room expects v{}.",
                input.build.local_sim_protocol, input.build.expected_sim_protocol
            ),
            format!(
                "Update fn64 to match simulation protocol v{} (both peers run --no-native dynamic engine).",
                input.build.expected_sim_protocol
            ),
        )
    } else if let (Some(local_fp), Some(expected_fp)) =
        (input.build.local_fingerprint, input.build.expected_fingerprint)
    {
        if local_fp != expected_fp {
            PreflightCheck::fail(
                PreflightCheckKind::BuildProtocol,
                format!(
                    "Semantic build fingerprint mismatch (local {}, room {}).",
                    &fn64_net::hex(&local_fp)[..12],
                    &fn64_net::hex(&expected_fp)[..12],
                ),
                "Align fn64 build version, ROM revision, and simulation settings with the host before joining.",
            )
        } else {
            PreflightCheck::pass(
                PreflightCheckKind::BuildProtocol,
                format!(
                    "Compatible: wire v{} · sim v{} · semantic fingerprint matched (dynamic engine).",
                    input.build.local_wire_protocol, input.build.local_sim_protocol
                ),
            )
        }
    } else {
        PreflightCheck::pass(
            PreflightCheckKind::BuildProtocol,
            format!(
                "Compatible: wire v{} · sim v{} (all room runners use --no-native dynamic engine).",
                input.build.local_wire_protocol, input.build.local_sim_protocol
            ),
        )
    };
    checks.push(build_check);

    // 2. Local ROM identity match (never transmits ROM bytes).
    let rom_check = match &input.rom {
        LocalRomPreflight::PendingHostSelection => PreflightCheck::warn(
            PreflightCheckKind::LocalRom,
            "Host has not selected a game yet — your local library will be matched by SHA-256 once chosen (ROM bytes are never sent).",
            None,
        ),
        LocalRomPreflight::Matched {
            title,
            sha256_prefix,
        } => PreflightCheck::pass(
            PreflightCheckKind::LocalRom,
            format!("Exact local ROM match for {title} ({sha256_prefix}…); no ROM bytes sent."),
        ),
        LocalRomPreflight::DifferentVersion {
            title,
            expected_sha256_prefix,
        } => PreflightCheck::fail(
            PreflightCheckKind::LocalRom,
            format!(
                "Different revision of {title} in local library (room expects SHA-256 {expected_sha256_prefix}…)."
            ),
            format!(
                "Add the exact matching ROM revision ({expected_sha256_prefix}…) to your Library; fn64 never transfers ROM files."
            ),
        ),
        LocalRomPreflight::Missing {
            title,
            expected_sha256_prefix,
        } => PreflightCheck::fail(
            PreflightCheckKind::LocalRom,
            format!(
                "{title} ({expected_sha256_prefix}…) was not found in your local library."
            ),
            format!(
                "Drop your own copy of {title} (.z64/.n64/.v64) into Library before joining."
            ),
        ),
    };
    checks.push(rom_check);

    // 3. Simulation settings digest & offline-only modifier checks.
    let settings_check = if input.settings.local_patch_active {
        PreflightCheck::fail(
            PreflightCheckKind::SimulationSettings,
            "An offline soft patch (--patch / fn64.toml patch) is active locally.",
            "Remove --patch or clear `patch` in fn64.toml before joining an online room.",
        )
    } else if input.settings.local_memory_rules_active {
        PreflightCheck::fail(
            PreflightCheckKind::SimulationSettings,
            "Offline memory rules (--memory-rules / fn64.toml memory-rules) are active locally.",
            "Disable --memory-rules and clear `memory-rules` in fn64.toml before joining.",
        )
    } else if let Some(expected_tv) = input
        .settings
        .expected_tv_type
        .filter(|&tv| tv != input.settings.local_tv_type)
    {
        PreflightCheck::fail(
            PreflightCheckKind::SimulationSettings,
            format!(
                "TV standard mismatch: local {:?}, room expects {:?}.",
                input.settings.local_tv_type, expected_tv
            ),
            format!(
                "Use the {:?} ROM revision matching the room's TV standard.",
                expected_tv
            ),
        )
    } else if let Some(expected_save) = input
        .settings
        .expected_save_type
        .filter(|&save| save != input.settings.local_save_type)
    {
        PreflightCheck::fail(
            PreflightCheckKind::SimulationSettings,
            format!(
                "Cartridge save type mismatch: local {:?}, room expects {:?}.",
                input.settings.local_save_type, expected_save
            ),
            format!(
                "Reset local save-type overrides so both peers resolve {:?}.",
                expected_save
            ),
        )
    } else if let Some(expected_digest) = input
        .settings
        .expected_digest
        .filter(|&digest| digest != input.settings.local_digest)
    {
        PreflightCheck::fail(
            PreflightCheckKind::SimulationSettings,
            format!(
                "Simulation settings digest mismatch: local {}, room {}.",
                &fn64_net::hex(input.settings.local_digest.as_bytes())[..12],
                &fn64_net::hex(expected_digest.as_bytes())[..12],
            ),
            "Match the host's simulation settings (such as Controller Pak selection) in fn64.toml before starting.",
        )
    } else {
        PreflightCheck::pass(
            PreflightCheckKind::SimulationSettings,
            format!(
                "Simulation settings digest {}… clean (no offline patches or memory rules).",
                &fn64_net::hex(input.settings.local_digest.as_bytes())[..12]
            ),
        )
    };
    checks.push(settings_check);

    // 4. Port availability & seat-loss policy (2-seat and 4-seat rooms).
    let cap = input.ports.seat_capacity.clamp(1, 4);
    let occupied = input.ports.occupied_seats.min(cap);
    let open = cap.saturating_sub(occupied);
    let port_check = if cap < 2 {
        PreflightCheck::fail(
            PreflightCheckKind::PortAvailability,
            format!("Room seat capacity ({cap}) is below the 2-player minimum."),
            "Configure at least 2 playable seats (up to 4) before starting a match.",
        )
    } else if open == 0 && !input.ports.join_as_spectator {
        PreflightCheck::fail(
            PreflightCheckKind::PortAvailability,
            format!("All {cap} controller seats (P1–P{cap}) are occupied."),
            format!("Ask the host to free one of the {cap} seats or switch to Watch (spectator) mode."),
        )
    } else if !input.ports.lost_seats.is_empty() {
        let seats = input
            .ports
            .lost_seats
            .iter()
            .map(|p| format!("P{p}"))
            .collect::<Vec<_>>()
            .join(", ");
        PreflightCheck::warn(
            PreflightCheckKind::PortAvailability,
            format!(
                "Seat loss detected ({seats} dropped and reads idle until the next match); {open} of {cap} seats open."
            ),
            Some("Wait for the next match or ask the host to reassign seats before restarting.".to_owned()),
        )
    } else if input.ports.local_gamepads == 0 {
        PreflightCheck::warn(
            PreflightCheckKind::PortAvailability,
            format!(
                "{open} of {cap} seats open (no gamepad connected — keyboard drives your assigned port)."
            ),
            Some("Connect a controller now if you prefer gamepad input over keyboard.".to_owned()),
        )
    } else {
        PreflightCheck::pass(
            PreflightCheckKind::PortAvailability,
            format!(
                "{open} of {cap} seats open · {} gamepad(s) ready (dropped seats stay idle until next match).",
                input.ports.local_gamepads
            ),
        )
    };
    checks.push(port_check);

    // 5. Host-save policy disclosure.
    let host_save_disclosure = if input.host_save.is_host {
        if input.host_save.host_uses_controller_pak {
            "Host save policy: you play from your own profile and keep progress; your cartridge save and P1 Controller Pak are shared with seated guests for this match."
                .to_owned()
        } else {
            "Host save policy: you play from your own profile and keep progress; your cartridge save is shared with seated guests for this match (Controller Pak is off)."
                .to_owned()
        }
    } else if input.host_save.host_uses_controller_pak {
        "Host save policy: you boot from the host's cartridge save and P1 Controller Pak in a throwaway match profile; your own saves are never read or modified."
            .to_owned()
    } else {
        "Host save policy: you boot from the host's cartridge save in a throwaway match profile; your own saves are never read or modified."
            .to_owned()
    };
    let save_check = if let Some(blocker) = &input.host_save.blocker {
        PreflightCheck::fail(
            PreflightCheckKind::HostSavePolicy,
            format!("Host save check failed: {blocker}"),
            "Close any other fn64 window holding this game's save and verify the save file size before starting.",
        )
    } else {
        PreflightCheck::pass(PreflightCheckKind::HostSavePolicy, host_save_disclosure.clone())
    };
    checks.push(save_check);

    // 6. Relay reachability & peer latency status.
    let relay_check = match &input.relay {
        RelayLatencyPreflight::InvalidUrl { raw, error } => PreflightCheck::fail(
            PreflightCheckKind::RelayLatency,
            format!("Invalid relay URL `{raw}`: {error}"),
            "Provide a valid ws:// or wss:// relay URL via the invite link or --relay-url.",
        ),
        RelayLatencyPreflight::Unreachable { endpoint, error } => PreflightCheck::fail(
            PreflightCheckKind::RelayLatency,
            format!("Relay outage at {endpoint}: {error}"),
            format!(
                "Check that the relay at {endpoint} is reachable, or switch --relay-url / [netplay] relay-url to a healthy relay."
            ),
        ),
        RelayLatencyPreflight::Reachable {
            endpoint,
            relay_rtt_ms,
            slowest_peer_ping_ms,
        } => {
            let effective_rtt = slowest_peer_ping_ms.unwrap_or(*relay_rtt_ms);
            let est_delay = estimate_lockstep_delay_ms(effective_rtt);
            if effective_rtt > PREFLIGHT_FAIR_PING_MS {
                PreflightCheck::warn(
                    PreflightCheckKind::RelayLatency,
                    format!(
                        "High latency via {endpoint}: RTT {effective_rtt} ms (estimated lockstep delay ~{est_delay} ms)."
                    ),
                    Some("Use wired Ethernet or a geographically closer relay to reduce input delay.".to_owned()),
                )
            } else if effective_rtt > PREFLIGHT_GOOD_PING_MS {
                PreflightCheck::warn(
                    PreflightCheckKind::RelayLatency,
                    format!(
                        "Fair latency via {endpoint}: RTT {effective_rtt} ms (estimated lockstep delay ~{est_delay} ms)."
                    ),
                    None,
                )
            } else {
                PreflightCheck::pass(
                    PreflightCheckKind::RelayLatency,
                    format!(
                        "Relay {endpoint} reachable: RTT {effective_rtt} ms (estimated lockstep delay ~{est_delay} ms)."
                    ),
                )
            }
        }
    };
    checks.push(relay_check);

    InvitePreflightReport {
        invite_code: input.invite_code.clone(),
        relay_url: input.relay_url.clone(),
        rom_bytes_transmitted: false,
        host_save_disclosure,
        checks,
    }
}

/// Convert any [`IdentityMismatch`] from `fn64_net::admission::AdmissionGate`
/// into a failing [`PreflightCheck`] with ONE concrete actionable remedy.
pub fn preflight_from_admission_mismatch(mismatch: &IdentityMismatch) -> PreflightCheck {
    let summary = mismatch.to_string();
    match mismatch.field {
        IdentityField::WireProtocol | IdentityField::SimulationProtocol | IdentityField::Fingerprint => {
            PreflightCheck::fail(
                PreflightCheckKind::BuildProtocol,
                summary,
                "Update all room members to the same fn64 build and simulation protocol version.",
            )
        }
        IdentityField::Rom => PreflightCheck::fail(
            PreflightCheckKind::LocalRom,
            summary,
            "Ensure every seated player has the exact same normalized ROM revision (SHA-256); fn64 never sends ROM bytes.",
        ),
        IdentityField::TvType | IdentityField::SaveType | IdentityField::SimulationSettings => {
            PreflightCheck::fail(
                PreflightCheckKind::SimulationSettings,
                summary,
                "Align TV standard, save type, and simulation settings (such as Controller Pak) with the host before starting.",
            )
        }
        IdentityField::Ports | IdentityField::PortOwnership | IdentityField::Role => {
            PreflightCheck::fail(
                PreflightCheckKind::PortAvailability,
                summary,
                "Reassign controller seats (P1–P4) in the lobby so each player owns a distinct seat before starting.",
            )
        }
        IdentityField::Session | IdentityField::InputDelay | IdentityField::Capacity => {
            PreflightCheck::fail(
                PreflightCheckKind::RelayLatency,
                summary,
                "Re-join the room via a fresh invite link so all members share the current match plan.",
            )
        }
    }
}

/// Parse an invite code or room link (`fn64://room/CODE?key=...&relay=...`) and
/// resolve the effective relay URL against `default_relay_url`.
pub fn parse_invite_target(raw: &str, default_relay_url: &str) -> Result<(Invite, String), String> {
    let invite = Invite::parse(raw)
        .ok_or_else(|| "That is not a valid room code or fn64://room/ invite link.".to_owned())?;
    let relay = invite
        .relay_url
        .clone()
        .unwrap_or_else(|| default_relay_url.to_owned());
    Ok((invite, relay))
}

/// A room view with every sentence the UI borrows already written.
pub struct RoomScreen {
    view: Arc<RoomView>,
    start_block: Option<String>,
    notice: Option<Notice>,
}

enum Notice {
    Desync(String),
    RunnerGone { title: String, detail: String },
    Refused(String),
}

impl RoomScreen {
    pub fn new(view: Arc<RoomView>) -> Self {
        Self {
            start_block: view.start_block.as_ref().map(|block| view.explain(block)),
            notice: view.outcome.as_ref().map(|outcome| notice(&view, outcome)),
            view,
        }
    }

    pub fn members(&self) -> Vec<RoomMember<'_>> {
        self.view
            .members
            .iter()
            .map(|member| RoomMember {
                id: member.id.0,
                name: &member.name,
                seat: member.seat.map(u8::from),
                game: match member.rom {
                    RomStatus::Checking => MemberGame::Checking,
                    RomStatus::HasGame => MemberGame::Ready,
                    RomStatus::DifferentVersion => MemberGame::DifferentVersion,
                    RomStatus::MissingGame => MemberGame::Missing,
                },
                ping_ms: member.ping_ms,
                me: member.id == self.view.me,
                host: member.id == fn64_net::room::MemberId::HOST,
            })
            .collect()
    }

    /// `members` comes from [`Self::members`].
    pub fn info<'a>(&'a self, members: &'a [RoomMember<'a>]) -> RoomInfo<'a> {
        RoomInfo {
            code: &self.view.code,
            is_host: self.view.is_host(),
            game: self.view.game.as_ref().map(|game| game.title.as_str()),
            members,
            phase: match self.view.phase {
                MatchPhase::Lobby => RoomPhase::Lobby,
                MatchPhase::Preparing => RoomPhase::Preparing,
                MatchPhase::Playing => RoomPhase::Playing,
                MatchPhase::OthersPlaying => RoomPhase::OthersPlaying,
            },
            start_block: self.start_block.as_deref(),
            link: self.view.link.map(|link| LinkQuality {
                delay_ms: link.delay_ms,
                ping_ms: link.ping_ms,
            }),
            notice: self.notice.as_ref().map(|notice| match notice {
                Notice::Desync(detail) => RoomNotice::Desync { detail },
                Notice::RunnerGone { title, detail } => RoomNotice::RunnerGone { title, detail },
                Notice::Refused(detail) => RoomNotice::Refused { detail },
            }),
        }
    }

    pub fn chat(&self) -> Vec<ChatLine<'_>> {
        self.view
            .chat
            .iter()
            .map(|line| ChatLine {
                author: line.author.as_deref().unwrap_or(""),
                text: &line.text,
            })
            .collect()
    }

    pub fn ports(&self) -> [CouchPort<'_>; 4] {
        Seat::ALL.map(|seat| {
            self.view
                .seated(seat)
                .map_or_else(CouchPort::default, |member| CouchPort {
                    occupant: if member.id == self.view.me {
                        PortOccupant::Local
                    } else {
                        PortOccupant::Remote
                    },
                    name: &member.name,
                    ready: member.rom == RomStatus::HasGame,
                    speaking: false,
                    ping_ms: member.ping_ms,
                })
        })
    }
}

fn notice(view: &RoomView, outcome: &MatchOutcome) -> Notice {
    match outcome {
        MatchOutcome::Refused(block) => Notice::Refused(view.explain(block)),
        MatchOutcome::Desync { poll, odd } => {
            let who = odd
                .as_ref()
                .map_or_else(|| "The games".to_owned(), |name| format!("{name}'s game"));
            Notice::Desync(format!(
                "{who} differed at input {poll}, so the match stopped. Everyone is still in \
                 the room."
            ))
        }
        MatchOutcome::RunnerGone {
            name,
            mine,
            seat,
            reason,
        } => {
            let whose = if *mine {
                "Your game".to_owned()
            } else {
                format!("{name}'s game")
            };
            let title = match reason {
                GoneReason::Closed => format!("{whose} closed"),
                GoneReason::Crashed => format!("{whose} stopped unexpectedly"),
                GoneReason::DidNotStart => format!("{whose} did not start"),
                GoneReason::LeftRoom => format!("{name} left the match"),
            };
            let detail = match (view.phase, seat) {
                (MatchPhase::Lobby, _) => "The match is over.".to_owned(),
                (_, Some(seat)) => format!("{seat} is idle until the next match."),
                (_, None) => "The match goes on.".to_owned(),
            };
            Notice::RunnerGone { title, detail }
        }
    }
}

/// `None` for commands that are not about the room itself.
pub fn room_command(command: &CouchCommand) -> Option<RoomCommand> {
    let seat = |port: &Option<u8>| port.and_then(Seat::from_number);
    Some(match command {
        CouchCommand::SendChat(text) => RoomCommand::Chat(ChatText::new(text)?),
        CouchCommand::SetPlayerName(name) => RoomCommand::SetName(MemberName::new(name)?),
        CouchCommand::RequestSeat { seat: port } => RoomCommand::RequestSeat(seat(port)),
        CouchCommand::AssignSeat { member, seat: port } => RoomCommand::AssignSeat {
            member: fn64_net::room::MemberId(*member),
            seat: seat(port),
        },
        CouchCommand::StartMatch => RoomCommand::StartMatch,
        CouchCommand::EndMatch => RoomCommand::EndMatch,
        CouchCommand::LeaveRoom => RoomCommand::LeaveRoom,
        _ => return None,
    })
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use fn64_net::room::{ChatEntry, MemberId, MemberView, RoomStatus, StartBlock};

    pub fn sample_view() -> RoomView {
        let member = |id: u8, name: &str, rom| MemberView {
            id: MemberId(id),
            name: name.into(),
            seat: Seat::from_number(id + 1),
            rom,
            ping_ms: (id > 0).then_some(40),
            playing: true,
        };
        RoomView {
            status: RoomStatus::Open,
            code: "ABC234".into(),
            invite: "fn64://room/ABC234".into(),
            members: vec![
                member(0, "Avery", RomStatus::HasGame),
                member(1, "Blake", RomStatus::MissingGame),
            ],
            chat: vec![
                ChatEntry {
                    author: Some("Blake".into()),
                    text: "hi".into(),
                },
                ChatEntry {
                    author: None,
                    text: "Blake joined.".into(),
                },
            ],
            start_block: Some(StartBlock::MissingGame {
                member: MemberId(1),
            }),
            ..RoomView::default()
        }
    }

    #[test]
    fn the_screen_names_the_member_who_blocks_the_start() {
        let screen = RoomScreen::new(Arc::new(sample_view()));
        let members = screen.members();
        let info = screen.info(&members);
        assert_eq!(info.start_block, Some("Blake does not have this game."));
        assert_eq!(info.members[1].game, MemberGame::Missing);
        assert!(info.members[0].me && info.members[0].host);
        let ports = screen.ports();
        assert_eq!(ports[0].occupant, PortOccupant::Local);
        assert_eq!(ports[1].occupant, PortOccupant::Remote);
        assert_eq!(ports[2].occupant, PortOccupant::Empty);
        assert_eq!(screen.chat()[1].author, "");
    }

    #[test]
    fn a_lost_runner_and_a_desync_each_say_what_happens_next() {
        let shown = |phase, outcome| {
            let screen = RoomScreen::new(Arc::new(RoomView {
                phase,
                outcome: Some(outcome),
                ..sample_view()
            }));
            match screen.info(&[]).notice.unwrap() {
                RoomNotice::RunnerGone { title, detail } => format!("{title}: {detail}"),
                RoomNotice::Desync { detail } | RoomNotice::Refused { detail } => detail.into(),
            }
        };
        let gone = |mine| MatchOutcome::RunnerGone {
            name: "Blake".into(),
            mine,
            seat: Seat::from_number(2),
            reason: GoneReason::Crashed,
        };
        assert_eq!(
            shown(MatchPhase::Playing, gone(false)),
            "Blake's game stopped unexpectedly: P2 is idle until the next match."
        );
        assert_eq!(
            shown(MatchPhase::Lobby, gone(true)),
            "Your game stopped unexpectedly: The match is over."
        );
        let desync = MatchOutcome::Desync {
            poll: 812,
            odd: Some("Blake".into()),
        };
        assert_eq!(
            shown(MatchPhase::Lobby, desync),
            "Blake's game differed at input 812, so the match stopped. Everyone is still in the room."
        );
    }

    #[test]
    fn room_commands_pass_and_others_stay_with_the_host() {
        assert_eq!(
            room_command(&CouchCommand::RequestSeat { seat: Some(3) }),
            Some(RoomCommand::RequestSeat(Seat::from_number(3)))
        );
        assert_eq!(room_command(&CouchCommand::SendChat("  ".into())), None);
        assert_eq!(room_command(&CouchCommand::CopyRoomLink), None);
        assert_eq!(room_command(&CouchCommand::OpenRomDialog), None);
    }

    #[test]
    fn f9_invite_preflight_two_and_four_seat_mismatches_remedies_and_admission_gate() {
        use fn64_net::admission::{AdmissionGate, PeerId};
        use fn64_net::room::{GameTitle, Hex};
        use fn64_runtime::multiplayer::wire::{HandshakeConfig, PortOwnership};
        use fn64_runtime::{ControllerPort, ControllerPortSet, InputDelay, NetplaySessionId};
        use std::num::NonZeroU16;

        let sha_ok = [0x11; 32];
        let sha_bad = [0x22; 32];
        let settings_ok = SimulationPolicyDigest::from_bytes([0x33; 32]);
        let settings_bad = SimulationPolicyDigest::from_bytes([0x44; 32]);
        let fp_ok = local_semantic_fingerprint(sha_ok, TvType::Ntsc, SaveTypeMode::Eeprom4k, settings_ok);
        let fp_bad = local_semantic_fingerprint(sha_bad, TvType::Ntsc, SaveTypeMode::Eeprom4k, settings_ok);

        let game_ref = GameRef {
            rom_sha256: Hex(sha_ok),
            title: GameTitle::new("Synthetic Arena").unwrap(),
            game_code: Hex(*b"TSYN"),
        };

        // 1. Clean 2-seat invite preflight passes all 6 checks, never transmits ROM bytes,
        //    and explicitly discloses host-save isolation before joining.
        let (invite, relay_url) = parse_invite_target(
            "fn64://room/ABC234?key=secret&relay=ws://127.0.0.1:8787",
            "ws://127.0.0.1:9999",
        )
        .unwrap();
        assert_eq!(invite.code, "ABC234");
        assert_eq!(relay_url, "ws://127.0.0.1:8787");

        let clean_2p = InvitePreflightInput {
            invite_code: invite.code.clone(),
            relay_url: relay_url.clone(),
            requires_join_key: invite.join_key.is_some(),
            build: BuildCompatInput {
                local_fingerprint: Some(fp_ok),
                expected_fingerprint: Some(fp_ok),
                ..BuildCompatInput::default()
            },
            rom: LocalRomPreflight::from_status(&game_ref, RomStatus::HasGame),
            settings: SimulationSettingsPreflight {
                local_digest: settings_ok,
                expected_digest: Some(settings_ok),
                local_tv_type: TvType::Ntsc,
                expected_tv_type: Some(TvType::Ntsc),
                local_save_type: SaveTypeMode::Eeprom4k,
                expected_save_type: Some(SaveTypeMode::Eeprom4k),
                local_patch_active: false,
                local_memory_rules_active: false,
            },
            ports: PortAvailabilityPreflight {
                seat_capacity: 2,
                occupied_seats: 1,
                join_as_spectator: false,
                local_gamepads: 1,
                lost_seats: Vec::new(),
            },
            host_save: HostSavePolicyPreflight {
                is_host: false,
                host_uses_controller_pak: true,
                blocker: None,
            },
            relay: RelayLatencyPreflight::Reachable {
                endpoint: "127.0.0.1:8787".to_owned(),
                relay_rtt_ms: 28,
                slowest_peer_ping_ms: Some(42),
            },
        };
        let report_2p = evaluate_invite_preflight(&clean_2p);
        assert!(report_2p.ready_to_join());
        assert_eq!(report_2p.failed_count(), 0);
        assert_eq!(report_2p.warning_count(), 0);
        assert!(!report_2p.rom_bytes_transmitted);
        assert!(report_2p
            .host_save_disclosure
            .contains("your own saves are never read or modified"));
        assert!(report_2p
            .host_save_disclosure
            .contains("Controller Pak"));

        // 2. 4-seat simultaneous mismatch matrix: build mismatch, wrong ROM revision,
        //    mismatched simulation settings, full 4 seats, host-save lock blocker,
        //    and relay outage -> EVERY failed check has ONE non-empty concrete remedy.
        let broken_4p = InvitePreflightInput {
            invite_code: "XYZ789".to_owned(),
            relay_url: "ws://127.0.0.1:1".to_owned(),
            requires_join_key: false,
            build: BuildCompatInput {
                local_sim_protocol: SIMULATION_PROTOCOL_VERSION,
                expected_sim_protocol: SIMULATION_PROTOCOL_VERSION + 1,
                local_fingerprint: Some(fp_ok),
                expected_fingerprint: Some(fp_bad),
                ..BuildCompatInput::default()
            },
            rom: LocalRomPreflight::from_status(&game_ref, RomStatus::DifferentVersion),
            settings: SimulationSettingsPreflight {
                local_digest: settings_bad,
                expected_digest: Some(settings_ok),
                ..clean_2p.settings.clone()
            },
            ports: PortAvailabilityPreflight {
                seat_capacity: 4,
                occupied_seats: 4,
                join_as_spectator: false,
                local_gamepads: 0,
                lost_seats: Vec::new(),
            },
            host_save: HostSavePolicyPreflight {
                is_host: true,
                host_uses_controller_pak: false,
                blocker: Some("save in use by another window".to_owned()),
            },
            relay: RelayLatencyPreflight::Unreachable {
                endpoint: "127.0.0.1:1".to_owned(),
                error: "connection refused".to_owned(),
            },
        };
        let report_4p = evaluate_invite_preflight(&broken_4p);
        assert!(!report_4p.ready_to_join());
        assert_eq!(report_4p.failed_count(), 6);
        assert!(!report_4p.rom_bytes_transmitted);
        for kind in [
            PreflightCheckKind::BuildProtocol,
            PreflightCheckKind::LocalRom,
            PreflightCheckKind::SimulationSettings,
            PreflightCheckKind::PortAvailability,
            PreflightCheckKind::HostSavePolicy,
            PreflightCheckKind::RelayLatency,
        ] {
            let check = report_4p.check(kind).expect("check present");
            assert_eq!(check.status, PreflightStatus::Fail, "{kind:?}");
            let remedy = check
                .remedy
                .as_deref()
                .expect("every failed check provides one concrete remedy");
            assert!(!remedy.trim().is_empty(), "{kind:?}");
        }
        assert!(report_4p
            .check(PreflightCheckKind::LocalRom)
            .unwrap()
            .remedy
            .as_deref()
            .unwrap()
            .contains("never transfers ROM"));
        assert!(report_4p
            .check(PreflightCheckKind::PortAvailability)
            .unwrap()
            .remedy
            .as_deref()
            .unwrap()
            .contains("4 seats"));

        // 3. Seat loss in a 4-seat room + offline patch/memory-rules blockers.
        let seat_loss_4p = InvitePreflightInput {
            ports: PortAvailabilityPreflight {
                seat_capacity: 4,
                occupied_seats: 3,
                join_as_spectator: false,
                local_gamepads: 1,
                lost_seats: vec![3],
            },
            settings: SimulationSettingsPreflight {
                local_patch_active: true,
                ..clean_2p.settings.clone()
            },
            ..clean_2p.clone()
        };
        let seat_loss_report = evaluate_invite_preflight(&seat_loss_4p);
        let port_warn = seat_loss_report
            .check(PreflightCheckKind::PortAvailability)
            .unwrap();
        assert_eq!(port_warn.status, PreflightStatus::Warning);
        assert!(port_warn.summary.contains("P3 dropped"));
        assert!(port_warn.summary.contains("idle until the next match"));
        let patch_fail = seat_loss_report
            .check(PreflightCheckKind::SimulationSettings)
            .unwrap();
        assert_eq!(patch_fail.status, PreflightStatus::Fail);
        assert!(patch_fail.remedy.as_deref().unwrap().contains("--patch"));

        // 4. Real 2-seat and 4-seat AdmissionGate mismatch -> actionable preflight check.
        let make_offer = |rom_sha256: [u8; 32],
                          sim_settings: SimulationPolicyDigest,
                          ports: ControllerPortSet,
                          guest_ports: ControllerPortSet| {
            let fp = local_semantic_fingerprint(
                rom_sha256,
                TvType::Ntsc,
                SaveTypeMode::Eeprom4k,
                sim_settings,
            );
            HandshakeConfig {
                session: NetplaySessionId::from_bytes([0x55; 16]),
                protocol_version: NETPLAY_PROTOCOL_VERSION,
                rom_sha256,
                runtime_build: fp,
                tv_type: TvType::Ntsc,
                ports,
                ownership: PortOwnership {
                    host: ControllerPortSet::from_ports([ControllerPort::PORT_1]),
                    guest: guest_ports,
                },
                input_delay: InputDelay::new(2),
                capacity: NonZeroU16::new(8).unwrap(),
                simulation_policy: sim_settings,
            }
        };
        let two_ports =
            ControllerPortSet::from_ports([ControllerPort::PORT_1, ControllerPort::PORT_2]);
        let two_guest = ControllerPortSet::from_ports([ControllerPort::PORT_2]);
        let mut gate_2p = AdmissionGate::new(2);
        gate_2p
            .offer(PeerId(0), make_offer(sha_ok, settings_ok, two_ports, two_guest))
            .unwrap();
        let rom_mismatch = gate_2p
            .offer(
                PeerId(1),
                make_offer(sha_bad, settings_ok, two_ports, two_guest),
            )
            .unwrap_err();
        let mapped_rom = preflight_from_admission_mismatch(&rom_mismatch);
        assert_eq!(mapped_rom.kind, PreflightCheckKind::LocalRom);
        assert_eq!(mapped_rom.status, PreflightStatus::Fail);
        assert!(mapped_rom.remedy.as_deref().unwrap().contains("SHA-256"));

        let four_ports = ControllerPortSet::from_ports([
            ControllerPort::PORT_1,
            ControllerPort::PORT_2,
            ControllerPort::PORT_3,
            ControllerPort::PORT_4,
        ]);
        let four_guest = ControllerPortSet::from_ports([
            ControllerPort::PORT_2,
            ControllerPort::PORT_3,
            ControllerPort::PORT_4,
        ]);
        let mut gate_4p = AdmissionGate::new(4);
        for peer in 0..3 {
            gate_4p
                .offer(
                    PeerId(peer),
                    make_offer(sha_ok, settings_ok, four_ports, four_guest),
                )
                .unwrap();
        }
        let settings_mismatch = gate_4p
            .offer(
                PeerId(3),
                make_offer(sha_ok, settings_bad, four_ports, four_guest),
            )
            .unwrap_err();
        let mapped_settings = preflight_from_admission_mismatch(&settings_mismatch);
        assert_eq!(mapped_settings.kind, PreflightCheckKind::SimulationSettings);
        assert_eq!(mapped_settings.status, PreflightStatus::Fail);
        assert!(mapped_settings
            .remedy
            .as_deref()
            .unwrap()
            .contains("Controller Pak"));
    }
}

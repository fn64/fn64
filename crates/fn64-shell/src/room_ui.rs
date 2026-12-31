//! Shows a [`RoomView`] through `fn64-ui`'s Couch types, and turns the
//! player's Couch commands into room commands. The home window and the in-game
//! drawer share both directions.

use std::sync::Arc;

#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
use fn64_net::admission::IdentityMismatch;
use fn64_net::admission::IdentityField;
#[cfg(test)]
use fn64_net::fingerprint::SemanticIdentity;
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
use fn64_net::fingerprint::{SaveTypeMode, SIMULATION_PROTOCOL_VERSION};
use fn64_net::room::{
    ChatText, GoneReason, MatchOutcome, MatchPhase, MemberId, MemberName, RomStatus, RoomCommand,
    RoomView, Seat, StartBlock, VoiceCommand, VoiceMode,
};
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
use fn64_net::room::{
    classify_lobby_rooms, fetch_public_rooms, match_rooms_to_library, GameRef, Invite,
    LibraryMatchStatus, LobbyError, LobbyFilter, LobbyListing, PublicListingMeta, RoomTarget,
};
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
use fn64_runtime::multiplayer::wire::{SimulationPolicyDigest, NETPLAY_PROTOCOL_VERSION};
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
use fn64_runtime::TvType;
use fn64_ui::couch::{
    ChatLine, CouchCommand, CouchPort, LinkQuality, MemberGame, PortOccupant, RoomInfo, RoomMember,
    RoomNotice, RoomPhase, VoiceModeChoice, VoicePeerUi, VoiceState,
};

/// Round trips a delay-based lockstep match hides well, and barely.
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
pub const PREFLIGHT_GOOD_PING_MS: u32 = 90;
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
pub const PREFLIGHT_FAIR_PING_MS: u32 = 180;

#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
use fn64_ui::couch::PreflightCheckKind;

/// Outcome of one pre-join check.
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreflightStatus {
    Pass,
    /// Requires remote host/room state not carried in the invite link; verified on lobby connect.
    Pending,
    Warning,
    Fail,
}

/// One structured check row inside [`InvitePreflightReport`].
/// Invariant: every `PreflightStatus::Fail` carries `remedy: Some(non_empty)`.
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreflightCheck {
    pub kind: PreflightCheckKind,
    pub status: PreflightStatus,
    pub summary: String,
    /// Exactly one concrete actionable remedy when `status == PreflightStatus::Fail`
    /// (and optional guidance when `status == PreflightStatus::Warning` or `Pending`).
    pub remedy: Option<String>,
}

#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
impl PreflightCheck {
    pub fn pass(kind: PreflightCheckKind, summary: impl Into<String>) -> Self {
        Self {
            kind,
            status: PreflightStatus::Pass,
            summary: summary.into(),
            remedy: None,
        }
    }

    pub fn pending(
        kind: PreflightCheckKind,
        summary: impl Into<String>,
        remedy: Option<String>,
    ) -> Self {
        Self {
            kind,
            status: PreflightStatus::Pending,
            summary: summary.into(),
            remedy,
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

/// Build and protocol snapshot for local vs optional remote peer expectations.
/// When remote expectations are `None` (pre-connect from a bare invite link),
/// preflight reports `Pending` instead of fabricating a match.
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildCompatInput {
    pub local_wire_protocol: u16,
    pub expected_wire_protocol: Option<u16>,
    pub local_sim_protocol: u16,
    pub expected_sim_protocol: Option<u16>,
    pub local_fingerprint: Option<[u8; 32]>,
    pub expected_fingerprint: Option<[u8; 32]>,
}

#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
impl Default for BuildCompatInput {
    fn default() -> Self {
        Self {
            local_wire_protocol: NETPLAY_PROTOCOL_VERSION,
            expected_wire_protocol: None,
            local_sim_protocol: SIMULATION_PROTOCOL_VERSION,
            expected_sim_protocol: None,
            local_fingerprint: None,
            expected_fingerprint: None,
        }
    }
}

/// Local ROM match result for invite preflight. Never contains or sends ROM bytes.
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalRomPreflight {
    /// The invite link carries no game identity yet; matched by SHA-256 on lobby connect.
    PendingHostSelection,
    /// Exact normalized SHA-256 match found locally.
    Matched { title: String },
    /// Same cartridge family found locally, but normalized SHA-256 differs.
    DifferentVersion { title: String },
    /// No matching ROM found in the local library.
    Missing { title: String },
}

#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
impl LocalRomPreflight {
    pub fn from_status(game: &GameRef, status: RomStatus) -> Self {
        let title = game.title.as_str().to_owned();
        match status {
            RomStatus::HasGame => Self::Matched { title },
            RomStatus::DifferentVersion => Self::DifferentVersion { title },
            RomStatus::MissingGame => Self::Missing { title },
            RomStatus::Checking => Self::PendingHostSelection,
        }
    }
}

/// Simulation settings digest and offline-modifier status for invite preflight.
///
/// Offline soft patches (`--patch` / `fn64.toml patch`) and memory rules
/// (`--memory-rules` / `fn64.toml memory-rules`) are stripped automatically by
/// `room_games::runner_args`, so they surface as a non-blocking disclosure
/// warning rather than falsely blocking room entry.
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SimulationSettingsPreflight {
    pub local_digest: Option<SimulationPolicyDigest>,
    pub expected_digest: Option<SimulationPolicyDigest>,
    pub local_tv_type: Option<TvType>,
    pub expected_tv_type: Option<TvType>,
    pub local_save_type: Option<SaveTypeMode>,
    pub expected_save_type: Option<SaveTypeMode>,
    pub local_patch_active: bool,
    pub local_memory_rules_active: bool,
}

/// Seat/port capacity and seat-loss visibility for 2-seat and 4-seat rooms.
/// When `seat_capacity` or `occupied_seats` is `None` (pre-connect before
/// talking to the relay), reports `Pending` rather than fabricating open seats.
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PortAvailabilityPreflight {
    /// Maximum playable seats in this room (typically 2 or 4) once connected.
    pub seat_capacity: Option<u8>,
    /// Seats currently occupied by existing room members once connected.
    pub occupied_seats: Option<u8>,
    /// Whether the player intends to watch as a spectator if all seats are full.
    pub join_as_spectator: bool,
    /// Physical gamepads currently detected (excluding keyboard P1 fallback).
    pub local_gamepads: u8,
    /// Seats lost/dropped in the current or previous match (become idle until next match).
    pub lost_seats: Vec<u8>,
}

/// Host save policy disclosure checked before entering a room.
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostSavePolicyPreflight {
    pub is_host: bool,
    pub host_uses_controller_pak: bool,
    /// Non-empty if the host's save is locked by another window or has an unsupported size.
    pub blocker: Option<String>,
}

/// Relay endpoint reachability and peer RTT status.
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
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
    /// Invite specifies a custom relay host different from the user's configured
    /// relay; syntax was validated locally and no network probe is issued before
    /// the user explicitly confirms joining.
    UnconfirmedCustomRelay {
        endpoint: String,
    },
}

/// Complete input for pre-join invite preflight evaluation.
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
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
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvitePreflightReport {
    pub invite_code: String,
    pub relay_url: String,
    /// Always `false`: fn64 netplay preflight verifies SHA-256 locally and never sends ROM bytes.
    pub rom_bytes_transmitted: bool,
    pub host_save_disclosure: String,
    pub checks: Vec<PreflightCheck>,
}

#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
impl InvitePreflightReport {
    pub fn ready_to_join(&self) -> bool {
        self.checks
            .iter()
            .all(|check| check.status != PreflightStatus::Fail)
    }

    #[cfg(test)]
    pub fn failed_count(&self) -> usize {
        self.checks
            .iter()
            .filter(|check| check.status == PreflightStatus::Fail)
            .count()
    }

    #[cfg(test)]
    pub fn warning_count(&self) -> usize {
        self.checks
            .iter()
            .filter(|check| check.status == PreflightStatus::Warning)
            .count()
    }

    #[cfg(test)]
    pub fn check(&self, kind: PreflightCheckKind) -> Option<&PreflightCheck> {
        self.checks.iter().find(|check| check.kind == kind)
    }
}

/// Build a local [`SemanticIdentity`] fingerprint for preflight comparison.
#[cfg(test)]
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
/// Pure and deterministic: checks that require remote host/room state not
/// present in the invite link honestly report [`PreflightStatus::Pending`].
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
pub fn evaluate_invite_preflight(input: &InvitePreflightInput) -> InvitePreflightReport {
    let mut checks = Vec::with_capacity(6);

    // 1. Build & protocol compatibility.
    let build = &input.build;
    let version_differs = build
        .expected_wire_protocol
        .is_some_and(|v| v != build.local_wire_protocol)
        || build
            .expected_sim_protocol
            .is_some_and(|v| v != build.local_sim_protocol);
    let fingerprints = build.local_fingerprint.zip(build.expected_fingerprint);
    let build_check = if version_differs {
        PreflightCheck::fail(
            PreflightCheckKind::BuildProtocol,
            "Your version of fn64 isn’t compatible with this room.",
            "Make sure everyone has the same version of fn64.",
        )
    } else if fingerprints.is_some_and(|(local, host)| local != host) {
        PreflightCheck::fail(
            PreflightCheckKind::BuildProtocol,
            "Your game setup differs from the host’s.",
            "Check your version of fn64, game edition and game settings with the host.",
        )
    } else if fingerprints.is_some()
        || build.expected_wire_protocol.is_some()
        || build.expected_sim_protocol.is_some()
    {
        PreflightCheck::pass(
            PreflightCheckKind::BuildProtocol,
            "Compatible with the host.",
        )
    } else {
        PreflightCheck::pending(
            PreflightCheckKind::BuildProtocol,
            "We’ll check your version when you join.",
            None,
        )
    };
    checks.push(build_check);

    // 2. Local ROM identity match (never transmits ROM bytes).
    let rom_check = match &input.rom {
        LocalRomPreflight::PendingHostSelection => PreflightCheck::pending(
            PreflightCheckKind::LocalRom,
            "We’ll check your copy when you join.",
            None,
        ),
        LocalRomPreflight::Matched { title, .. } => PreflightCheck::pass(
            PreflightCheckKind::LocalRom,
            format!("Your copy of {title} matches the host’s."),
        ),
        LocalRomPreflight::DifferentVersion { .. } | LocalRomPreflight::Missing { .. } => {
            let guidance = rom_mismatch_guidance(&input.rom)
                .expect("mismatch or missing game always yields guidance");
            PreflightCheck::fail(
                PreflightCheckKind::LocalRom,
                guidance.headline,
                guidance.explanation,
            )
        }
    };
    checks.push(rom_check);

    // 3. Simulation settings digest & offline-modifier disclosure.
    let settings = &input.settings;
    let digests = settings.local_digest.zip(settings.expected_digest);
    let kind = PreflightCheckKind::SimulationSettings;
    let settings_check = if settings
        .local_tv_type
        .zip(settings.expected_tv_type)
        .is_some_and(|(a, b)| a != b)
    {
        PreflightCheck::fail(
            kind,
            "Your game uses a different TV standard.",
            "Use the same regional edition as the host.",
        )
    } else if settings
        .local_save_type
        .zip(settings.expected_save_type)
        .is_some_and(|(a, b)| a != b)
    {
        PreflightCheck::fail(
            kind,
            "Your save format differs from the host’s.",
            "Reset the game’s save format to its default.",
        )
    } else if digests.is_some_and(|(a, b)| a != b) {
        PreflightCheck::fail(
            kind,
            "Your game settings differ from the host’s.",
            "Match the host’s game settings, including the Controller Pak selection.",
        )
    } else if settings.local_patch_active || settings.local_memory_rules_active {
        let changes = match (
            settings.local_patch_active,
            settings.local_memory_rules_active,
        ) {
            (true, true) => "patches and memory rules",
            (true, false) => "patches",
            _ => "memory rules",
        };
        PreflightCheck::warn(
            kind,
            format!("Offline {changes} turn off automatically for online play."),
            None,
        )
    } else if digests.is_some() {
        PreflightCheck::pass(kind, "Your settings match the host’s.")
    } else {
        PreflightCheck::pending(kind, "We’ll check game settings before the match.", None)
    };
    checks.push(settings_check);

    // 4. Port availability & seat-loss policy (2-seat and 4-seat rooms).
    let port_check = match (input.ports.seat_capacity, input.ports.occupied_seats) {
        (Some(raw_cap), Some(raw_occ)) => {
            let cap = raw_cap.clamp(1, 4);
            let occupied = raw_occ.min(cap);
            let open = cap.saturating_sub(occupied);
            if cap < 2 {
                PreflightCheck::fail(
                    PreflightCheckKind::PortAvailability,
                    format!("Room seat capacity ({cap}) is below the 2-player minimum."),
                    "Configure at least 2 playable seats (up to 4) before starting a match.",
                )
            } else if open == 0 && !input.ports.join_as_spectator {
                PreflightCheck::fail(
                    PreflightCheckKind::PortAvailability,
                    format!("All {cap} seats are taken."),
                    format!("Ask the host to free one of the {cap} seats or join as a spectator."),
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
                        "{seats} dropped out and will be idle until the next match. {open} of {cap} seats open."
                    ),
                    Some(
                        "Wait for the next match or ask the host to reassign seats before restarting."
                            .to_owned(),
                    ),
                )
            } else if input.ports.local_gamepads == 0 {
                PreflightCheck::warn(
                    PreflightCheckKind::PortAvailability,
                    format!("{open} of {cap} seats open. You can play with the keyboard."),
                    Some(
                        "Connect a controller now if you prefer gamepad input over keyboard."
                            .to_owned(),
                    ),
                )
            } else {
                PreflightCheck::pass(
                    PreflightCheckKind::PortAvailability,
                    format!("{open} of {cap} seats open. Controller ready."),
                )
            }
        }
        _ => PreflightCheck::pending(
            PreflightCheckKind::PortAvailability,
            if input.ports.local_gamepads == 0 {
                "No controller connected. You can play with the keyboard."
            } else {
                "Controller ready. We’ll check for open seats when you join."
            },
            (input.ports.local_gamepads == 0)
                .then(|| "Connect a controller if you prefer.".to_owned()),
        ),
    };
    checks.push(port_check);

    // 5. Host-save policy disclosure.
    let shared = if input.host_save.host_uses_controller_pak {
        "game save and P1 Controller Pak"
    } else {
        "game save"
    };
    let host_save_disclosure = if input.host_save.is_host {
        format!("Players share your {shared} for this match. You keep the progress.")
    } else {
        format!(
            "You’ll use a temporary copy of the host’s {shared}. Your own saves stay untouched."
        )
    };
    let save_check = if input.host_save.blocker.is_some() {
        PreflightCheck::fail(
            PreflightCheckKind::HostSavePolicy,
            "The host’s save isn’t available.",
            "Ask the host to close other windows using this save and check the save file.",
        )
    } else {
        PreflightCheck::pass(
            PreflightCheckKind::HostSavePolicy,
            host_save_disclosure.clone(),
        )
    };
    checks.push(save_check);

    // 6. Relay reachability & peer latency status.
    let kind = PreflightCheckKind::RelayLatency;
    let relay_check = match &input.relay {
        RelayLatencyPreflight::UnconfirmedCustomRelay { .. } => PreflightCheck::warn(
            kind,
            "This invite uses a custom relay.",
            Some("Only connect if you trust its operator.".into()),
        ),
        RelayLatencyPreflight::InvalidUrl { .. } => PreflightCheck::fail(
            kind,
            "The relay address is invalid.",
            "Check Custom Relay or ask for a new invite.",
        ),
        RelayLatencyPreflight::Unreachable { .. } => PreflightCheck::fail(
            kind,
            "Can’t reach the room server.",
            "Check your connection and try again.",
        ),
        RelayLatencyPreflight::Reachable {
            relay_rtt_ms,
            slowest_peer_ping_ms,
            ..
        } => {
            let ping = slowest_peer_ping_ms.unwrap_or(*relay_rtt_ms);
            if ping > PREFLIGHT_FAIR_PING_MS {
                PreflightCheck::warn(
                    kind,
                    format!("Slow ({ping} ms). You may notice input delay."),
                    Some("Try a wired connection or a closer server.".into()),
                )
            } else if ping > PREFLIGHT_GOOD_PING_MS {
                PreflightCheck::warn(kind, format!("Fair ({ping} ms)."), None)
            } else {
                PreflightCheck::pass(kind, format!("Good ({ping} ms)."))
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

/// One concrete actionable remedy for any admission [`IdentityField`] mismatch.
pub const fn remedy_for_identity_field(field: IdentityField) -> &'static str {
    match field {
        IdentityField::WireProtocol
        | IdentityField::SimulationProtocol
        | IdentityField::Fingerprint => {
            "Make sure everyone uses the same version of fn64."
        }
        IdentityField::Rom => {
            "Use the same edition of the game as the host. Each player needs their own copy."
        }
        IdentityField::TvType | IdentityField::SaveType | IdentityField::SimulationSettings => {
            "Match the host’s game region, save format and Controller Pak settings."
        }
        IdentityField::Ports | IdentityField::PortOwnership | IdentityField::Role => {
            "Reassign controller seats (P1–P4) in the lobby so each player owns a distinct seat before starting."
        }
        IdentityField::Session | IdentityField::InputDelay | IdentityField::Capacity => {
            "Ask the host for a new invite and rejoin the room."
        }
    }
}

/// Convert any [`IdentityMismatch`] from `fn64_net::admission::AdmissionGate`
/// into a failing [`PreflightCheck`] with ONE concrete actionable remedy.
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
pub fn preflight_from_admission_mismatch(mismatch: &IdentityMismatch) -> PreflightCheck {
    let kind = match mismatch.field {
        IdentityField::WireProtocol
        | IdentityField::SimulationProtocol
        | IdentityField::Fingerprint => PreflightCheckKind::BuildProtocol,
        IdentityField::Rom => PreflightCheckKind::LocalRom,
        IdentityField::TvType | IdentityField::SaveType | IdentityField::SimulationSettings => {
            PreflightCheckKind::SimulationSettings
        }
        IdentityField::Ports | IdentityField::PortOwnership | IdentityField::Role => {
            PreflightCheckKind::PortAvailability
        }
        IdentityField::Session | IdentityField::InputDelay | IdentityField::Capacity => {
            PreflightCheckKind::RelayLatency
        }
    };
    PreflightCheck::fail(
        kind,
        "Your setup doesn’t match this room.",
        remedy_for_identity_field(mismatch.field),
    )
}

/// Build an honest live preflight report from an open [`RoomView`] (using real
/// member ROM status, seat occupancy, seat-loss outcome, and admission-mismatch
/// remedies).
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
pub fn preflight_from_room_view(
    view: &RoomView,
    relay_url: &str,
    local_gamepads: u8,
) -> InvitePreflightReport {
    let me = view.member(view.me);
    let rom = match (&view.game, me.map(|m| m.rom)) {
        (Some(game), Some(status)) => LocalRomPreflight::from_status(game, status),
        _ => LocalRomPreflight::PendingHostSelection,
    };
    let occupied = view.members.iter().filter(|m| m.seat.is_some()).count().min(4) as u8;
    let lost_seats = match &view.outcome {
        Some(MatchOutcome::RunnerGone {
            seat: Some(seat), ..
        }) => vec![u8::from(*seat)],
        _ => Vec::new(),
    };
    let slowest_peer_ping_ms = view
        .members
        .iter()
        .filter_map(|m| m.ping_ms)
        .max()
        .or_else(|| view.link.map(|l| l.ping_ms));
    let mut report = evaluate_invite_preflight(&InvitePreflightInput {
        invite_code: view.code.clone(),
        relay_url: relay_url.to_owned(),
        requires_join_key: view.invite.contains("key="),
        build: BuildCompatInput {
            expected_wire_protocol: Some(NETPLAY_PROTOCOL_VERSION),
            expected_sim_protocol: Some(SIMULATION_PROTOCOL_VERSION),
            ..BuildCompatInput::default()
        },
        rom,
        settings: SimulationSettingsPreflight::default(),
        ports: PortAvailabilityPreflight {
            seat_capacity: Some(4),
            occupied_seats: Some(occupied),
            join_as_spectator: me.is_some_and(|m| m.seat.is_none()),
            local_gamepads,
            lost_seats,
        },
        host_save: HostSavePolicyPreflight {
            is_host: view.is_host(),
            host_uses_controller_pak: false,
            blocker: None,
        },
        relay: RelayLatencyPreflight::Reachable {
            endpoint: relay_url.to_owned(),
            relay_rtt_ms: slowest_peer_ping_ms.unwrap_or(0),
            slowest_peer_ping_ms,
        },
    });
    if let Some(MatchOutcome::Refused(StartBlock::Mismatch {
        field,
        expected,
        found,
        ..
    })) = &view.outcome
    {
        let mismatch = IdentityMismatch {
            field: *field,
            expected: expected.clone(),
            found: found.clone(),
        };
        let mapped = preflight_from_admission_mismatch(&mismatch);
        if let Some(slot) = report.checks.iter_mut().find(|c| c.kind == mapped.kind) {
            *slot = mapped;
        }
    }
    report
}

/// Plain-English guidance surfaced in the Join Modal whenever a local ROM is
/// missing or does not match the room host's normalized SHA-256 revision.
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RomMismatchGuidance {
    pub headline: String,
    pub explanation: String,
}

/// Produce plain-English guidance for missing or mismatched ROMs during invite
/// preflight; returns `None` when the ROM matches or is still pending connect.
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
pub fn rom_mismatch_guidance(rom: &LocalRomPreflight) -> Option<RomMismatchGuidance> {
    match rom {
        LocalRomPreflight::PendingHostSelection | LocalRomPreflight::Matched { .. } => None,
        LocalRomPreflight::DifferentVersion { title, .. } => Some(RomMismatchGuidance {
            headline: format!("Different edition of {title}"),
            explanation:
                "Choose the same region and revision as the host. fn64 never transfers game files."
                    .into(),
        }),
        LocalRomPreflight::Missing { title, .. } => Some(RomMismatchGuidance {
            headline: format!("{title} is missing from your library."),
            explanation:
                "Add your own matching .z64, .n64, .v64 or single-game ZIP. fn64 never transfers game files."
                    .into(),
        }),
    }
}

/// Structured result of parsing a CLI argument, pasted link, or OS `fn64://join/...`
/// deep link before opening the Join Online Room modal.
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedInviteHandoff {
    pub invite: Invite,
    pub relay_url: String,
    pub relay_host: Option<String>,
    pub is_custom_relay: bool,
    pub requires_custom_relay_confirmation: bool,
    pub canonical_link: String,
}

/// Format a privacy-preserving shareable link (`#key=` fragment only, never `?key=`).
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
pub fn shareable_invite_link(invite: &Invite) -> String {
    invite.link()
}

/// Parse an invite code or room link (`https://fn64.app/join/...`,
/// `fn64://join/...`, legacy `fn64://room/...`, or bare 6-char code) and
/// resolve the effective relay URL against `default_relay_url`.
#[cfg(test)]
pub fn parse_invite_target(raw: &str, default_relay_url: &str) -> Result<(Invite, String), String> {
    let handoff = parse_cli_or_deep_link_invite(raw, default_relay_url)?;
    Ok((handoff.invite, handoff.relay_url))
}

/// Parse a CLI `--room-invite` argument, pasted chat text, or OS `fn64://join/...`
/// deep link through the hardened [`Invite::parse`] validator, returning relay
/// trust metadata (`is_custom_relay` / `requires_custom_relay_confirmation`)
/// and a fragment-only canonical link.
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
pub fn parse_cli_or_deep_link_invite(
    raw: &str,
    default_relay_url: &str,
) -> Result<ParsedInviteHandoff, String> {
    if raw.len() > fn64_net::room::Invite::parse_limit_bytes() {
        return Err("This invite is too long. Ask for a new link or use the room code.".to_owned());
    }
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("https://fn64.app/join/") || lower.starts_with("fn64://join/") {
        // Inspect only the query substring before `#` so fragment links like
        // `fn64://join/K7M4P2#relay=...&key=9f2a` remain valid.
        let before_frag = lower.split('#').next().unwrap_or(&lower);
        if let Some((_, query)) = before_frag.split_once('?') {
            let has_query_key = query.split('&').any(|pair| {
                pair.split_once('=').is_some_and(|(k, _)| k == "key") || pair == "key"
            });
            if has_query_key {
                return Err(
                    "This link exposes a private key. Ask the host to copy a new invite."
                        .to_owned(),
                );
            }
        }
    }
    let invite = Invite::parse(raw).ok_or_else(|| {
        "Enter a six-character room code or paste an fn64 invite link.".to_owned()
    })?;
    let relay_url = invite
        .relay_url
        .clone()
        .unwrap_or_else(|| default_relay_url.to_owned());
    let validated_relay = Invite::validate_relay_url(&relay_url).ok_or_else(|| {
        "Relay URL must use wss:// (or ws:// strictly on localhost / 127.0.0.1 / [::1]) without embedded credentials."
            .to_owned()
    })?;
    let is_custom_relay = invite.is_custom_relay_against(default_relay_url);
    let relay_host = Invite::extract_relay_host(&validated_relay);
    let canonical_link = shareable_invite_link(&invite);
    Ok(ParsedInviteHandoff {
        invite,
        relay_url: validated_relay,
        relay_host,
        is_custom_relay,
        requires_custom_relay_confirmation: is_custom_relay,
        canonical_link,
    })
}

/// Local-only mapping from a player's indexed normalized ROM SHA-256 to its
/// local library display title. Never transmitted to the relay.
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalLibraryGame {
    pub rom_sha256: [u8; 32],
    pub title: String,
}

/// UI-ready public lobby row resolved strictly against the player's local ROM
/// library by exact `rom_sha256` match.
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicLobbyEntry {
    pub listing: LobbyListing,
    /// Display title resolved locally from the player's own ROM library (never from the relay).
    pub local_title: String,
    /// Code-only public [`Invite`] ready for `RoomTarget::Join`.
    pub invite: Invite,
    pub seats_label: String,
    pub status: LibraryMatchStatus,
}

#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
impl PublicLobbyEntry {
    pub fn item(&self) -> fn64_ui::couch::OpenRoomItem<'_> {
        let status = match self.status {
            LibraryMatchStatus::ReadyToJoin => fn64_ui::couch::OpenRoomStatus::Joinable,
            LibraryMatchStatus::ProtocolMismatch { .. } => {
                fn64_ui::couch::OpenRoomStatus::WrongVersion
            }
            LibraryMatchStatus::MissingRom => fn64_ui::couch::OpenRoomStatus::RomRequired,
            LibraryMatchStatus::InMatch => fn64_ui::couch::OpenRoomStatus::InMatch,
            LibraryMatchStatus::RoomFull => fn64_ui::couch::OpenRoomStatus::Full,
        };
        fn64_ui::couch::OpenRoomItem {
            code: &self.invite.code,
            game_title: &self.local_title,
            host_name: &self.listing.host_name,
            seated_count: self.listing.seats_filled,
            max_seats: self.listing.seats_max,
            ping_ms: None,
            region: (!self.listing.region.is_empty()).then_some(&self.listing.region),
            library_match: self.status == LibraryMatchStatus::ReadyToJoin,
            rom_sha256: &self.listing.rom_sha256,
            voice_enabled: self.listing.voice_enabled,
            cheats_enabled: self.listing.cheats_enabled,
            in_match: self.listing.in_match,
            status,
            custom_cover: None,
        }
    }
}

/// Extract indexed `(rom_sha256, title)` entries from the local ROM shelf for
/// hash-only public lobby matching.
#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
#[allow(dead_code)]
pub fn local_library_games_from_shelf(
    shelf: &[crate::rom_shelf::ShelfRom],
) -> Vec<LocalLibraryGame> {
    shelf
        .iter()
        .filter(|rom| rom.available)
        .filter_map(|rom| {
            let hex = rom.canonical_sha256.as_deref()?;
            let sha = fn64_net::parse_hex::<32>(hex)?;
            Some(LocalLibraryGame {
                rom_sha256: sha,
                title: rom.title.clone(),
            })
        })
        .collect()
}

/// Default host target: strictly private (`private: true`, unlisted in `LOBBY`).
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
#[allow(dead_code)]
pub fn private_room_target() -> RoomTarget {
    RoomTarget::Create {
        private: true,
        public_listing: None,
    }
}

/// Explicit host opt-in target for a hash-only public room listed in `LOBBY`.
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
#[allow(dead_code)]
pub fn public_room_target(
    rom_sha256: Option<[u8; 32]>,
    region: &str,
    seats_max: u8,
    cold_aot_ready: bool,
) -> RoomTarget {
    RoomTarget::Create {
        private: false,
        public_listing: Some(
            PublicListingMeta::new(rom_sha256)
                .with_region(region)
                .with_seats_max(seats_max)
                .with_cold_aot_ready(cold_aot_ready)
                .with_voice_enabled(true),
        ),
    }
}

/// Match raw hash-only `LobbyListing`s from the relay against the player's
/// local library and protocol version, resolving local titles strictly on-device.
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
#[allow(dead_code)]
pub fn resolve_public_lobby_entries(
    listings: &[LobbyListing],
    local_games: &[LocalLibraryGame],
    relay_url: &str,
    protocol_version: u16,
) -> Vec<PublicLobbyEntry> {
    let hashes: Vec<[u8; 32]> = local_games.iter().map(|g| g.rom_sha256).collect();
    let matched = match_rooms_to_library(listings, hashes, protocol_version);
    matched
        .into_iter()
        .filter_map(|listing| {
            let sha = listing.rom_sha256_bytes()?;
            let local = local_games.iter().find(|g| g.rom_sha256 == sha)?;
            let invite = listing.invite(Some(relay_url.to_owned()))?;
            let seats_label = format!("{}/{}", listing.seats_filled, listing.seats_max);
            Some(PublicLobbyEntry {
                local_title: local.title.clone(),
                invite,
                seats_label,
                status: LibraryMatchStatus::ReadyToJoin,
                listing,
            })
        })
        .collect()
}

/// Classify ALL public lobby listings against the player's local library
/// without discarding unmatched/in-match rooms, resolving local titles strictly
/// on-device (falling back to `Unknown ROM (SHA ...xxxx)` when missing).
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
#[allow(dead_code)]
pub fn resolve_all_public_lobby_entries(
    listings: &[LobbyListing],
    local_games: &[LocalLibraryGame],
    relay_url: &str,
    protocol_version: u16,
) -> Vec<PublicLobbyEntry> {
    let hashes: Vec<[u8; 32]> = local_games.iter().map(|g| g.rom_sha256).collect();
    classify_lobby_rooms(listings, hashes, protocol_version)
        .into_iter()
        .filter_map(|(listing, status)| {
            let invite = listing.invite(Some(relay_url.to_owned()))?;
            let local_title = listing
                .rom_sha256_bytes()
                .and_then(|sha| local_games.iter().find(|g| g.rom_sha256 == sha))
                .map(|g| g.title.clone())
                .unwrap_or_else(|| {
                    let suffix = listing
                        .rom_sha256
                        .get(listing.rom_sha256.len().saturating_sub(4)..)
                        .unwrap_or("????");
                    format!("Unknown ROM (SHA ...{suffix})")
                });
            let seats_label = format!("{}/{}", listing.seats_filled, listing.seats_max);
            Some(PublicLobbyEntry {
                local_title,
                invite,
                seats_label,
                status,
                listing,
            })
        })
        .collect()
}

/// Fetch all public rooms from `relay_url`, classify them locally by ROM hash
/// and protocol version, and measure the single-hop relay RTT in milliseconds.
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
#[allow(dead_code)]
pub fn fetch_all_public_rooms_with_rtt(
    relay_url: &str,
    local_games: &[LocalLibraryGame],
    region: Option<String>,
) -> Result<(Vec<PublicLobbyEntry>, u32), LobbyError> {
    let filter = LobbyFilter {
        region,
        ..LobbyFilter::default()
    };
    let start = std::time::Instant::now();
    let listings = fetch_public_rooms(relay_url, &filter)?;
    let rtt_ms = start.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
    let entries = resolve_all_public_lobby_entries(
        &listings,
        local_games,
        relay_url,
        SIMULATION_PROTOCOL_VERSION,
    );
    Ok((entries, rtt_ms.max(1)))
}

/// Fetch open rooms from `relay_url` filtered to this build's simulation
/// protocol and resolve only rooms matching the player's local ROM library.
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
#[allow(dead_code)]
pub fn fetch_matching_public_rooms(
    relay_url: &str,
    local_games: &[LocalLibraryGame],
    region: Option<String>,
) -> Result<Vec<PublicLobbyEntry>, LobbyError> {
    let filter = LobbyFilter {
        protocol_version: Some(SIMULATION_PROTOCOL_VERSION),
        region,
        ..LobbyFilter::default()
    };
    let listings = fetch_public_rooms(relay_url, &filter)?;
    Ok(resolve_public_lobby_entries(
        &listings,
        local_games,
        relay_url,
        SIMULATION_PROTOCOL_VERSION,
    ))
}

/// A room view with every sentence the UI borrows already written.
pub struct RoomScreen {
    view: Arc<RoomView>,
    start_block: Option<String>,
    stall_text: Option<String>,
    game_cover_hash: String,
    notice: Option<Notice>,
    voice_peers: Vec<VoicePeerUi>,
    policy_error: Option<String>,
}

enum Notice {
    Desync(String),
    RunnerGone { title: String, detail: String },
    Refused(String),
}

impl RoomScreen {
    pub fn new(view: Arc<RoomView>) -> Self {
        let voice_peers = view
            .members
            .iter()
            .map(|member| {
                let peer = view.voice.peer(member.id);
                VoicePeerUi {
                    member_id: member.id.0,
                    speaking: view.is_speaking(member.id),
                    level_pct: if member.id == view.me {
                        view.voice.local_level_pct
                    } else {
                        peer.level_pct
                    },
                    muted: peer.muted,
                    volume_pct: peer.volume_pct,
                }
            })
            .collect();
        Self {
            start_block: view
                .start_block
                .as_ref()
                .map(|block| explain_start_block(&view, block)),
            stall_text: view.explain_stall(),
            game_cover_hash: view
                .game
                .as_ref()
                .map(|g| fn64_net::hex(&g.rom_sha256.0))
                .unwrap_or_default(),
            notice: view.outcome.as_ref().map(|outcome| notice(&view, outcome)),
            policy_error: view
                .review_policy
                .and_then(|_| view.cheats.synced())
                .and_then(|cheats| crate::memory_rules::verify_host_cheats(cheats).err()),
            voice_peers,
            view,
        }
    }

    pub fn voice_muted(&self) -> bool {
        self.view.voice.muted
    }

    pub fn voice_deafened(&self) -> bool {
        self.view.voice.deafened
    }

    pub fn input_devices(&self) -> Vec<&str> {
        self.view
            .voice
            .input_devices
            .iter()
            .map(String::as_str)
            .collect()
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
                chat_muted: member.chat_muted,
                ready: member.ready,
                region: None,
            })
            .collect()
    }

    /// `members` comes from [`Self::members`] and `input_devices` from
    /// [`Self::input_devices`].
    pub fn info<'a>(
        &'a self,
        members: &'a [RoomMember<'a>],
        input_devices: &'a [&'a str],
    ) -> RoomInfo<'a> {
        let voice = VoiceState {
            mode: match self.view.voice.mode {
                VoiceMode::Muted => VoiceModeChoice::Muted,
                VoiceMode::PushToTalk => VoiceModeChoice::PushToTalk,
                VoiceMode::OpenMic => VoiceModeChoice::OpenMic,
            },
            muted: self.view.voice.muted,
            deafened: self.view.voice.deafened,
            ptt_active: self.view.voice.ptt_active,
            local_speaking: self.view.voice.local_speaking,
            local_level_pct: self.view.voice.local_level_pct,
            input_device: self.view.voice.input_device.as_deref(),
            input_devices,
            status: self.view.voice.status.as_deref(),
            peers: &self.voice_peers,
        };
        RoomInfo {
            cheat_labels: self.view.cheats.synced().map_or(&[], |c| c.labels()),
            host_cheats: None,
            review_policy: self.view.review_policy.map(|b| b.0),
            policy_error: self.policy_error.as_deref(),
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
            voice: Some(voice),
            stall_text: self.stall_text.as_deref(),
            game_cover_hash: &self.game_cover_hash,
            game_custom_cover: None,
        }
    }

    pub fn chat(&self) -> Vec<ChatLine<'_>> {
        self.view
            .chat
            .iter()
            .map(|line| ChatLine {
                author: line.author.as_deref().unwrap_or(""),
                text: &line.text,
                seat: line.seat.map(u8::from),
                received_at_unix_secs: line.received_at_unix_secs,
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
                    speaking: self.view.is_speaking(member.id),
                    ping_ms: member.ping_ms,
                })
        })
    }
}

fn explain_start_block(view: &RoomView, block: &StartBlock) -> String {
    match block {
        StartBlock::Mismatch { field, .. } => remedy_for_identity_field(*field).to_owned(),
        _ => view.explain(block),
    }
}

fn notice(view: &RoomView, outcome: &MatchOutcome) -> Notice {
    match outcome {
        MatchOutcome::Refused(block) => Notice::Refused(explain_start_block(view, block)),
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
                GoneReason::Kicked => format!("{name} was removed by the host"),
                GoneReason::Stalled => format!("{name} timed out (connection stalled)"),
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
        CouchCommand::SetReady(ready) => RoomCommand::SetReady(*ready),
        CouchCommand::AssignSeat { member, seat: port } => RoomCommand::AssignSeat {
            member: fn64_net::room::MemberId(*member),
            seat: seat(port),
        },
        CouchCommand::StartMatch => RoomCommand::StartMatch,
        CouchCommand::EndMatch => RoomCommand::EndMatch,
        CouchCommand::LeaveRoom => RoomCommand::LeaveRoom,
        CouchCommand::SetMuted(muted) => RoomCommand::Voice(VoiceCommand::SetMuted(*muted)),
        CouchCommand::SetDeafened(deafened) => {
            RoomCommand::Voice(VoiceCommand::SetDeafened(*deafened))
        }
        CouchCommand::SetPushToTalk(held) => {
            RoomCommand::Voice(VoiceCommand::SetPushToTalk(*held))
        }
        CouchCommand::SetVoiceMode(mode) => RoomCommand::Voice(VoiceCommand::SetMode(match mode {
            VoiceModeChoice::Muted => VoiceMode::Muted,
            VoiceModeChoice::PushToTalk => VoiceMode::PushToTalk,
            VoiceModeChoice::OpenMic => VoiceMode::OpenMic,
        })),
        CouchCommand::SetPeerChatMuted { member, muted } => RoomCommand::SetPeerChatMuted {
            member: MemberId(*member),
            muted: *muted,
        },
        CouchCommand::KickPeer { member } => RoomCommand::KickPeer {
            member: MemberId(*member),
        },
        CouchCommand::BanPeer { member } => RoomCommand::BanPeer {
            member: MemberId(*member),
        },
        CouchCommand::SetPeerVoiceMuted { member, muted } => {
            RoomCommand::Voice(VoiceCommand::SetPeerMuted {
                member: MemberId(*member),
                muted: *muted,
            })
        }
        CouchCommand::SetPeerVoiceVolumePercent { member, volume_pct } => {
            RoomCommand::Voice(VoiceCommand::SetPeerVolumePercent {
                member: MemberId(*member),
                volume_pct: *volume_pct,
            })
        }
        CouchCommand::SetVoiceInputDevice(device) => {
            RoomCommand::Voice(VoiceCommand::SetInputDevice(device.clone()))
        }
        CouchCommand::RefreshVoiceInputDevices => {
            RoomCommand::Voice(VoiceCommand::RefreshInputDevices)
        }
        _ => return None,
    })
}

/// Log protocol mismatch or relay reachability failures from an invite
/// preflight report without ever logging invite codes, URLs, or secrets.
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
#[allow(dead_code)]
pub fn log_preflight_failures(report: &InvitePreflightReport) {
    for check in &report.checks {
        if check.status != PreflightStatus::Fail {
            continue;
        }
        let kind = match check.kind {
            PreflightCheckKind::BuildProtocol => "protocol_mismatch",
            PreflightCheckKind::RelayLatency => "relay_unreachable",
            PreflightCheckKind::LocalRom => "rom_mismatch",
            PreflightCheckKind::SimulationSettings => "settings_mismatch",
            PreflightCheckKind::PortAvailability => "room_full",
            PreflightCheckKind::HostSavePolicy => "save_policy",
        };
        crate::runtime_log::warn(
            "multiplayer",
            format!("room_preflight_failed kind={kind} summary={}", check.summary),
        );
    }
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
            chat_muted: false,
            stalled: false,
            ready: false,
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
                    seat: Seat::from_number(2),
                    received_at_unix_secs: 1_700_000_000,
                },
                ChatEntry {
                    author: None,
                    text: "Blake joined.".into(),
                    seat: None,
                    received_at_unix_secs: 1_700_000_000,
                },
            ],
            start_block: Some(StartBlock::MissingGame {
                member: MemberId(1),
            }),
            ..RoomView::default()
        }
    }

    #[test]
    fn host_moderation_round_trips_authoritative_mute_and_forwards_peer_ids() {
        let mut view = sample_view();
        view.members[1].chat_muted = true;
        let screen = RoomScreen::new(Arc::new(view));
        let members = screen.members();
        assert!(!members[0].chat_muted);
        assert!(members[1].chat_muted);

        let member = MemberId(17);
        for muted in [false, true] {
            assert_eq!(
                room_command(&CouchCommand::SetPeerChatMuted { member: 17, muted }),
                Some(RoomCommand::SetPeerChatMuted { member, muted })
            );
        }
        assert_eq!(
            room_command(&CouchCommand::KickPeer { member: 17 }),
            Some(RoomCommand::KickPeer { member })
        );
        assert_eq!(
            room_command(&CouchCommand::BanPeer { member: 17 }),
            Some(RoomCommand::BanPeer { member })
        );
    }

    #[test]
    fn the_screen_names_the_member_who_blocks_the_start() {
        let screen = RoomScreen::new(Arc::new(sample_view()));
        let members = screen.members();
        let input_devices = screen.input_devices();
        let info = screen.info(&members, &input_devices);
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
            match screen.info(&[], &[]).notice.unwrap() {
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
                expected_wire_protocol: Some(NETPLAY_PROTOCOL_VERSION),
                expected_sim_protocol: Some(SIMULATION_PROTOCOL_VERSION),
                local_fingerprint: Some(fp_ok),
                expected_fingerprint: Some(fp_ok),
                ..BuildCompatInput::default()
            },
            rom: LocalRomPreflight::from_status(&game_ref, RomStatus::HasGame),
            settings: SimulationSettingsPreflight {
                local_digest: Some(settings_ok),
                expected_digest: Some(settings_ok),
                local_tv_type: Some(TvType::Ntsc),
                expected_tv_type: Some(TvType::Ntsc),
                local_save_type: Some(SaveTypeMode::Eeprom4k),
                expected_save_type: Some(SaveTypeMode::Eeprom4k),
                local_patch_active: false,
                local_memory_rules_active: false,
            },
            ports: PortAvailabilityPreflight {
                seat_capacity: Some(2),
                occupied_seats: Some(1),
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
            .contains("Your own saves stay untouched"));
        assert!(report_2p.host_save_disclosure.contains("Controller Pak"));

        for (relay, status) in [
            (
                RelayLatencyPreflight::InvalidUrl {
                    raw: "private-address".into(),
                    error: "internal-error".into(),
                },
                PreflightStatus::Fail,
            ),
            (
                RelayLatencyPreflight::UnconfirmedCustomRelay {
                    endpoint: "private-address".into(),
                },
                PreflightStatus::Warning,
            ),
        ] {
            let report = evaluate_invite_preflight(&InvitePreflightInput {
                relay,
                ..clean_2p.clone()
            });
            let check = report.check(PreflightCheckKind::RelayLatency).unwrap();
            assert_eq!(check.status, status);
            let hint = check.remedy.as_deref().expect("explain the next step");
            for text in [check.summary.as_str(), hint] {
                assert!(!text.contains("private-address"));
                assert!(!text.contains("internal-error"));
            }
        }

        let mut custom = clean_2p.clone();
        custom.relay = RelayLatencyPreflight::UnconfirmedCustomRelay {
            endpoint: "example.invalid".into(),
        };
        let report = evaluate_invite_preflight(&custom);
        let relay = report.check(PreflightCheckKind::RelayLatency).unwrap();
        assert_eq!(relay.kind.label(), "Connection");
        assert_eq!(relay.status, PreflightStatus::Warning);
        custom.relay = RelayLatencyPreflight::InvalidUrl {
            raw: "invalid".into(),
            error: "missing scheme".into(),
        };
        assert!(!evaluate_invite_preflight(&custom).ready_to_join());

        // 2. 4-seat simultaneous mismatch matrix: build mismatch, wrong ROM revision,
        //    mismatched simulation settings, full 4 seats, host-save lock blocker,
        //    and relay outage -> EVERY failed check has ONE non-empty concrete remedy.
        let broken_4p = InvitePreflightInput {
            invite_code: "XYZ789".to_owned(),
            relay_url: "ws://127.0.0.1:1".to_owned(),
            requires_join_key: false,
            build: BuildCompatInput {
                local_sim_protocol: SIMULATION_PROTOCOL_VERSION,
                expected_sim_protocol: Some(SIMULATION_PROTOCOL_VERSION + 1),
                local_fingerprint: Some(fp_ok),
                expected_fingerprint: Some(fp_bad),
                ..BuildCompatInput::default()
            },
            rom: LocalRomPreflight::from_status(&game_ref, RomStatus::DifferentVersion),
            settings: SimulationSettingsPreflight {
                local_digest: Some(settings_bad),
                expected_digest: Some(settings_ok),
                ..clean_2p.settings.clone()
            },
            ports: PortAvailabilityPreflight {
                seat_capacity: Some(4),
                occupied_seats: Some(4),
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
            .contains("never transfers game files"));
        assert!(report_4p
            .check(PreflightCheckKind::PortAvailability)
            .unwrap()
            .remedy
            .as_deref()
            .unwrap()
            .contains("4 seats"));

        // 3. Seat loss in a 4-seat room + non-blocking disclosure for configured
        //    offline patch/memory-rules (runner_args strips them automatically).
        let seat_loss_4p = InvitePreflightInput {
            ports: PortAvailabilityPreflight {
                seat_capacity: Some(4),
                occupied_seats: Some(3),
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
        assert!(seat_loss_report.ready_to_join());
        let port_warn = seat_loss_report
            .check(PreflightCheckKind::PortAvailability)
            .unwrap();
        assert_eq!(port_warn.status, PreflightStatus::Warning);
        assert!(port_warn.summary.contains("P3 dropped"));
        assert!(port_warn.summary.contains("idle until the next match"));
        let patch_warn = seat_loss_report
            .check(PreflightCheckKind::SimulationSettings)
            .unwrap();
        assert_eq!(patch_warn.status, PreflightStatus::Warning);
        assert!(patch_warn.summary.contains("patches"));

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
        assert!(mapped_rom
            .remedy
            .as_deref()
            .unwrap()
            .contains("same edition"));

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

    #[test]
    fn f9_b2_preconnect_preflight_is_honest_pending_allows_toml_modifiers_and_reports_zero_gamepads() {
        // 1. Pre-connect preflight from a bare invite link (no remote build/game/
        //    settings/seat metadata yet) must NEVER fabricate PASSes for remote
        //    checks, must surface keyboard fallback when 0 physical gamepads are
        //    present, and must NOT falsely block joining when fn64.toml configures
        //    offline patch or memory-rules (runner_args strips both automatically).
        let preconnect = InvitePreflightInput {
            invite_code: "ABC234".to_owned(),
            relay_url: "ws://127.0.0.1:8787".to_owned(),
            requires_join_key: false,
            build: BuildCompatInput::default(),
            rom: LocalRomPreflight::PendingHostSelection,
            settings: SimulationSettingsPreflight {
                local_patch_active: true,
                local_memory_rules_active: true,
                ..SimulationSettingsPreflight::default()
            },
            ports: PortAvailabilityPreflight {
                local_gamepads: 0,
                ..PortAvailabilityPreflight::default()
            },
            host_save: HostSavePolicyPreflight::default(),
            relay: RelayLatencyPreflight::Reachable {
                endpoint: "127.0.0.1:8787".to_owned(),
                relay_rtt_ms: 14,
                slowest_peer_ping_ms: None,
            },
        };
        let report = evaluate_invite_preflight(&preconnect);
        assert!(
            report.ready_to_join(),
            "fn64.toml patch/memory-rules must NOT falsely lock out Join Room Now"
        );
        assert_eq!(report.failed_count(), 0);
        assert_eq!(
            report
                .check(PreflightCheckKind::BuildProtocol)
                .unwrap()
                .status,
            PreflightStatus::Pending
        );
        assert_eq!(
            report.check(PreflightCheckKind::LocalRom).unwrap().status,
            PreflightStatus::Pending
        );
        let settings = report
            .check(PreflightCheckKind::SimulationSettings)
            .unwrap();
        assert_eq!(settings.status, PreflightStatus::Warning);
        assert!(settings.summary.contains("patches"));
        assert!(settings.summary.contains("memory rules"));
        let ports = report.check(PreflightCheckKind::PortAvailability).unwrap();
        assert_eq!(ports.status, PreflightStatus::Pending);
        assert!(ports.summary.contains("No controller connected"));
        assert!(ports
            .remedy
            .as_deref()
            .unwrap()
            .contains("Connect a controller"));

        // Without local patch/memory-rules, pre-connect settings is also honest Pending.
        let clean_preconnect = InvitePreflightInput {
            settings: SimulationSettingsPreflight::default(),
            ..preconnect
        };
        let clean_report = evaluate_invite_preflight(&clean_preconnect);
        assert!(clean_report.ready_to_join());
        assert_eq!(
            clean_report
                .check(PreflightCheckKind::SimulationSettings)
                .unwrap()
                .status,
            PreflightStatus::Pending
        );

        // 2. Live RoomView with admission mismatch wires remedy into both RoomNotice
        //    and `preflight_from_room_view`.
        let mut view = sample_view();
        view.outcome = Some(MatchOutcome::Refused(StartBlock::Mismatch {
            member: MemberId(1),
            field: IdentityField::Rom,
            expected: "peer 1 has aaaa".into(),
            found: "peer 2 has bbbb".into(),
        }));
        let screen = RoomScreen::new(Arc::new(view.clone()));
        let Some(RoomNotice::Refused { detail }) = screen.info(&[], &[]).notice else {
            panic!("expected Refused notice");
        };
        assert!(!detail.contains("aaaa"));
        assert!(detail.contains("same edition"));
        let live_report = preflight_from_room_view(&view, "ws://127.0.0.1:8787", 0);
        assert!(!live_report.ready_to_join());
        let rom_fail = live_report.check(PreflightCheckKind::LocalRom).unwrap();
        assert_eq!(rom_fail.status, PreflightStatus::Fail);
        assert!(rom_fail.remedy.as_deref().unwrap().contains("same edition"));
    }

    #[test]
    fn public_lobby_room_ui_hooks_default_private_and_resolve_titles_locally() {
        assert!(matches!(
            private_room_target(),
            RoomTarget::Create {
                private: true,
                public_listing: None
            }
        ));

        let owned_sha = [0x55u8; 32];
        let missing_sha = [0xaa; 32];
        assert!(matches!(
            public_room_target(Some(owned_sha), "US-EAST", 4, true),
            RoomTarget::Create {
                private: false,
                public_listing: Some(ref meta)
            } if meta.rom_sha256 == Some(owned_sha) && meta.region == "US-EAST" && meta.cold_aot_ready
        ));

        let local_games = vec![LocalLibraryGame {
            rom_sha256: owned_sha,
            title: "Local Homebrew Title".to_owned(),
        }];
        let listings = vec![
            LobbyListing {
                room_code: "PUB234".to_owned(),
                rom_sha256: fn64_net::hex(&owned_sha),
                protocol_version: SIMULATION_PROTOCOL_VERSION,
                room_protocol_version: fn64_net::room::ROOM_PROTOCOL_VERSION,
                region: "US-EAST".to_owned(),
                seats_filled: 1,
                seats_max: 4,
                cold_aot_ready: true,
                voice_enabled: false,
                cheats_enabled: false,
                in_match: false,
                host_name: "Host".to_owned(),
                created_at_ms: 1_700_000_000_000,
                updated_at_ms: 1_700_000_001_000,
            },
            LobbyListing {
                room_code: "MNT234".to_owned(),
                rom_sha256: fn64_net::hex(&missing_sha),
                protocol_version: SIMULATION_PROTOCOL_VERSION,
                room_protocol_version: fn64_net::room::ROOM_PROTOCOL_VERSION,
                region: "EU-WEST".to_owned(),
                seats_filled: 1,
                seats_max: 4,
                cold_aot_ready: false,
                voice_enabled: false,
                cheats_enabled: false,
                in_match: false,
                host_name: "Other".to_owned(),
                created_at_ms: 1_700_000_000_000,
                updated_at_ms: 1_700_000_001_000,
            },
            LobbyListing {
                room_code: "VER234".to_owned(),
                rom_sha256: fn64_net::hex(&owned_sha),
                protocol_version: SIMULATION_PROTOCOL_VERSION - 1,
                room_protocol_version: fn64_net::room::ROOM_PROTOCOL_VERSION,
                region: "US-EAST".to_owned(),
                seats_filled: 1,
                seats_max: 4,
                cold_aot_ready: false,
                voice_enabled: false,
                cheats_enabled: false,
                in_match: false,
                host_name: "OldBuild".to_owned(),
                created_at_ms: 1_700_000_000_000,
                updated_at_ms: 1_700_000_001_000,
            },
            LobbyListing {
                room_code: "MAT234".to_owned(),
                rom_sha256: fn64_net::hex(&owned_sha),
                protocol_version: SIMULATION_PROTOCOL_VERSION,
                room_protocol_version: fn64_net::room::ROOM_PROTOCOL_VERSION,
                region: "US-EAST".to_owned(),
                seats_filled: 2,
                seats_max: 4,
                cold_aot_ready: true,
                voice_enabled: true,
                cheats_enabled: true,
                in_match: true,
                host_name: "InMatchHost".to_owned(),
                created_at_ms: 1_700_000_000_000,
                updated_at_ms: 1_700_000_001_000,
            },
        ];

        let resolved = resolve_public_lobby_entries(
            &listings,
            &local_games,
            "wss://relay.fn64.app",
            SIMULATION_PROTOCOL_VERSION,
        );
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].listing.room_code, "PUB234");
        assert_eq!(resolved[0].local_title, "Local Homebrew Title");
        assert_eq!(resolved[0].seats_label, "1/4");
        assert_eq!(resolved[0].invite.code, "PUB234");
        let item = resolved[0].item();
        assert_eq!(item.status, fn64_ui::couch::OpenRoomStatus::Joinable);

        // resolve_all_public_lobby_entries keeps unmatched/wrong-version/in-match rooms for the direct lobby browser.
        let all = resolve_all_public_lobby_entries(
            &listings,
            &local_games,
            "wss://relay.fn64.app",
            SIMULATION_PROTOCOL_VERSION,
        );
        assert_eq!(all.len(), 4);
        assert_eq!(all[0].item().status, fn64_ui::couch::OpenRoomStatus::Joinable);
        assert_eq!(all[1].item().status, fn64_ui::couch::OpenRoomStatus::RomRequired);
        assert!(all[1].local_title.starts_with("Unknown ROM (SHA ..."));
        assert_eq!(all[2].item().status, fn64_ui::couch::OpenRoomStatus::WrongVersion);
        assert_eq!(all[3].item().status, fn64_ui::couch::OpenRoomStatus::InMatch);
        assert!(all[3].item().cheats_enabled);

        // Room Protocol v5 SetReady maps cleanly to RoomCommand::SetReady.
        assert_eq!(
            room_command(&CouchCommand::SetReady(true)),
            Some(RoomCommand::SetReady(true))
        );
        assert_eq!(
            room_command(&CouchCommand::SetReady(false)),
            Some(RoomCommand::SetReady(false))
        );
        assert_eq!(item.code, "PUB234");
        assert_eq!(item.game_title, resolved[0].local_title);
        assert!(item.library_match);
        assert_eq!(resolved[0].invite.join_key, None);
        assert_eq!(
            resolved[0].invite.relay_url.as_deref(),
            Some("wss://relay.fn64.app")
        );
    }

    #[test]
    fn voice_state_projects_speaking_indicators_and_commands_map_cleanly() {
        use fn64_net::room::{VoiceCommand, VoiceMode, VoicePeerView};

        let mut view = sample_view();
        view.voice.mode = VoiceMode::OpenMic;
        view.voice.muted = false;
        view.voice.local_speaking = true;
        view.voice.local_level_pct = 55;
        view.voice.input_devices = vec!["Studio Mic".into()];
        view.voice.peers.insert(
            MemberId(1),
            VoicePeerView {
                speaking: true,
                level_pct: 72,
                muted: false,
                volume_pct: 125,
            },
        );

        let screen = RoomScreen::new(Arc::new(view));
        let ports = screen.ports();
        assert!(ports[0].speaking);
        assert!(ports[1].speaking);
        assert!(!ports[2].speaking);

        let members = screen.members();
        let devices = screen.input_devices();
        let info = screen.info(&members, &devices);
        let voice = info.voice.expect("voice state projected");
        assert_eq!(voice.mode, VoiceModeChoice::OpenMic);
        assert!(voice.local_speaking);
        assert_eq!(voice.input_devices, ["Studio Mic"]);
        assert_eq!(voice.peer(1).volume_pct, 125);
        assert!(voice.peer(1).speaking);

        assert_eq!(
            room_command(&CouchCommand::SetMuted(true)),
            Some(RoomCommand::Voice(VoiceCommand::SetMuted(true)))
        );
        assert_eq!(
            room_command(&CouchCommand::SetDeafened(true)),
            Some(RoomCommand::Voice(VoiceCommand::SetDeafened(true)))
        );
        assert_eq!(
            room_command(&CouchCommand::SetPushToTalk(true)),
            Some(RoomCommand::Voice(VoiceCommand::SetPushToTalk(true)))
        );
        assert_eq!(
            room_command(&CouchCommand::SetVoiceMode(VoiceModeChoice::OpenMic)),
            Some(RoomCommand::Voice(VoiceCommand::SetMode(
                VoiceMode::OpenMic
            )))
        );
        assert_eq!(
            room_command(&CouchCommand::SetPeerVoiceMuted {
                member: 1,
                muted: true,
            }),
            Some(RoomCommand::Voice(VoiceCommand::SetPeerMuted {
                member: MemberId(1),
                muted: true,
            }))
        );
        assert_eq!(
            room_command(&CouchCommand::SetPeerVoiceVolumePercent {
                member: 1,
                volume_pct: 150,
            }),
            Some(RoomCommand::Voice(VoiceCommand::SetPeerVolumePercent {
                member: MemberId(1),
                volume_pct: 150,
            }))
        );
        assert_eq!(
            room_command(&CouchCommand::SetVoiceInputDevice(Some("Studio Mic".into()))),
            Some(RoomCommand::Voice(VoiceCommand::SetInputDevice(Some(
                "Studio Mic".into()
            ))))
        );
        assert_eq!(
            room_command(&CouchCommand::RefreshVoiceInputDevices),
            Some(RoomCommand::Voice(VoiceCommand::RefreshInputDevices))
        );
    }

    #[test]
    fn deep_link_handoff_validates_fragment_keys_custom_relay_gate_and_rom_guidance() {
        let default_relay = "wss://relay.fn64.app";

        // 1. Modern fn64://join/<CODE>#key=<KEY> handoff against default relay.
        let native = parse_cli_or_deep_link_invite(
            "fn64://join/K7M4P2#key=9f2a",
            default_relay,
        )
        .unwrap();
        assert_eq!(native.invite.code, "K7M4P2");
        assert_eq!(native.invite.join_key.as_deref(), Some("9f2a"));
        assert_eq!(native.relay_url, default_relay);
        assert!(!native.is_custom_relay);
        assert!(!native.requires_custom_relay_confirmation);
        assert_eq!(native.canonical_link, "https://fn64.app/join/K7M4P2#key=9f2a");
        assert!(!native.canonical_link.contains("?key="));

        // 2. Non-default relay sets is_custom_relay & requires_custom_relay_confirmation.
        let custom = parse_cli_or_deep_link_invite(
            "fn64://join/K7M4P2#key=9f2a&relay=wss%3A%2F%2Fcustom.example.com",
            default_relay,
        )
        .unwrap();
        assert!(custom.is_custom_relay);
        assert!(custom.requires_custom_relay_confirmation);
        assert_eq!(custom.relay_host.as_deref(), Some("custom.example.com"));
        assert!(!shareable_invite_link(&custom.invite).contains("?key="));

        // 2b. Fragment ordering `#relay=...&key=...` is accepted cleanly while
        // `?relay=...&key=...` in query is still rejected.
        let relay_first = parse_cli_or_deep_link_invite(
            "fn64://join/K7M4P2#relay=wss%3A%2F%2Fcustom.example.com&key=9f2a",
            default_relay,
        )
        .unwrap();
        assert_eq!(relay_first.invite.code, "K7M4P2");
        assert_eq!(relay_first.invite.join_key.as_deref(), Some("9f2a"));
        assert!(relay_first.is_custom_relay);
        assert!(parse_cli_or_deep_link_invite(
            "https://fn64.app/join/K7M4P2?relay=wss%3A%2F%2Frelay.fn64.app&key=9f2a",
            default_relay,
        )
        .unwrap_err()
        .contains("private key"));

        // 3. Rejects ?key=, >512B input, non-loopback ws://, and prose words ("thanks!").
        assert!(parse_cli_or_deep_link_invite(
            "https://fn64.app/join/K7M4P2?key=9f2a",
            default_relay,
        )
        .unwrap_err()
        .contains("private key"));
        assert!(
            parse_cli_or_deep_link_invite(&"A".repeat(513), default_relay)
                .unwrap_err()
                .contains("too long")
        );
        assert!(parse_cli_or_deep_link_invite(
            "fn64://join/K7M4P2#relay=ws%3A%2F%2Fevil.example%3A8787",
            default_relay,
        )
        .is_err());
        assert!(parse_cli_or_deep_link_invite("thanks!", default_relay).is_err());

        // 4. Plain-English ROM mismatch & missing guidance.
        assert_eq!(
            rom_mismatch_guidance(&LocalRomPreflight::PendingHostSelection),
            None
        );
        let diff = rom_mismatch_guidance(&LocalRomPreflight::DifferentVersion {
            title: "Alpenglow GP".into(),
        })
        .unwrap();
        assert!(diff.headline.contains("Alpenglow GP"));
        assert!(diff.explanation.contains("region and revision"));
        assert!(diff.explanation.contains("never transfers game files"));

        let missing = rom_mismatch_guidance(&LocalRomPreflight::Missing {
            title: "Starlight Harbor".into(),
        })
        .unwrap();
        assert!(missing.headline.contains("Starlight Harbor"));
        assert!(missing.explanation.contains("Add your own"));
    }

    #[test]
    fn preflight_failure_logging_records_protocol_mismatch_without_room_code() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::profile_paths::ProfilePaths::resolve(Some(dir.path()));
        crate::runtime_log::init(&paths);

        let report = InvitePreflightReport {
            invite_code: "SECRET99".to_owned(),
            relay_url: "wss://user:pass@relay.example/ws?token=abc".to_owned(),
            rom_bytes_transmitted: false,
            host_save_disclosure: String::new(),
            checks: vec![
                PreflightCheck::fail(
                    PreflightCheckKind::BuildProtocol,
                    "Build version mismatch",
                    "Update fn64 to match host protocol.",
                ),
                PreflightCheck::fail(
                    PreflightCheckKind::RelayLatency,
                    "Relay unreachable",
                    "Check connection.",
                ),
            ],
        };
        log_preflight_failures(&report);

        let log = std::fs::read_to_string(crate::runtime_log::log_path(&paths)).unwrap();
        assert!(log.contains("[WARN] [multiplayer] room_preflight_failed kind=protocol_mismatch"));
        assert!(log.contains("[WARN] [multiplayer] room_preflight_failed kind=relay_unreachable"));
        assert!(!log.contains("SECRET99"));
    }
}

#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
pub fn player_room_config(
    relay_url: String,
    target: RoomTarget,
    players: &crate::user_profiles::UserProfileStore,
) -> fn64_net::room::RoomConfig {
    fn64_net::room::RoomConfig {
        relay_url,
        target,
        name: Some(players.room_name()),
    }
}

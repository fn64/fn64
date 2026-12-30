//! Hash-only public room directory client and local library hash matcher.
//!
//! Public rooms advertise ONLY `rom_sha256` (64 lowercase hex chars), protocol
//! versions, sanitized region/host display metadata, and seat counts. Zero game
//! titles, box art, or ROM bytes ever touch the relay.

use super::invite::Invite;
use super::message::ROOM_PROTOCOL_VERSION;
use fn64_relay_local::{
    is_valid_room_code, relay_http_request, sanitize_host_name, sanitize_region,
    LobbyListingRecord, LobbyUpsertPayload, TransportError, MAX_HOST_NAME_CHARS, MAX_REGION_CHARS,
};
use serde::{Deserialize, Serialize};
use std::borrow::Borrow;
use std::collections::HashSet;
use std::time::Duration;

/// How often a public host refreshes its directory listing (well inside 90s TTL).
pub const LOBBY_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
/// Default server-side TTL for public lobby listings.
pub const DEFAULT_LOBBY_TTL_MS: u64 = 90_000;
pub const PUBLIC_HOST_NAME_LIMIT: usize = MAX_HOST_NAME_CHARS;
pub const PUBLIC_REGION_LIMIT: usize = MAX_REGION_CHARS;

#[derive(Debug, thiserror::Error)]
pub enum LobbyError {
    #[error("lobby transport error: {0}")]
    Transport(#[from] TransportError),
    #[error("relay refused lobby request (HTTP {status}): {body}")]
    HttpStatus { status: u16, body: String },
    #[error("invalid lobby JSON response: {0}")]
    InvalidJson(String),
    #[error("invalid room code `{0}`")]
    InvalidRoomCode(String),
    #[error("private rooms cannot be listed in the public lobby")]
    PrivateRoomDisallowed,
}

/// Host opt-in metadata for listing a public room in the relay's `LOBBY` directory.
///
/// Hosts default strictly to private (`public_listing: None`). Providing this
/// struct with `RoomTarget::Create { private: false, public_listing: Some(..) }`
/// opts the room into hash-only public matchmaking.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicListingMeta {
    /// Optional initial normalized ROM SHA-256. If `None`, the room is listed
    /// automatically once the host selects a game via `RoomCommand::SelectGame`.
    pub rom_sha256: Option<[u8; 32]>,
    /// Optional region tag (sanitized to at most 16 printable ASCII chars).
    pub region: String,
    /// Advertised playable seat cap (clamped to `2..=4`, default `4`).
    pub seats_max: u8,
    /// Whether the host currently has a verified cold Static AOT build ready.
    pub cold_aot_ready: bool,
    /// Whether voice chat is enabled in this room.
    pub voice_enabled: bool,
}

impl Default for PublicListingMeta {
    fn default() -> Self {
        Self {
            rom_sha256: None,
            region: String::new(),
            seats_max: 4,
            cold_aot_ready: false,
            voice_enabled: false,
        }
    }
}

impl PublicListingMeta {
    pub fn new(rom_sha256: Option<[u8; 32]>) -> Self {
        Self {
            rom_sha256,
            ..Self::default()
        }
    }

    pub fn with_region(mut self, region: impl AsRef<str>) -> Self {
        self.region = sanitize_region(region.as_ref());
        self
    }

    pub fn with_seats_max(mut self, seats_max: u8) -> Self {
        self.seats_max = seats_max.clamp(2, 4);
        self
    }

    pub fn with_cold_aot_ready(mut self, ready: bool) -> Self {
        self.cold_aot_ready = ready;
        self
    }

    pub fn with_voice_enabled(mut self, enabled: bool) -> Self {
        self.voice_enabled = enabled;
        self
    }
}

/// Public room directory entry returned by `GET /lobby`.
/// Strictly hash-only: zero game titles, box art, ROM bytes, or IP addresses.
/// Forward-compatible: unknown fields from future relay versions are ignored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LobbyListing {
    pub room_code: String,
    pub rom_sha256: String,
    pub protocol_version: u16,
    pub room_protocol_version: u16,
    pub region: String,
    pub seats_filled: u8,
    pub seats_max: u8,
    pub cold_aot_ready: bool,
    pub voice_enabled: bool,
    #[serde(default)]
    pub cheats_enabled: bool,
    #[serde(default)]
    pub in_match: bool,
    pub host_name: String,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

impl From<LobbyListingRecord> for LobbyListing {
    fn from(r: LobbyListingRecord) -> Self {
        Self {
            room_code: r.room_code,
            rom_sha256: r.rom_sha256,
            protocol_version: r.protocol_version,
            room_protocol_version: r.room_protocol_version,
            region: r.region,
            seats_filled: r.seats_filled,
            seats_max: r.seats_max,
            cold_aot_ready: r.cold_aot_ready,
            voice_enabled: r.voice_enabled,
            cheats_enabled: r.cheats_enabled,
            in_match: r.in_match,
            host_name: r.host_name,
            created_at_ms: r.created_at_ms,
            updated_at_ms: r.updated_at_ms,
        }
    }
}

impl LobbyListing {
    /// Parse `rom_sha256` into its 32-byte digest.
    pub fn rom_sha256_bytes(&self) -> Option<[u8; 32]> {
        crate::parse_hex::<32>(&self.rom_sha256)
    }

    /// Number of open player seats currently advertised.
    pub fn seats_open(&self) -> u8 {
        self.seats_max.saturating_sub(self.seats_filled)
    }

    /// True when all advertised player seats are occupied.
    pub fn is_full(&self) -> bool {
        self.seats_filled >= self.seats_max
    }

    /// Build a code-only public [`Invite`] for joining this room on `relay_url`.
    pub fn invite(&self, relay_url: Option<String>) -> Option<Invite> {
        let code = self.room_code.trim().to_ascii_uppercase();
        if !is_valid_room_code(&code) {
            return None;
        }
        Some(Invite {
            code,
            join_key: None,
            relay_url,
            e2ee_secret: None,
        })
    }
}

/// Optional query filters passed to `GET /lobby`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LobbyFilter {
    pub rom_sha256: Option<[u8; 32]>,
    pub protocol_version: Option<u16>,
    pub room_protocol_version: Option<u16>,
    pub region: Option<String>,
}

impl LobbyFilter {
    pub fn to_path_and_query(&self) -> String {
        let mut params = Vec::new();
        if let Some(sha) = &self.rom_sha256 {
            params.push(format!("rom_sha256={}", crate::hex(sha)));
        }
        if let Some(proto) = self.protocol_version {
            params.push(format!("protocol_version={proto}"));
        }
        if let Some(room_proto) = self.room_protocol_version {
            params.push(format!("room_protocol_version={room_proto}"));
        }
        if let Some(region) = &self.region {
            let clean = sanitize_region(region);
            if !clean.is_empty() {
                params.push(format!("region={}", percent_encode_ascii(&clean)));
            }
        }
        if params.is_empty() {
            "/lobby".to_owned()
        } else {
            format!("/lobby?{}", params.join("&"))
        }
    }
}

fn percent_encode_ascii(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

#[derive(Deserialize)]
struct RawLobbyListEnvelope {
    rooms: Vec<serde_json::Value>,
}

/// Parse a `GET /lobby` JSON response resiliently row-by-row so one malformed
/// or corrupted entry cannot break the entire directory for other rooms.
pub fn parse_lobby_list_response(body: &str) -> Result<Vec<LobbyListing>, LobbyError> {
    let envelope: RawLobbyListEnvelope =
        serde_json::from_str(body).map_err(|e| LobbyError::InvalidJson(e.to_string()))?;
    let mut rooms = Vec::with_capacity(envelope.rooms.len());
    for raw_row in envelope.rooms {
        if let Ok(record) = serde_json::from_value::<LobbyListingRecord>(raw_row) {
            if is_valid_room_code(&record.room_code)
                && crate::parse_hex::<32>(&record.rom_sha256).is_some()
            {
                rooms.push(LobbyListing::from(record));
            }
        }
    }
    Ok(rooms)
}

/// Fetch active public room listings from a Cloudflare (`wss://` / `https://`)
/// or local (`ws://` / `http://`) `fn64-relay` endpoint.
pub fn fetch_public_rooms(
    relay_url: &str,
    filter: &LobbyFilter,
) -> Result<Vec<LobbyListing>, LobbyError> {
    let path = filter.to_path_and_query();
    let (status, body) = relay_http_request(relay_url, "GET", &path, None, None, None)?;
    if status != 200 {
        return Err(LobbyError::HttpStatus { status, body });
    }
    parse_lobby_list_response(&body)
}

/// Host-authenticated `PUT /lobby/<CODE>`: register, heartbeat, or update a
/// public room listing. Fails closed unless `host_secret` matches the live room.
pub fn upsert_public_room(
    relay_url: &str,
    room_code: &str,
    host_secret: &str,
    payload: &LobbyUpsertPayload,
) -> Result<LobbyListing, LobbyError> {
    let code = room_code.trim().to_ascii_uppercase();
    if !is_valid_room_code(&code) {
        return Err(LobbyError::InvalidRoomCode(code));
    }
    let sanitized = LobbyUpsertPayload {
        rom_sha256: payload.rom_sha256.to_ascii_lowercase(),
        protocol_version: payload.protocol_version,
        room_protocol_version: payload.room_protocol_version,
        region: sanitize_region(&payload.region),
        seats_filled: payload.seats_filled,
        seats_max: payload.seats_max,
        cold_aot_ready: payload.cold_aot_ready,
        voice_enabled: payload.voice_enabled,
        cheats_enabled: payload.cheats_enabled,
        in_match: payload.in_match,
        host_name: sanitize_host_name(&payload.host_name),
    };
    let json =
        serde_json::to_vec(&sanitized).map_err(|e| LobbyError::InvalidJson(e.to_string()))?;
    let path = format!("/lobby/{code}");
    let (status, body) = relay_http_request(
        relay_url,
        "PUT",
        &path,
        Some(host_secret),
        Some(&json),
        None,
    )?;
    if status != 200 {
        if status == 403 && body.contains("private_room_cannot_be_listed") {
            return Err(LobbyError::PrivateRoomDisallowed);
        }
        return Err(LobbyError::HttpStatus { status, body });
    }
    let record: LobbyListingRecord =
        serde_json::from_str(&body).map_err(|e| LobbyError::InvalidJson(e.to_string()))?;
    Ok(LobbyListing::from(record))
}

/// Host-authenticated `DELETE /lobby/<CODE>`: unlist a public room immediately.
pub fn unlist_public_room(
    relay_url: &str,
    room_code: &str,
    host_secret: &str,
) -> Result<(), LobbyError> {
    let code = room_code.trim().to_ascii_uppercase();
    if !is_valid_room_code(&code) {
        return Err(LobbyError::InvalidRoomCode(code));
    }
    let path = format!("/lobby/{code}");
    let (status, body) =
        relay_http_request(relay_url, "DELETE", &path, Some(host_secret), None, None)?;
    if status != 200 {
        return Err(LobbyError::HttpStatus { status, body });
    }
    Ok(())
}

/// Outcome of matching one public room listing against the player's local ROM
/// library and protocol version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LibraryMatchStatus {
    /// Exact `rom_sha256` and protocol match, and at least one seat is open.
    ReadyToJoin,
    /// Room is currently running an active match.
    InMatch,
    /// Exact `rom_sha256` and protocol match, but all player seats are filled.
    RoomFull,
    /// Simulation or room protocol version differs from this build.
    ProtocolMismatch {
        expected_sim_protocol: u16,
        room_sim_protocol: u16,
        expected_room_protocol: u16,
        room_protocol: u16,
    },
    /// Local library does not contain a ROM with this exact normalized SHA-256.
    MissingRom,
}

/// Classify every listing against `local_rom_hashes` and `protocol_version`
/// without revealing or sending any local library metadata over the network.
pub fn classify_lobby_rooms<I>(
    listings: &[LobbyListing],
    local_rom_hashes: I,
    protocol_version: u16,
) -> Vec<(LobbyListing, LibraryMatchStatus)>
where
    I: IntoIterator,
    I::Item: Borrow<[u8; 32]>,
{
    let local_set: HashSet<[u8; 32]> = local_rom_hashes
        .into_iter()
        .map(|h| *h.borrow())
        .collect();
    listings
        .iter()
        .filter(|listing| is_valid_room_code(&listing.room_code))
        .map(|listing| {
            let status = if listing.protocol_version != protocol_version
                || listing.room_protocol_version != ROOM_PROTOCOL_VERSION
            {
                LibraryMatchStatus::ProtocolMismatch {
                    expected_sim_protocol: protocol_version,
                    room_sim_protocol: listing.protocol_version,
                    expected_room_protocol: ROOM_PROTOCOL_VERSION,
                    room_protocol: listing.room_protocol_version,
                }
            } else if listing
                .rom_sha256_bytes()
                .is_none_or(|sha| !local_set.contains(&sha))
            {
                LibraryMatchStatus::MissingRom
            } else if listing.in_match {
                LibraryMatchStatus::InMatch
            } else if listing.is_full() {
                LibraryMatchStatus::RoomFull
            } else {
                LibraryMatchStatus::ReadyToJoin
            };
            (listing.clone(), status)
        })
        .collect()
}

/// Filter public room listings strictly to rooms whose normalized `rom_sha256`
/// exists in the player's local library, whose simulation & room protocol
/// versions match, and that currently have an open player seat.
pub fn match_rooms_to_library<I>(
    listings: &[LobbyListing],
    local_rom_hashes: I,
    protocol_version: u16,
) -> Vec<LobbyListing>
where
    I: IntoIterator,
    I::Item: Borrow<[u8; 32]>,
{
    classify_lobby_rooms(listings, local_rom_hashes, protocol_version)
        .into_iter()
        .filter_map(|(listing, status)| {
            (status == LibraryMatchStatus::ReadyToJoin).then_some(listing)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fingerprint::SIMULATION_PROTOCOL_VERSION;

    fn sample_listing(code: &str, sha: [u8; 32], proto: u16, room_proto: u16, filled: u8) -> LobbyListing {
        LobbyListing {
            room_code: code.to_owned(),
            rom_sha256: crate::hex(&sha),
            protocol_version: proto,
            room_protocol_version: room_proto,
            region: "US-EAST".to_owned(),
            seats_filled: filled,
            seats_max: 4,
            cold_aot_ready: true,
            voice_enabled: false,
            cheats_enabled: false,
            in_match: false,
            host_name: "Host".to_owned(),
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_005_000,
        }
    }

    #[test]
    fn match_rooms_to_library_filters_by_exact_sha_protocol_and_open_seats() {
        let owned_a = [0x11; 32];
        let owned_b = [0x22; 32];
        let missing = [0x99; 32];
        let listings = vec![
            sample_listing("AAA234", owned_a, SIMULATION_PROTOCOL_VERSION, ROOM_PROTOCOL_VERSION, 1),
            sample_listing("BBB234", missing, SIMULATION_PROTOCOL_VERSION, ROOM_PROTOCOL_VERSION, 1),
            sample_listing("CCC234", owned_a, SIMULATION_PROTOCOL_VERSION - 1, ROOM_PROTOCOL_VERSION, 1),
            sample_listing("DDD234", owned_a, SIMULATION_PROTOCOL_VERSION, ROOM_PROTOCOL_VERSION + 1, 1),
            sample_listing("EEE234", owned_b, SIMULATION_PROTOCOL_VERSION, ROOM_PROTOCOL_VERSION, 4),
            sample_listing("FFF234", owned_b, SIMULATION_PROTOCOL_VERSION, ROOM_PROTOCOL_VERSION, 2),
        ];
        let local = [owned_a, owned_b];
        let matched = match_rooms_to_library(&listings, local, SIMULATION_PROTOCOL_VERSION);
        let codes: Vec<&str> = matched.iter().map(|r| r.room_code.as_str()).collect();
        assert_eq!(codes, vec!["AAA234", "FFF234"]);

        let classified = classify_lobby_rooms(&listings, local, SIMULATION_PROTOCOL_VERSION);
        assert_eq!(classified[0].1, LibraryMatchStatus::ReadyToJoin);
        assert_eq!(classified[1].1, LibraryMatchStatus::MissingRom);
        assert!(matches!(classified[2].1, LibraryMatchStatus::ProtocolMismatch { .. }));
        assert!(matches!(classified[3].1, LibraryMatchStatus::ProtocolMismatch { .. }));
        assert_eq!(classified[4].1, LibraryMatchStatus::RoomFull);
        assert_eq!(classified[5].1, LibraryMatchStatus::ReadyToJoin);
    }

    #[test]
    fn lobby_filter_builds_clean_query_strings() {
        assert_eq!(LobbyFilter::default().to_path_and_query(), "/lobby");
        let filter = LobbyFilter {
            rom_sha256: Some([0xab; 32]),
            protocol_version: Some(32),
            room_protocol_version: Some(3),
            region: Some("US EAST".to_owned()),
        };
        assert_eq!(
            filter.to_path_and_query(),
            format!(
                "/lobby?rom_sha256={}&protocol_version=32&room_protocol_version=3&region=US%20EAST",
                "ab".repeat(32)
            )
        );
    }

    #[test]
    fn parse_lobby_list_skips_malformed_rows_and_accepts_forward_compatible_fields() {
        let sha_good = "11".repeat(32);
        let raw = format!(
            r#"{{
                "rooms": [
                    {{
                        "room_code": "G2D234",
                        "rom_sha256": "{sha_good}",
                        "protocol_version": 32,
                        "room_protocol_version": 3,
                        "region": "US-EAST",
                        "seats_filled": 1,
                        "seats_max": 4,
                        "cold_aot_ready": true,
                        "voice_enabled": false,
                        "host_name": "HostA",
                        "created_at_ms": 1700000000000,
                        "updated_at_ms": 1700000001000,
                        "future_optional_tag": "ignored-cleanly"
                    }},
                    {{
                        "room_code": "BADROW",
                        "rom_sha256": 12345,
                        "host_name": "Corrupt"
                    }},
                    {{
                        "room_code": "000000",
                        "rom_sha256": "{sha_good}",
                        "protocol_version": 32,
                        "room_protocol_version": 3,
                        "region": "US",
                        "seats_filled": 1,
                        "seats_max": 4,
                        "cold_aot_ready": false,
                        "voice_enabled": false,
                        "host_name": "InvalidCode",
                        "created_at_ms": 1700000000000,
                        "updated_at_ms": 1700000001000
                    }}
                ],
                "total": 3,
                "ttl_ms": 90000,
                "future_envelope_field": true
            }}"#
        );
        let parsed = parse_lobby_list_response(&raw).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].room_code, "G2D234");
        assert_eq!(parsed[0].host_name, "HostA");
        assert!(!parsed[0].cheats_enabled);
        assert!(!parsed[0].in_match);
    }

    #[test]
    fn lobby_listing_defaults_and_classifies_in_match_and_cheats() {
        let sha = [0x33; 32];
        let mut live = sample_listing(
            "GGG234",
            sha,
            SIMULATION_PROTOCOL_VERSION,
            ROOM_PROTOCOL_VERSION,
            4,
        );
        live.cheats_enabled = true;
        live.in_match = true;
        let classified = classify_lobby_rooms(&[live.clone()], [sha], SIMULATION_PROTOCOL_VERSION);
        assert_eq!(classified[0].1, LibraryMatchStatus::InMatch);
        assert!(classified[0].0.cheats_enabled);
        assert!(match_rooms_to_library(&[live], [sha], SIMULATION_PROTOCOL_VERSION).is_empty());
    }
}

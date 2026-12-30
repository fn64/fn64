//! Hash-only public room directory types, validation, and sanitization shared
//! between `fn64-relay-local` and its HTTP parity tests.
//!
//! Mirrors `infra/fn64-relay/src/lobby.ts` strictly: zero game titles, box art,
//! ROM bytes, or client IP addresses ever enter or leave public listings.

use serde::{Deserialize, Serialize};
use std::time::Duration;

pub const DEFAULT_MAX_LOBBY_ENTRIES: usize = 256;
pub const DEFAULT_MAX_LOBBY_LISTINGS_PER_IP: usize = 2;
pub const DEFAULT_LOBBY_LISTING_TTL: Duration = Duration::from_secs(90);
pub const DEFAULT_MAX_LOBBY_QUERIES_PER_WINDOW: u32 = 120;
pub const DEFAULT_MAX_LOBBY_MUTATIONS_PER_WINDOW: u32 = 30;
pub const LOBBY_QUERY_WINDOW: Duration = Duration::from_secs(60);
pub const LOBBY_MUTATION_WINDOW: Duration = Duration::from_secs(60);
/// Skip redundant storage/timestamp rewrites for identical heartbeats within this interval.
pub const MIN_UNCHANGED_HEARTBEAT_REWRITE: Duration = Duration::from_secs(10);
pub const MAX_LOBBY_BODY_BYTES: usize = 2048;
pub const MAX_HOST_NAME_CHARS: usize = 24;
pub const MAX_REGION_CHARS: usize = 16;

/// Mirror JS `/[\u0000-\u001F\u007F-\u009F\u2028\u2029]/` + `/\p{Cf}/u`
/// (ASCII/C1 controls, line/paragraph separators, and all Unicode Format chars).
fn is_disruptive_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00AD}'
                | '\u{0600}'..='\u{0605}'
                | '\u{061C}'
                | '\u{06DD}'
                | '\u{070F}'
                | '\u{0890}'..='\u{0891}'
                | '\u{08E2}'
                | '\u{180E}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{206F}'
                | '\u{FEFF}'
                | '\u{FFF9}'..='\u{FFFB}'
                | '\u{110BD}'
                | '\u{110CD}'
                | '\u{13430}'..='\u{1343F}'
                | '\u{1BCA0}'..='\u{1BCA3}'
                | '\u{1D173}'..='\u{1D17A}'
                | '\u{E0000}'..='\u{E007F}'
        )
}

/// Strip ASCII/C1 control characters and Unicode bidi/line-separator overrides,
/// then cap to `MAX_HOST_NAME_CHARS` printable Unicode scalar values.
pub fn sanitize_host_name(raw: &str) -> String {
    let cleaned: String = raw.chars().filter(|c| !is_disruptive_char(*c)).collect();
    let cut: String = cleaned
        .trim()
        .chars()
        .take(MAX_HOST_NAME_CHARS)
        .collect();
    let trimmed = cut.trim_end();
    if trimmed.is_empty() {
        "Host".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Keep printable ASCII characters only (`0x20..=0x7E`), trimmed and capped to
/// `MAX_REGION_CHARS` bytes.
pub fn sanitize_region(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii() && (0x20..=0x7E).contains(&(*c as u32)))
        .collect();
    let cut: String = cleaned.trim().chars().take(MAX_REGION_CHARS).collect();
    cut.trim_end().to_owned()
}

pub fn is_valid_sha256_hex(raw: &str) -> bool {
    raw.len() == 64 && raw.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Authenticated `PUT /lobby/<CODE>` request body.
/// `deny_unknown_fields` rejects title-bearing or unexpected fields fail-closed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LobbyUpsertPayload {
    pub rom_sha256: String,
    pub protocol_version: u16,
    pub room_protocol_version: u16,
    #[serde(default)]
    pub region: String,
    pub seats_filled: u8,
    pub seats_max: u8,
    pub cold_aot_ready: bool,
    pub voice_enabled: bool,
    #[serde(default)]
    pub cheats_enabled: bool,
    #[serde(default)]
    pub in_match: bool,
    #[serde(default)]
    pub host_name: String,
}

impl LobbyUpsertPayload {
    /// Validate and normalize fields to match `infra/fn64-relay/src/lobby.ts`.
    pub fn validate_and_normalize(self) -> Result<Self, &'static str> {
        if !is_valid_sha256_hex(&self.rom_sha256) {
            return Err("rom_sha256 must be 64 hex characters");
        }
        if self.protocol_version == 0 {
            return Err("protocol_version must be an integer in 1..=65535");
        }
        if self.room_protocol_version == 0 {
            return Err("room_protocol_version must be an integer in 1..=65535");
        }
        if !(2..=4).contains(&self.seats_max) {
            return Err("seats_max must be an integer in 2..=4");
        }
        if self.seats_filled == 0 || self.seats_filled > self.seats_max {
            return Err("seats_filled must be an integer in 1..=seats_max");
        }
        Ok(Self {
            rom_sha256: self.rom_sha256.to_ascii_lowercase(),
            protocol_version: self.protocol_version,
            room_protocol_version: self.room_protocol_version,
            region: sanitize_region(&self.region),
            seats_filled: self.seats_filled,
            seats_max: self.seats_max,
            cold_aot_ready: self.cold_aot_ready,
            voice_enabled: self.voice_enabled,
            cheats_enabled: self.cheats_enabled,
            in_match: self.in_match,
            host_name: sanitize_host_name(&self.host_name),
        })
    }
}

/// Public room directory record returned by `GET /lobby` and `PUT /lobby/<CODE>`.
/// Forward-compatible: unknown fields from future relay versions are ignored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LobbyListingRecord {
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

/// Response envelope returned by `GET /lobby`.
/// Forward-compatible: unknown fields from future relay versions are ignored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LobbyListEnvelope {
    pub rooms: Vec<LobbyListingRecord>,
    pub total: usize,
    pub ttl_ms: u64,
}

/// Parsed query filters for `GET /lobby`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LobbyQuery {
    pub rom_sha256: Option<String>,
    pub protocol_version: Option<u16>,
    pub room_protocol_version: Option<u16>,
    pub region: Option<String>,
}

impl LobbyQuery {
    pub fn parse(query: &str) -> Result<Self, &'static str> {
        let mut parsed = Self::default();
        if query.is_empty() {
            return Ok(parsed);
        }
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (key, raw_val) = pair.split_once('=').unwrap_or((pair, ""));
            let val = percent_decode(raw_val)?;
            if val.is_empty() {
                continue;
            }
            match key {
                "rom_sha256" => {
                    if !is_valid_sha256_hex(&val) {
                        return Err("Invalid rom_sha256 filter (expected 64 hex chars)");
                    }
                    parsed.rom_sha256 = Some(val.to_ascii_lowercase());
                }
                "protocol_version" => {
                    let v = val
                        .parse::<u16>()
                        .map_err(|_| "Invalid protocol_version filter")?;
                    parsed.protocol_version = Some(v);
                }
                "room_protocol_version" => {
                    let v = val
                        .parse::<u16>()
                        .map_err(|_| "Invalid room_protocol_version filter")?;
                    parsed.room_protocol_version = Some(v);
                }
                "region" => {
                    let region = sanitize_region(&val);
                    if !region.is_empty() {
                        parsed.region = Some(region);
                    }
                }
                _ => {}
            }
        }
        Ok(parsed)
    }
}

fn percent_decode(input: &str) -> Result<String, &'static str> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                if i + 2 >= bytes.len() {
                    return Err("Invalid percent-encoding in query string");
                }
                let hi = (bytes[i + 1] as char)
                    .to_digit(16)
                    .ok_or("Invalid percent-encoding in query string")?;
                let lo = (bytes[i + 2] as char)
                    .to_digit(16)
                    .ok_or("Invalid percent-encoding in query string")?;
                out.push(((hi << 4) | lo) as u8);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| "Invalid UTF-8 in query string")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_name_and_region_sanitization_match_worker_rules() {
        assert_eq!(
            sanitize_host_name("  \x00Alice\x07\r\n\u{061C}\u{200B}\u{200D}\u{202E}\u{2060}\u{FEFF}\u{E0041}Bob\x7F  "),
            "AliceBob"
        );
        assert_eq!(
            sanitize_host_name("ABCDEFGHIJKLMNOPQRSTUVWXYZ12345"),
            "ABCDEFGHIJKLMNOPQRSTUVWX"
        );
        assert_eq!(sanitize_host_name("\x00\x01\t\n   "), "Host");

        assert_eq!(
            sanitize_region("  US-EAST\x00\n\u{2603}-LONG-REGION-TAG  "),
            "US-EAST-LONG-REG"
        );
        assert_eq!(sanitize_region("\x00\x07"), "");
    }

    #[test]
    fn upsert_payload_rejects_unknown_fields_and_invalid_hashes() {
        let with_title = format!(
            r#"{{"rom_sha256":"{}","protocol_version":32,"room_protocol_version":3,"region":"US","seats_filled":1,"seats_max":4,"cold_aot_ready":false,"voice_enabled":false,"host_name":"Host","game_title":"nope"}}"#,
            "a".repeat(64)
        );
        assert!(serde_json::from_str::<LobbyUpsertPayload>(&with_title).is_err());

        let bad_hash = LobbyUpsertPayload {
            rom_sha256: "short".to_owned(),
            protocol_version: 32,
            room_protocol_version: 3,
            region: "US".to_owned(),
            seats_filled: 1,
            seats_max: 4,
            cold_aot_ready: false,
            voice_enabled: false,
            cheats_enabled: false,
            in_match: false,
            host_name: "Host".to_owned(),
        };
        assert!(bad_hash.validate_and_normalize().is_err());

        // Optional booleans default to false when omitted from JSON.
        let minimal = format!(
            r#"{{"rom_sha256":"{}","protocol_version":32,"room_protocol_version":5,"region":"US","seats_filled":1,"seats_max":4,"cold_aot_ready":false,"voice_enabled":true,"host_name":"Host"}}"#,
            "b".repeat(64)
        );
        let parsed: LobbyUpsertPayload = serde_json::from_str(&minimal).unwrap();
        assert!(!parsed.cheats_enabled);
        assert!(!parsed.in_match);
    }
}

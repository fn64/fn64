//! Container manifest, card metadata, picture validation, and strict JSON checks.
//!
//! Spec references:
//! - Save-Format Spec R4 §5.3 (`session` policy), §5.5 (container members, raw RGBA picture, 64 KiB card cap)
//! - Save-Format Spec R3 §7.2–§7.4 (member classes, media envelope, unique JSON keys, limits)

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::v26::{self, CartridgeChipKind};

/// Container format version (versioned independently from machine payload format).
pub const CONTAINER_FORMAT: u32 = 1;

/// Fixed first member content of every `.fn64save` archive.
pub const MIMETYPE: &str = "application/vnd.fn64.save";

/// Maximum `manifest.json` byte size (256 KiB).
pub const MAX_MANIFEST_BYTES: usize = 256 * 1024;

/// Maximum `card.json` byte size (64 KiB per Spec R4 §5.5). Over-long text is
/// refused visibly, never silently truncated.
pub const MAX_CARD_BYTES: usize = 64 * 1024;

/// Maximum JSON object/array nesting depth accepted by the strict parser.
pub const MAX_JSON_DEPTH: usize = 16;

/// Picture dimensions and exact raw RGBA8 byte length (Spec R4 §5.5).
pub const PICTURE_WIDTH: u32 = 160;
pub const PICTURE_HEIGHT: u32 = 120;
pub const PICTURE_RGBA_BYTES: usize = (PICTURE_WIDTH as usize) * (PICTURE_HEIGHT as usize) * 4;

/// Fixed size of `extension.bin` when an armed WASM extension checkpoint is present.
pub const EXTENSION_CHECKPOINT_BYTES: usize = 340;

/// Maximum size of one Controller Pak bank (32 KiB).
pub const CONTROLLER_PAK_BANK_BYTES: usize = 32 * 1024;

/// Errors validating `manifest.json`, `card.json`, or `picture.rgba`.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ManifestError {
    #[error("JSON size {len} exceeds limit {limit}")]
    SizeExceedsLimit { len: usize, limit: usize },
    #[error("JSON nesting depth exceeds limit {0}")]
    DepthExceedsLimit(usize),
    #[error("duplicate JSON object key '{0}'")]
    DuplicateKey(String),
    #[error("malformed JSON: {0}")]
    JsonSyntax(String),
    #[error("unsupported container format {found} (this build supports container {supported})")]
    UnsupportedContainer { found: u32, supported: u32 },
    #[error("invalid manifest field '{field}': {reason}")]
    InvalidField {
        field: &'static str,
        reason: &'static str,
    },
    #[error("media envelope does not match machine payload: {0}")]
    MediaMachineMismatch(&'static str),
}

/// Archive kind (`"state"` or `"media-only"`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SaveKind {
    State,
    MediaOnly,
}

/// Normalized game image identity (`game.sha256`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameIdentity {
    pub sha256: String,
}

/// Supported in-game media kinds in the container media envelope.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MediaKind {
    Eeprom4k,
    Eeprom16k,
    Sram256k,
    Flash1m,
    ControllerPak,
}

impl MediaKind {
    pub const fn expected_cart_name(self) -> Option<&'static str> {
        match self {
            Self::Eeprom4k | Self::Eeprom16k => Some("media/cart.eep"),
            Self::Sram256k => Some("media/cart.sra"),
            Self::Flash1m => Some("media/cart.fla"),
            Self::ControllerPak => None,
        }
    }

    pub const fn expected_cart_size(self) -> Option<u64> {
        match self {
            Self::Eeprom4k => Some(512),
            Self::Eeprom16k => Some(2048),
            Self::Sram256k => Some(32 * 1024),
            Self::Flash1m => Some(128 * 1024),
            Self::ControllerPak => None,
        }
    }

    pub const fn from_cart_chip(chip: CartridgeChipKind) -> Option<Self> {
        match chip {
            CartridgeChipKind::None => None,
            CartridgeChipKind::Eeprom4k => Some(Self::Eeprom4k),
            CartridgeChipKind::Eeprom16k => Some(Self::Eeprom16k),
            CartridgeChipKind::Sram256k => Some(Self::Sram256k),
            CartridgeChipKind::Flash1m => Some(Self::Flash1m),
        }
    }

    pub const fn to_cart_chip(self) -> Option<CartridgeChipKind> {
        match self {
            Self::Eeprom4k => Some(CartridgeChipKind::Eeprom4k),
            Self::Eeprom16k => Some(CartridgeChipKind::Eeprom16k),
            Self::Sram256k => Some(CartridgeChipKind::Sram256k),
            Self::Flash1m => Some(CartridgeChipKind::Flash1m),
            Self::ControllerPak => None,
        }
    }
}

/// One entry in `manifest.media`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaDescriptor {
    pub name: String,
    pub kind: MediaKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub banks: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_bank: Option<u8>,
    pub size: u64,
    pub sha256: String,
}

/// Machine payload descriptor in `manifest.machine` (implies member `machine.bin`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineDescriptor {
    pub format: u32,
    pub size: u64,
    pub sha256: String,
}

/// Mod-profile receipt (`R`) and simulation policy (`S`) digests (Spec R4 §5.3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModProfilePolicy {
    pub receipt_sha256: String,
    pub simulation_policy_sha256: String,
}

/// Reference to the 340-byte `extension.bin` member when a WASM extension is armed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionCheckpointRef {
    pub size: u64,
    pub sha256: String,
}

/// Session policy data in `manifest.session` (Spec R4 §5.3).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_rules_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub memory_rules_fired_sequences: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mod_profile: Option<ModProfilePolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extension_checkpoint: Option<ExtensionCheckpointRef>,
}

/// Descriptor for an optional member (`card.json` or `picture.rgba`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionalDescriptor {
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

/// Top-level `manifest.json` structure (Container format 1).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub container: u32,
    pub kind: SaveKind,
    pub save_id: String,
    pub revision: u64,
    pub game: GameIdentity,
    #[serde(default)]
    pub media: Vec<MediaDescriptor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<MachineDescriptor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionPolicy>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub optional: Vec<OptionalDescriptor>,
}

/// Optional player-facing card metadata (`card.json`, capped at 64 KiB).
/// Records NO user name, path, machine name, or build commit (R4 §5.5).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Card {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub play_time_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_instant: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_instant: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overshoot_delta: Option<u64>,
}

/// Raw 160x120 RGBA8 picture (`picture.rgba`, exact 76,800 bytes per R4 §5.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Picture {
    rgba: Vec<u8>,
}

impl Picture {
    pub fn try_new(rgba: Vec<u8>) -> Result<Self, ManifestError> {
        if rgba.len() != PICTURE_RGBA_BYTES {
            return Err(ManifestError::InvalidField {
                field: "picture.rgba",
                reason: "picture must be exactly 160x120 RGBA8 (76800 bytes)",
            });
        }
        Ok(Self { rgba })
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.rgba
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.rgba
    }
}

/// Check that `s` is a valid 64-character lowercase hexadecimal SHA-256 digest.
pub fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Check that `s` is a safe portable identifier (printable ASCII, 1..=128 chars, no slashes).
pub fn is_valid_save_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.'))
}

impl Manifest {
    /// Parse and validate `manifest.json` using strict JSON checks (bounded size,
    /// bounded depth, unique object keys, unknown keys ignored).
    pub fn parse_json(bytes: &[u8]) -> Result<Self, ManifestError> {
        validate_json_strict(bytes, MAX_MANIFEST_BYTES, MAX_JSON_DEPTH)?;
        // First peek container number so a future container with new required fields
        // still reports `UnsupportedContainer` rather than a generic syntax error.
        let raw_value: serde_json::Value =
            serde_json::from_slice(bytes).map_err(|e| ManifestError::JsonSyntax(e.to_string()))?;
        let Some(obj) = raw_value.as_object() else {
            return Err(ManifestError::InvalidField {
                field: "manifest",
                reason: "root JSON value must be an object",
            });
        };
        let Some(container_u64) = obj.get("container").and_then(|v| v.as_u64()) else {
            return Err(ManifestError::InvalidField {
                field: "container",
                reason: "missing or non-integer container version",
            });
        };
        let container = u32::try_from(container_u64).map_err(|_| ManifestError::InvalidField {
            field: "container",
            reason: "container version out of u32 range",
        })?;
        if container != CONTAINER_FORMAT {
            return Err(ManifestError::UnsupportedContainer {
                found: container,
                supported: CONTAINER_FORMAT,
            });
        }
        let manifest: Self =
            serde_json::from_value(raw_value).map_err(|e| ManifestError::JsonSyntax(e.to_string()))?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Serialize `manifest.json` deterministically, refusing if it exceeds the limit.
    pub fn to_json_bytes(&self) -> Result<Vec<u8>, ManifestError> {
        self.validate()?;
        let bytes =
            serde_json::to_vec_pretty(self).map_err(|e| ManifestError::JsonSyntax(e.to_string()))?;
        if bytes.len() > MAX_MANIFEST_BYTES {
            return Err(ManifestError::SizeExceedsLimit {
                len: bytes.len(),
                limit: MAX_MANIFEST_BYTES,
            });
        }
        Ok(bytes)
    }

    /// Validate all structural, naming, size, and SHA-256 format invariants.
    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.container != CONTAINER_FORMAT {
            return Err(ManifestError::UnsupportedContainer {
                found: self.container,
                supported: CONTAINER_FORMAT,
            });
        }
        if !is_valid_save_id(&self.save_id) {
            return Err(ManifestError::InvalidField {
                field: "save_id",
                reason: "must be 1..=128 ASCII identifier characters",
            });
        }
        if self.revision == 0 {
            return Err(ManifestError::InvalidField {
                field: "revision",
                reason: "revision must be >= 1",
            });
        }
        if !is_valid_sha256_hex(&self.game.sha256) {
            return Err(ManifestError::InvalidField {
                field: "game.sha256",
                reason: "must be 64 lowercase hex characters",
            });
        }

        match self.kind {
            SaveKind::State => {
                let Some(machine) = &self.machine else {
                    return Err(ManifestError::InvalidField {
                        field: "machine",
                        reason: "state archive must include a machine descriptor",
                    });
                };
                if machine.format == 0 || machine.size == 0 {
                    return Err(ManifestError::InvalidField {
                        field: "machine",
                        reason: "machine format and size must be nonzero",
                    });
                }
                if !is_valid_sha256_hex(&machine.sha256) {
                    return Err(ManifestError::InvalidField {
                        field: "machine.sha256",
                        reason: "must be 64 lowercase hex characters",
                    });
                }
            }
            SaveKind::MediaOnly => {
                if self.machine.is_some() {
                    return Err(ManifestError::InvalidField {
                        field: "machine",
                        reason: "media-only archive must not contain a machine descriptor",
                    });
                }
                if self.media.is_empty() {
                    return Err(ManifestError::InvalidField {
                        field: "media",
                        reason: "media-only archive must declare at least one medium",
                    });
                }
            }
        }

        // Validate media descriptors (unique canonical names, exact sizes, valid ports/banks).
        let mut seen_media = BTreeSet::new();
        let mut seen_cart = false;
        let mut seen_ports = [false; 4];
        for m in &self.media {
            if !seen_media.insert(m.name.as_str()) {
                return Err(ManifestError::InvalidField {
                    field: "media.name",
                    reason: "duplicate media entry name",
                });
            }
            if !is_valid_sha256_hex(&m.sha256) {
                return Err(ManifestError::InvalidField {
                    field: "media.sha256",
                    reason: "must be 64 lowercase hex characters",
                });
            }
            match m.kind {
                MediaKind::Eeprom4k | MediaKind::Eeprom16k | MediaKind::Sram256k | MediaKind::Flash1m => {
                    if seen_cart {
                        return Err(ManifestError::InvalidField {
                            field: "media",
                            reason: "at most one cartridge save medium may be declared",
                        });
                    }
                    seen_cart = true;
                    let expected_name = m.kind.expected_cart_name().expect("cart kind");
                    let expected_size = m.kind.expected_cart_size().expect("cart kind");
                    if m.name != expected_name {
                        return Err(ManifestError::InvalidField {
                            field: "media.name",
                            reason: "cartridge media name does not match chip kind",
                        });
                    }
                    if m.size != expected_size {
                        return Err(ManifestError::InvalidField {
                            field: "media.size",
                            reason: "cartridge media size does not match chip kind",
                        });
                    }
                    if m.port.is_some() || m.banks.is_some() || m.active_bank.is_some() {
                        return Err(ManifestError::InvalidField {
                            field: "media",
                            reason: "cartridge media must not specify controller pak fields",
                        });
                    }
                }
                MediaKind::ControllerPak => {
                    let Some(port) = m.port else {
                        return Err(ManifestError::InvalidField {
                            field: "media.port",
                            reason: "controller-pak entry must specify port 1..=4",
                        });
                    };
                    if !(1..=4).contains(&port) {
                        return Err(ManifestError::InvalidField {
                            field: "media.port",
                            reason: "controller-pak port must be in 1..=4",
                        });
                    }
                    let expected_name = format!("media/pak{port}.mpk");
                    if m.name != expected_name {
                        return Err(ManifestError::InvalidField {
                            field: "media.name",
                            reason: "controller-pak name must be media/pak<port>.mpk",
                        });
                    }
                    if seen_ports[(port - 1) as usize] {
                        return Err(ManifestError::InvalidField {
                            field: "media.port",
                            reason: "duplicate controller-pak port",
                        });
                    }
                    seen_ports[(port - 1) as usize] = true;
                    let Some(banks) = m.banks else {
                        return Err(ManifestError::InvalidField {
                            field: "media.banks",
                            reason: "controller-pak entry must specify banks",
                        });
                    };
                    if !matches!(banks, 1 | 2 | 4 | 8 | 16) {
                        return Err(ManifestError::InvalidField {
                            field: "media.banks",
                            reason: "controller-pak banks must be 1, 2, 4, 8, or 16",
                        });
                    }
                    let Some(active_bank) = m.active_bank else {
                        return Err(ManifestError::InvalidField {
                            field: "media.active_bank",
                            reason: "controller-pak entry must specify active_bank",
                        });
                    };
                    if active_bank >= banks {
                        return Err(ManifestError::InvalidField {
                            field: "media.active_bank",
                            reason: "active_bank must be < banks",
                        });
                    }
                    let expected_size = u64::from(banks) * (CONTROLLER_PAK_BANK_BYTES as u64);
                    if m.size != expected_size {
                        return Err(ManifestError::InvalidField {
                            field: "media.size",
                            reason: "controller-pak size must equal banks * 32768",
                        });
                    }
                }
            }
        }

        // Validate optional members (only card.json and picture.rgba).
        let mut seen_opt = BTreeSet::new();
        for opt in &self.optional {
            if !seen_opt.insert(opt.name.as_str()) {
                return Err(ManifestError::InvalidField {
                    field: "optional.name",
                    reason: "duplicate optional member descriptor",
                });
            }
            if !is_valid_sha256_hex(&opt.sha256) {
                return Err(ManifestError::InvalidField {
                    field: "optional.sha256",
                    reason: "must be 64 lowercase hex characters",
                });
            }
            match opt.name.as_str() {
                "card.json" => {
                    if opt.size == 0 || opt.size > MAX_CARD_BYTES as u64 {
                        return Err(ManifestError::InvalidField {
                            field: "optional.size",
                            reason: "card.json size must be in 1..=65536",
                        });
                    }
                }
                "picture.rgba" => {
                    if opt.size != PICTURE_RGBA_BYTES as u64 {
                        return Err(ManifestError::InvalidField {
                            field: "optional.size",
                            reason: "picture.rgba size must be exactly 76800 bytes",
                        });
                    }
                }
                _ => {
                    return Err(ManifestError::InvalidField {
                        field: "optional.name",
                        reason: "unknown optional member name",
                    });
                }
            }
        }

        // Validate session policy if present.
        if let Some(session) = &self.session {
            if let Some(d) = &session.memory_rules_digest {
                if !is_valid_sha256_hex(d) {
                    return Err(ManifestError::InvalidField {
                        field: "session.memory_rules_digest",
                        reason: "must be 64 lowercase hex characters",
                    });
                }
            } else if !session.memory_rules_fired_sequences.is_empty() {
                return Err(ManifestError::InvalidField {
                    field: "session.memory_rules_fired_sequences",
                    reason: "fired sequences require memory_rules_digest",
                });
            }
            if !session
                .memory_rules_fired_sequences
                .windows(2)
                .all(|w| w[0] < w[1])
            {
                return Err(ManifestError::InvalidField {
                    field: "session.memory_rules_fired_sequences",
                    reason: "fired sequences must be strictly ascending and unique",
                });
            }
            if let Some(mp) = &session.mod_profile {
                if !is_valid_sha256_hex(&mp.receipt_sha256)
                    || !is_valid_sha256_hex(&mp.simulation_policy_sha256)
                {
                    return Err(ManifestError::InvalidField {
                        field: "session.mod_profile",
                        reason: "mod_profile digests must be 64 lowercase hex characters",
                    });
                }
            }
            if let Some(ext) = &session.extension_checkpoint {
                if session.mod_profile.is_none() {
                    return Err(ManifestError::InvalidField {
                        field: "session.extension_checkpoint",
                        reason: "extension_checkpoint requires mod_profile",
                    });
                }
                if ext.size != EXTENSION_CHECKPOINT_BYTES as u64 {
                    return Err(ManifestError::InvalidField {
                        field: "session.extension_checkpoint.size",
                        reason: "extension.bin must be exactly 340 bytes",
                    });
                }
                if !is_valid_sha256_hex(&ext.sha256) {
                    return Err(ManifestError::InvalidField {
                        field: "session.extension_checkpoint.sha256",
                        reason: "must be 64 lowercase hex characters",
                    });
                }
            }
        }

        Ok(())
    }

    /// Cross-check that a state manifest's media envelope matches the chip,
    /// ports, bank counts, and active banks declared inside `machine` (R3 §7.3).
    pub fn validate_matches_machine(&self, machine: &v26::Machine) -> Result<(), ManifestError> {
        let expected_cart = MediaKind::from_cart_chip(machine.cart.chip_kind);
        let declared_cart = self
            .media
            .iter()
            .find(|m| m.kind != MediaKind::ControllerPak)
            .map(|m| m.kind);
        if expected_cart != declared_cart {
            return Err(ManifestError::MediaMachineMismatch(
                "cartridge chip kind in manifest.media disagrees with machine.cart.chip_kind",
            ));
        }

        for (idx, port_entry) in machine.ports.ports.iter().enumerate() {
            let port_num = (idx + 1) as u8;
            let declared_pak = self
                .media
                .iter()
                .find(|m| m.kind == MediaKind::ControllerPak && m.port == Some(port_num));
            match (port_entry.pak, declared_pak) {
                (None, None) => {}
                (Some(meta), Some(desc)) => {
                    if desc.banks != Some(meta.bank_count) || desc.active_bank != Some(meta.active_bank) {
                        return Err(ManifestError::MediaMachineMismatch(
                            "controller pak banks/active_bank in manifest.media disagree with machine.ports",
                        ));
                    }
                }
                _ => {
                    return Err(ManifestError::MediaMachineMismatch(
                        "controller pak presence in manifest.media disagrees with machine.ports",
                    ));
                }
            }
        }

        Ok(())
    }
}

impl Card {
    /// Parse `card.json` strictly (bounded to 64 KiB, unique keys, depth <= 16).
    pub fn parse_json(bytes: &[u8]) -> Result<Self, ManifestError> {
        validate_json_strict(bytes, MAX_CARD_BYTES, MAX_JSON_DEPTH)?;
        serde_json::from_slice(bytes).map_err(|e| ManifestError::JsonSyntax(e.to_string()))
    }

    /// Serialize `card.json`, refusing over-long title/note rather than silently truncating.
    pub fn to_json_bytes(&self) -> Result<Vec<u8>, ManifestError> {
        let bytes =
            serde_json::to_vec_pretty(self).map_err(|e| ManifestError::JsonSyntax(e.to_string()))?;
        if bytes.len() > MAX_CARD_BYTES {
            return Err(ManifestError::SizeExceedsLimit {
                len: bytes.len(),
                limit: MAX_CARD_BYTES,
            });
        }
        Ok(bytes)
    }
}

// ---------------------------------------------------------------------------
// Strict RFC 8259 JSON structural pre-validator: enforces size limit, nesting
// depth limit, and unique keys within every JSON object before serde runs.
// ---------------------------------------------------------------------------

pub fn validate_json_strict(
    bytes: &[u8],
    max_bytes: usize,
    max_depth: usize,
) -> Result<(), ManifestError> {
    if bytes.len() > max_bytes {
        return Err(ManifestError::SizeExceedsLimit {
            len: bytes.len(),
            limit: max_bytes,
        });
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|e| ManifestError::JsonSyntax(format!("invalid UTF-8: {e}")))?;
    let mut parser = StrictJsonScanner {
        bytes: text.as_bytes(),
        pos: 0,
        max_depth,
    };
    parser.skip_ws();
    parser.scan_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(ManifestError::JsonSyntax("trailing bytes after JSON value".into()));
    }
    Ok(())
}

struct StrictJsonScanner<'a> {
    bytes: &'a [u8],
    pos: usize,
    max_depth: usize,
}

impl<'a> StrictJsonScanner<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn expect_byte(&mut self, expected: u8) -> Result<(), ManifestError> {
        match self.peek() {
            Some(b) if b == expected => {
                self.pos += 1;
                Ok(())
            }
            _ => Err(ManifestError::JsonSyntax(format!(
                "expected '{}' at byte {}",
                expected as char, self.pos
            ))),
        }
    }

    fn scan_value(&mut self, depth: usize) -> Result<(), ManifestError> {
        if depth > self.max_depth {
            return Err(ManifestError::DepthExceedsLimit(self.max_depth));
        }
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.scan_object(depth + 1),
            Some(b'[') => self.scan_array(depth + 1),
            Some(b'"') => {
                let _ = self.scan_string()?;
                Ok(())
            }
            Some(b't') => self.scan_literal(b"true"),
            Some(b'f') => self.scan_literal(b"false"),
            Some(b'n') => self.scan_literal(b"null"),
            Some(b'-' | b'0'..=b'9') => self.scan_number(),
            _ => Err(ManifestError::JsonSyntax(format!(
                "unexpected token at byte {}",
                self.pos
            ))),
        }
    }

    fn scan_object(&mut self, depth: usize) -> Result<(), ManifestError> {
        if depth > self.max_depth {
            return Err(ManifestError::DepthExceedsLimit(self.max_depth));
        }
        self.expect_byte(b'{')?;
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(());
        }
        let mut keys = BTreeSet::new();
        loop {
            self.skip_ws();
            let key = self.scan_string()?;
            if !keys.insert(key.clone()) {
                return Err(ManifestError::DuplicateKey(key));
            }
            self.skip_ws();
            self.expect_byte(b':')?;
            self.scan_value(depth)?;
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(());
                }
                _ => {
                    return Err(ManifestError::JsonSyntax(format!(
                        "expected ',' or '}}' at byte {}",
                        self.pos
                    )));
                }
            }
        }
    }

    fn scan_array(&mut self, depth: usize) -> Result<(), ManifestError> {
        if depth > self.max_depth {
            return Err(ManifestError::DepthExceedsLimit(self.max_depth));
        }
        self.expect_byte(b'[')?;
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(());
        }
        loop {
            self.scan_value(depth)?;
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(());
                }
                _ => {
                    return Err(ManifestError::JsonSyntax(format!(
                        "expected ',' or ']' at byte {}",
                        self.pos
                    )));
                }
            }
        }
    }

    fn scan_string(&mut self) -> Result<String, ManifestError> {
        let start = self.pos;
        self.expect_byte(b'"')?;
        while let Some(b) = self.peek() {
            self.pos += 1;
            if b == b'"' {
                let slice = std::str::from_utf8(&self.bytes[start..self.pos])
                    .map_err(|e| ManifestError::JsonSyntax(e.to_string()))?;
                // Decode escape sequences accurately so `"\u0061"` and `"a"` collide as duplicate keys.
                return serde_json::from_str::<String>(slice)
                    .map_err(|e| ManifestError::JsonSyntax(e.to_string()));
            }
            if b == b'\\' {
                if self.pos >= self.bytes.len() {
                    return Err(ManifestError::JsonSyntax("unterminated escape".into()));
                }
                self.pos += 1;
            } else if b < 0x20 {
                return Err(ManifestError::JsonSyntax("unescaped control character".into()));
            }
        }
        Err(ManifestError::JsonSyntax("unterminated string".into()))
    }

    fn scan_literal(&mut self, lit: &[u8]) -> Result<(), ManifestError> {
        let end = self.pos.saturating_add(lit.len());
        if self.bytes.get(self.pos..end) == Some(lit) {
            self.pos = end;
            Ok(())
        } else {
            Err(ManifestError::JsonSyntax(format!(
                "invalid literal at byte {}",
                self.pos
            )))
        }
    }

    fn scan_number(&mut self) -> Result<(), ManifestError> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => {
                return Err(ManifestError::JsonSyntax(format!(
                    "invalid number at byte {start}"
                )));
            }
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(ManifestError::JsonSyntax(format!(
                    "invalid fraction at byte {}",
                    self.pos
                )));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(ManifestError::JsonSyntax(format!(
                    "invalid exponent at byte {}",
                    self.pos
                )));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        Ok(())
    }
}

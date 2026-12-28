//! Deterministic 340-byte extension checkpoint codec and rolling SHA-256 event
//! digest chaining (Tier 3 M4.3).
//!
//! Wire layout (big-endian, exact 340 bytes):
//! - `version: u8 = 1` (1 byte)
//! - `extension_digest: [u8; 32]` (`E`, 32 bytes)
//! - `vi_ordinal: u64` (8 bytes BE)
//! - `poll_ordinal: u64` (8 bytes BE)
//! - `polls_since_vi: u8` (1 byte, `<= 64`)
//! - `event_digest: [u8; 32]` (32 bytes)
//! - `fired_effect_mask: u16` (2 bytes BE)
//! - `state_words: [u32; 64]` (256 bytes BE)

use sha2::{Digest, Sha256};

use super::{ExtensionEmittedEffect, ExtensionEventKind, MAX_POLLS_PER_VI, STATE_WORDS};

/// Checkpoint encoding format version (must be 1).
pub const EXTENSION_CHECKPOINT_VERSION: u8 = 1;

/// Exact fixed byte length of an encoded [`ExtensionCheckpoint`].
pub const EXTENSION_CHECKPOINT_LEN: usize = 1 + 32 + 8 + 8 + 1 + 32 + 2 + (STATE_WORDS * 4);

const _: () = assert!(EXTENSION_CHECKPOINT_LEN == 340);

/// Typed decode/validation error for [`ExtensionCheckpoint`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ExtensionCheckpointError {
    #[error("extension checkpoint length {actual} does not equal {EXTENSION_CHECKPOINT_LEN}")]
    InvalidLength { actual: usize },
    #[error("invalid extension checkpoint version {found} (expected {EXTENSION_CHECKPOINT_VERSION})")]
    InvalidVersion { found: u8 },
    #[error("extension checkpoint polls_since_vi {count} exceeds limit {MAX_POLLS_PER_VI}")]
    PollsSinceViOutOfRange { count: u8 },
    #[error("extension checkpoint ordinal exceeds i64::MAX")]
    OrdinalOutOfRange,
    #[error("extension checkpoint digest E does not match live extension")]
    ExtensionDigestMismatch,
    #[error("extension checkpoint fired_effect_mask {mask:#06x} contains bits outside allowed write-once mask {allowed:#06x}")]
    ImpossibleFiredEffectMask { mask: u16, allowed: u16 },
}

/// Complete, deterministic, host-owned state of an armed WASM extension.
///
/// Contains zero interpreter internals, pointers, or unbounded logs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExtensionCheckpoint {
    pub version: u8,
    pub extension_digest: [u8; 32],
    pub vi_ordinal: u64,
    pub poll_ordinal: u64,
    pub polls_since_vi: u8,
    pub event_digest: [u8; 32],
    pub fired_effect_mask: u16,
    pub state_words: [u32; STATE_WORDS],
}

impl ExtensionCheckpoint {
    /// Initial zeroed checkpoint for a freshly armed extension with digest `E`.
    pub const fn initial(extension_digest: [u8; 32]) -> Self {
        Self {
            version: EXTENSION_CHECKPOINT_VERSION,
            extension_digest,
            vi_ordinal: 0,
            poll_ordinal: 0,
            polls_since_vi: 0,
            event_digest: [0u8; 32],
            fired_effect_mask: 0,
            state_words: [0u32; STATE_WORDS],
        }
    }

    /// Encode into the exact 340-byte big-endian wire representation.
    pub fn encode(&self) -> [u8; EXTENSION_CHECKPOINT_LEN] {
        let mut out = [0u8; EXTENSION_CHECKPOINT_LEN];
        out[0] = self.version;
        out[1..33].copy_from_slice(&self.extension_digest);
        out[33..41].copy_from_slice(&self.vi_ordinal.to_be_bytes());
        out[41..49].copy_from_slice(&self.poll_ordinal.to_be_bytes());
        out[49] = self.polls_since_vi;
        out[50..82].copy_from_slice(&self.event_digest);
        out[82..84].copy_from_slice(&self.fired_effect_mask.to_be_bytes());
        let mut cursor = 84;
        for word in self.state_words {
            out[cursor..cursor + 4].copy_from_slice(&word.to_be_bytes());
            cursor += 4;
        }
        debug_assert_eq!(cursor, EXTENSION_CHECKPOINT_LEN);
        out
    }

    /// Decode and structurally validate a 340-byte big-endian checkpoint.
    pub fn decode(bytes: &[u8]) -> Result<Self, ExtensionCheckpointError> {
        if bytes.len() != EXTENSION_CHECKPOINT_LEN {
            return Err(ExtensionCheckpointError::InvalidLength {
                actual: bytes.len(),
            });
        }
        let version = bytes[0];
        if version != EXTENSION_CHECKPOINT_VERSION {
            return Err(ExtensionCheckpointError::InvalidVersion { found: version });
        }
        let extension_digest: [u8; 32] = bytes[1..33].try_into().unwrap();
        let vi_ordinal = u64::from_be_bytes(bytes[33..41].try_into().unwrap());
        let poll_ordinal = u64::from_be_bytes(bytes[41..49].try_into().unwrap());
        let polls_since_vi = bytes[49];
        if polls_since_vi > MAX_POLLS_PER_VI {
            return Err(ExtensionCheckpointError::PollsSinceViOutOfRange {
                count: polls_since_vi,
            });
        }
        if i64::try_from(vi_ordinal).is_err() || i64::try_from(poll_ordinal).is_err() {
            return Err(ExtensionCheckpointError::OrdinalOutOfRange);
        }
        let event_digest: [u8; 32] = bytes[50..82].try_into().unwrap();
        let fired_effect_mask = u16::from_be_bytes(bytes[82..84].try_into().unwrap());
        let mut state_words = [0u32; STATE_WORDS];
        for (i, slot) in state_words.iter_mut().enumerate() {
            let offset = 84 + i * 4;
            *slot = u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap());
        }
        Ok(Self {
            version,
            extension_digest,
            vi_ordinal,
            poll_ordinal,
            polls_since_vi,
            event_digest,
            fired_effect_mask,
            state_words,
        })
    }

    /// Validate against a live extension's digest `E` and legal `WriteOnce` bitmask.
    pub fn validate_against(
        &self,
        expected_extension_digest: [u8; 32],
        allowed_write_once_mask: u16,
    ) -> Result<(), ExtensionCheckpointError> {
        if self.version != EXTENSION_CHECKPOINT_VERSION {
            return Err(ExtensionCheckpointError::InvalidVersion {
                found: self.version,
            });
        }
        if self.extension_digest != expected_extension_digest {
            return Err(ExtensionCheckpointError::ExtensionDigestMismatch);
        }
        if self.polls_since_vi > MAX_POLLS_PER_VI {
            return Err(ExtensionCheckpointError::PollsSinceViOutOfRange {
                count: self.polls_since_vi,
            });
        }
        if i64::try_from(self.vi_ordinal).is_err() || i64::try_from(self.poll_ordinal).is_err() {
            return Err(ExtensionCheckpointError::OrdinalOutOfRange);
        }
        if (self.fired_effect_mask & !allowed_write_once_mask) != 0 {
            return Err(ExtensionCheckpointError::ImpossibleFiredEffectMask {
                mask: self.fired_effect_mask,
                allowed: allowed_write_once_mask,
            });
        }
        Ok(())
    }
}

/// Deterministic event payload hashed into the rolling event digest chain.
pub enum EventDigestPayload<'a> {
    ViCells(&'a [u16]),
    PollPads([u64; 4]),
}

/// Chain SHA-256 over:
/// `(previous_digest, kind_byte, ordinal_u64be, cycle_u64be, payload, optional emitted u16be pair, all 64 state words u32be)`.
pub fn chain_event_digest(
    previous_digest: [u8; 32],
    kind: ExtensionEventKind,
    ordinal: u64,
    cycle: u64,
    payload: EventDigestPayload<'_>,
    emitted: Option<ExtensionEmittedEffect>,
    next_state: &[u32; STATE_WORDS],
) -> [u8; 32] {
    let mut sha = Sha256::new();
    sha.update(previous_digest);
    sha.update([kind.wire_tag()]);
    sha.update(ordinal.to_be_bytes());
    sha.update(cycle.to_be_bytes());
    match payload {
        EventDigestPayload::ViCells(cells) => {
            let count = u32::try_from(cells.len()).expect("validated cell count fits u32");
            sha.update(count.to_be_bytes());
            for &val in cells {
                sha.update(val.to_be_bytes());
            }
        }
        EventDigestPayload::PollPads(pads) => {
            for pad in pads {
                sha.update(pad.to_be_bytes());
            }
        }
    }
    match emitted {
        None => sha.update([0u8]),
        Some(effect) => {
            sha.update([1u8]);
            sha.update(effect.effect_id.to_be_bytes());
            sha.update(effect.value.to_be_bytes());
        }
    }
    for &word in next_state {
        sha.update(word.to_be_bytes());
    }
    sha.finalize().into()
}

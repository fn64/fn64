//! Mod-profile save-state policy (`R`, `S`) and active `WriteOnce` sequence
//! validation for save-state slots and undo/redo history.

use std::collections::BTreeSet;

use super::{SlotMeta, StateFileError};

/// Profile receipt `R` and simulation policy `S` bound into save-state metadata
/// flag bit 5 (`FLAG_MOD_PROFILE`) when a mod profile is active.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ModProfileStatePolicy {
    /// Canonical `fn64.mod.receipt.v1` SHA-256 (`R`).
    pub receipt_sha256: [u8; 32],
    /// Canonical `fn64.mod.sim.v1` SHA-256 (`S`).
    pub simulation_policy_sha256: [u8; 32],
}

/// Live session save-state policy passed explicitly through [`super::StateSlots`]
/// and [`super::UndoRing`] owners.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SaveStatePolicy {
    /// Present only when a mod profile is active. Unprofiled sessions leave
    /// this `None` and produce bit-identical v2 headers with bit 5 clear.
    pub mod_profile: Option<ModProfileStatePolicy>,
    /// When `Some`, restricts restored `memory_rules_fired_sequences` strictly
    /// to the active enabled `WriteOnce` rule sequence numbers in the live
    /// rule group.
    pub active_write_once_sequences: Option<BTreeSet<u64>>,
    /// Present only when a WASM extension (`fn64.mod-profile.v2`) is armed.
    /// Unarmed sessions leave this `None` and omit bit 6 for zero wire delta.
    pub extension_digest: Option<[u8; 32]>,
}

impl SaveStatePolicy {
    pub fn with_mod_profile(mut self, policy: ModProfileStatePolicy) -> Self {
        self.mod_profile = Some(policy);
        self
    }

    pub fn with_active_write_once_sequences(mut self, seqs: BTreeSet<u64>) -> Self {
        self.active_write_once_sequences = Some(seqs);
        self
    }

    pub fn with_extension_digest(mut self, extension_digest: [u8; 32]) -> Self {
        self.extension_digest = Some(extension_digest);
        self
    }
}

/// Validate `meta` against the live simulation memory-rule digest and explicit
/// [`SaveStatePolicy`]:
/// - Both-sided presence and equality of `mod_profile` (`R` and `S`),
/// - Equality of `memory_rules_digest` with the live M1 simulation digest,
/// - `memory_rules_fired_sequences` strictly sorted and unique, empty when no
///   simulation rules are active, and restricted to `active_write_once_sequences`
///   when known.
pub fn validate_slot_meta_policy(
    meta: &SlotMeta,
    live_rules_digest: Option<[u8; 32]>,
    policy: &SaveStatePolicy,
) -> Result<(), StateFileError> {
    if meta.mod_profile != policy.mod_profile {
        return Err(StateFileError::ModProfileMismatch);
    }
    if meta.memory_rules_digest != live_rules_digest {
        return Err(StateFileError::MemoryRulesMismatch);
    }
    if !meta
        .memory_rules_fired_sequences
        .windows(2)
        .all(|pair| pair[0] < pair[1])
    {
        return Err(StateFileError::MemoryRulesMismatch);
    }
    if live_rules_digest.is_none() && !meta.memory_rules_fired_sequences.is_empty() {
        return Err(StateFileError::MemoryRulesMismatch);
    }
    if let Some(allowed) = &policy.active_write_once_sequences {
        if meta
            .memory_rules_fired_sequences
            .iter()
            .any(|seq| !allowed.contains(seq))
        {
            return Err(StateFileError::MemoryRulesMismatch);
        }
    }
    super::extension::validate_extension_checkpoint_policy(
        meta.extension_checkpoint.as_ref(),
        policy.extension_digest,
        false,
    )?;
    Ok(())
}

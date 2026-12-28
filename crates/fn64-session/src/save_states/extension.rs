//! Tier 3 M4.3 save-state extension checkpoint (`FLAG_EXTENSION_CHECKPOINT`,
//! bit 6, exact 340 bytes) policy validation and restore preparation.

pub use fn64_abi::extension::{
    ExtensionCheckpoint, ExtensionCheckpointError, PreparedExtensionRestore,
    EXTENSION_CHECKPOINT_LEN, EXTENSION_CHECKPOINT_VERSION,
};

use super::{SaveStatePolicy, SlotMeta, StateFileError};

/// Validate a saved [`ExtensionCheckpoint`] against the expected `E` digest
/// from [`SaveStatePolicy`] (and optionally against the live installed
/// simulation-thread extension driver and its live confirmed data/executable
/// ranges).
pub fn validate_extension_checkpoint_policy(
    saved: Option<&ExtensionCheckpoint>,
    expected_extension_digest: Option<[u8; 32]>,
    check_live: bool,
) -> Result<(), StateFileError> {
    if check_live {
        let live_digest = fn64_abi::extension::active_extension_digest();
        if live_digest != expected_extension_digest {
            return Err(StateFileError::ExtensionMismatch);
        }
    }
    match (saved, expected_extension_digest) {
        (None, None) => Ok(()),
        (Some(cp), Some(expected)) => {
            if cp.extension_digest != expected {
                return Err(StateFileError::ExtensionMismatch);
            }
            if check_live {
                fn64_abi::extension::validate_checkpoint_for_live(cp)
                    .map_err(|_| StateFileError::ExtensionMismatch)?;
            }
            Ok(())
        }
        (Some(_), None) | (None, Some(_)) => Err(StateFileError::ExtensionMismatch),
    }
}

/// Prepare and validate an [`ExtensionCheckpoint`] from `meta` against `policy`
/// and the live installed extension driver BEFORE settling or mutating the
/// machine.
pub fn prepare_extension_restore_from_meta(
    meta: &SlotMeta,
    policy: &SaveStatePolicy,
) -> Result<Option<PreparedExtensionRestore>, StateFileError> {
    validate_extension_checkpoint_policy(
        meta.extension_checkpoint.as_ref(),
        policy.extension_digest,
        true,
    )?;
    match meta.extension_checkpoint {
        Some(cp) => {
            let prepared = fn64_abi::extension::prepare_checkpoint_restore(cp)
                .map_err(|_| StateFileError::ExtensionMismatch)?;
            Ok(Some(prepared))
        }
        None => Ok(None),
    }
}

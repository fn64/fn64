//! Ordered, digest-pinned soft-patch stack executor (`BPS | IPS | VCDIFF`).
//!
//! Applies a declared sequence of patches strictly in order against a single
//! normalized big-endian `.z64` base ROM image, checking:
//! - source digest before step 0,
//! - per-step input SHA-256 precondition,
//! - per-step patch payload SHA-256 and magic vs declared format,
//! - no duplicate patch digests across the stack,
//! - per-step canonical `.z64` output validation (non-swapped magic, 4-byte
//!   alignment, <= 64 MiB),
//! - no per-step no-op and no return to any earlier image digest,
//! - cumulative patch-byte and decoded-output-byte ceilings before expansion,
//! - final output SHA-256 agreement (including `source == output` when empty).

use std::collections::HashSet;

use sha2::{Digest, Sha256};

use crate::{
    apply_soft_patch_to_image, detect_patch_format, NormalizedRomImage, PatchError, PatchFormat,
    RomByteOrder,
};

/// Default M2 limit: maximum number of patch steps in one ordered stack.
pub const DEFAULT_MAX_STACK_PATCHES: usize = 32;
/// Default M2 limit: maximum cumulative patch payload bytes (256 MiB).
pub const DEFAULT_MAX_STACK_PATCH_BYTES: u64 = 256 * 1024 * 1024;
/// Default M2 limit: maximum cumulative decoded output bytes across steps (512 MiB).
pub const DEFAULT_MAX_STACK_OUTPUT_BYTES: u64 = 512 * 1024 * 1024;

/// Configurable resource ceilings for ordered patch stack execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PatchStackLimits {
    pub max_steps: usize,
    pub max_total_patch_bytes: u64,
    pub max_total_output_bytes: u64,
}

impl Default for PatchStackLimits {
    fn default() -> Self {
        Self {
            max_steps: DEFAULT_MAX_STACK_PATCHES,
            max_total_patch_bytes: DEFAULT_MAX_STACK_PATCH_BYTES,
            max_total_output_bytes: DEFAULT_MAX_STACK_OUTPUT_BYTES,
        }
    }
}

/// One declared step in an ordered patch stack.
#[derive(Debug, Clone, Copy)]
pub struct PatchStackStep<'a> {
    pub format: PatchFormat,
    pub patch_bytes: &'a [u8],
    pub expected_patch_sha256: [u8; 32],
    pub expected_input_sha256: [u8; 32],
    pub expected_output_sha256: [u8; 32],
}

/// Verified per-step provenance receipt emitted by [`apply_patch_stack`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchStackStepReceipt {
    pub step_index: usize,
    pub format: PatchFormat,
    pub input_sha256: [u8; 32],
    pub input_len: usize,
    pub patch_sha256: [u8; 32],
    pub patch_len: usize,
    pub output_sha256: [u8; 32],
    pub output_len: usize,
    pub source_verified_by_patch: bool,
}

/// Verified result of applying an ordered patch stack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchStackResult {
    pub source_order: RomByteOrder,
    pub source_sha256: [u8; 32],
    pub source_len: usize,
    pub image: NormalizedRomImage,
    pub final_sha256: [u8; 32],
    pub steps: Vec<PatchStackStepReceipt>,
}

/// Loud, deterministic failure from ordered patch stack verification/execution.
#[derive(Debug, thiserror::Error)]
pub enum PatchStackError {
    #[error("too many patches in stack ({count} exceeds limit {limit})")]
    TooManySteps { count: usize, limit: usize },
    #[error(
        "source ROM digest mismatch: expected {}, got {}",
        encode_hex(expected),
        encode_hex(actual)
    )]
    SourceDigestMismatch {
        expected: [u8; 32],
        actual: [u8; 32],
    },
    #[error(
        "empty patch stack requires output digest {} to equal source digest {}",
        encode_hex(expected_output),
        encode_hex(source_sha256)
    )]
    EmptyStackOutputMismatch {
        source_sha256: [u8; 32],
        expected_output: [u8; 32],
    },
    #[error(
        "patch step {step_index}: input digest mismatch (expected {}, current image is {})",
        encode_hex(expected),
        encode_hex(actual)
    )]
    StepInputDigestMismatch {
        step_index: usize,
        expected: [u8; 32],
        actual: [u8; 32],
    },
    #[error(
        "patch step {step_index}: cumulative patch bytes ({total_bytes}) exceeds limit {limit_bytes}"
    )]
    CumulativePatchBytesExceeded {
        step_index: usize,
        total_bytes: u64,
        limit_bytes: u64,
    },
    #[error(
        "patch step {step_index}: patch payload digest mismatch (expected {}, got {})",
        encode_hex(expected),
        encode_hex(actual)
    )]
    PatchPayloadDigestMismatch {
        step_index: usize,
        expected: [u8; 32],
        actual: [u8; 32],
    },
    #[error(
        "patch step {step_index}: duplicate patch digest {} already applied in stack",
        encode_hex(patch_sha256)
    )]
    DuplicatePatchDigest {
        step_index: usize,
        patch_sha256: [u8; 32],
    },
    #[error(
        "patch step {step_index}: declared format {declared} does not match detected magic {detected}"
    )]
    FormatMismatch {
        step_index: usize,
        declared: PatchFormat,
        detected: PatchFormat,
    },
    #[error("patch step {step_index}: {source}")]
    StepApplyFailed {
        step_index: usize,
        #[source]
        source: PatchError,
    },
    #[error(
        "patch step {step_index}: cumulative decoded output bytes ({total_bytes}) exceeds limit {limit_bytes}"
    )]
    CumulativeOutputBytesExceeded {
        step_index: usize,
        total_bytes: u64,
        limit_bytes: u64,
    },
    #[error(
        "patch step {step_index}: output digest mismatch (expected {}, got {})",
        encode_hex(expected),
        encode_hex(actual)
    )]
    StepOutputDigestMismatch {
        step_index: usize,
        expected: [u8; 32],
        actual: [u8; 32],
    },
    #[error(
        "patch step {step_index}: derived image {} returns to an earlier image in the stack",
        encode_hex(image_sha256)
    )]
    ReturnedToEarlierImage {
        step_index: usize,
        image_sha256: [u8; 32],
    },
    #[error(
        "final patched ROM digest mismatch: expected {}, got {}",
        encode_hex(expected),
        encode_hex(actual)
    )]
    FinalDigestMismatch {
        expected: [u8; 32],
        actual: [u8; 32],
    },
}

fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

fn encode_hex(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

/// Apply an ordered, digest-pinned patch stack against `source`, validating
/// every step precondition, payload digest, declared magic, cumulative cap,
/// non-revisitation invariant, and final output digest.
pub fn apply_patch_stack(
    source: &NormalizedRomImage,
    expected_source_sha256: [u8; 32],
    expected_final_sha256: [u8; 32],
    steps: &[PatchStackStep<'_>],
    limits: PatchStackLimits,
) -> Result<PatchStackResult, PatchStackError> {
    if steps.len() > limits.max_steps {
        return Err(PatchStackError::TooManySteps {
            count: steps.len(),
            limit: limits.max_steps,
        });
    }

    let source_sha256 = sha256_bytes(&source.bytes);
    if source_sha256 != expected_source_sha256 {
        return Err(PatchStackError::SourceDigestMismatch {
            expected: expected_source_sha256,
            actual: source_sha256,
        });
    }

    if steps.is_empty() {
        if expected_final_sha256 != source_sha256 {
            return Err(PatchStackError::EmptyStackOutputMismatch {
                source_sha256,
                expected_output: expected_final_sha256,
            });
        }
        return Ok(PatchStackResult {
            source_order: source.source_order,
            source_sha256,
            source_len: source.bytes.len(),
            image: source.clone(),
            final_sha256: source_sha256,
            steps: Vec::new(),
        });
    }

    let mut current_image = source.clone();
    let mut current_sha256 = source_sha256;
    let mut seen_patches: HashSet<[u8; 32]> = HashSet::with_capacity(steps.len());
    let mut seen_images: HashSet<[u8; 32]> = HashSet::with_capacity(steps.len() + 1);
    seen_images.insert(source_sha256);

    let mut total_patch_bytes: u64 = 0;
    let mut total_output_bytes: u64 = 0;
    let mut receipts = Vec::with_capacity(steps.len());

    for (step_index, step) in steps.iter().enumerate() {
        if current_sha256 != step.expected_input_sha256 {
            return Err(PatchStackError::StepInputDigestMismatch {
                step_index,
                expected: step.expected_input_sha256,
                actual: current_sha256,
            });
        }

        let next_patch_total = total_patch_bytes.saturating_add(step.patch_bytes.len() as u64);
        if next_patch_total > limits.max_total_patch_bytes {
            return Err(PatchStackError::CumulativePatchBytesExceeded {
                step_index,
                total_bytes: next_patch_total,
                limit_bytes: limits.max_total_patch_bytes,
            });
        }
        total_patch_bytes = next_patch_total;

        let actual_patch_sha256 = sha256_bytes(step.patch_bytes);
        if actual_patch_sha256 != step.expected_patch_sha256 {
            return Err(PatchStackError::PatchPayloadDigestMismatch {
                step_index,
                expected: step.expected_patch_sha256,
                actual: actual_patch_sha256,
            });
        }

        if !seen_patches.insert(actual_patch_sha256) {
            return Err(PatchStackError::DuplicatePatchDigest {
                step_index,
                patch_sha256: actual_patch_sha256,
            });
        }

        let detected = detect_patch_format(step.patch_bytes).map_err(|source| {
            PatchStackError::StepApplyFailed { step_index, source }
        })?;
        if detected != step.format {
            return Err(PatchStackError::FormatMismatch {
                step_index,
                declared: step.format,
                detected,
            });
        }

        let input_len = current_image.bytes.len();
        let patched = apply_soft_patch_to_image(&current_image, step.patch_bytes).map_err(
            |source| PatchStackError::StepApplyFailed { step_index, source },
        )?;

        let output_len = patched.image.bytes.len();
        let next_output_total = total_output_bytes.saturating_add(output_len as u64);
        if next_output_total > limits.max_total_output_bytes {
            return Err(PatchStackError::CumulativeOutputBytesExceeded {
                step_index,
                total_bytes: next_output_total,
                limit_bytes: limits.max_total_output_bytes,
            });
        }
        total_output_bytes = next_output_total;

        let derived_sha256 = sha256_bytes(&patched.image.bytes);
        if derived_sha256 != step.expected_output_sha256 {
            return Err(PatchStackError::StepOutputDigestMismatch {
                step_index,
                expected: step.expected_output_sha256,
                actual: derived_sha256,
            });
        }

        if !seen_images.insert(derived_sha256) {
            return Err(PatchStackError::ReturnedToEarlierImage {
                step_index,
                image_sha256: derived_sha256,
            });
        }

        receipts.push(PatchStackStepReceipt {
            step_index,
            format: detected,
            input_sha256: current_sha256,
            input_len,
            patch_sha256: actual_patch_sha256,
            patch_len: step.patch_bytes.len(),
            output_sha256: derived_sha256,
            output_len,
            source_verified_by_patch: patched.provenance.source_verified_by_patch,
        });

        current_image = patched.image;
        current_sha256 = derived_sha256;
    }

    if current_sha256 != expected_final_sha256 {
        return Err(PatchStackError::FinalDigestMismatch {
            expected: expected_final_sha256,
            actual: current_sha256,
        });
    }

    Ok(PatchStackResult {
        source_order: source.source_order,
        source_sha256,
        source_len: source.bytes.len(),
        image: current_image,
        final_sha256: current_sha256,
        steps: receipts,
    })
}

#[cfg(test)]
mod tests;

//! Ordered, digest-pinned soft-patch stack executor (`BPS | IPS | VCDIFF`).
//!
//! Applies a declared sequence of patches strictly in order against a single
//! normalized big-endian `.z64` base ROM image, checking:
//! - source digest before step 0,
//! - per-step input SHA-256 precondition,
//! - per-step patch payload SHA-256 and magic vs declared format,
//! - no duplicate patch digests across the stack,
//! - per-step canonical `.z64` output validation (non-swapped magic, 4-byte
//!   alignment, <= 128 MiB),
//! - no per-step no-op and no return to any earlier image digest,
//! - cumulative patch-byte and decoded-output-byte ceilings before expansion,
//! - final output SHA-256 agreement (including `source == output` when empty).

use std::collections::HashSet;

use sha2::{Digest, Sha256};

use crate::patch::{apply_soft_patch_to_image_with_cap, VcdiffReason};
use crate::{
    detect_patch_format, NormalizedRomImage, PatchError, PatchFormat, RomByteOrder, MAX_ROM_BYTES,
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

/// Stateful ordered patch-stack runner that validates and executes one step at
/// a time without retaining previous patch payloads in memory, enforcing
/// remaining cumulative patch and output budgets BEFORE decoding each step.
pub struct PatchStackRunner {
    source_order: RomByteOrder,
    source_sha256: [u8; 32],
    source_len: usize,
    limits: PatchStackLimits,
    current_image: NormalizedRomImage,
    current_sha256: [u8; 32],
    seen_patches: HashSet<[u8; 32]>,
    seen_images: HashSet<[u8; 32]>,
    total_patch_bytes: u64,
    total_output_bytes: u64,
    receipts: Vec<PatchStackStepReceipt>,
}

impl PatchStackRunner {
    pub fn new(
        source: &NormalizedRomImage,
        expected_source_sha256: [u8; 32],
        limits: PatchStackLimits,
    ) -> Result<Self, PatchStackError> {
        let source_sha256 = sha256_bytes(&source.bytes);
        if source_sha256 != expected_source_sha256 {
            return Err(PatchStackError::SourceDigestMismatch {
                expected: expected_source_sha256,
                actual: source_sha256,
            });
        }
        let mut seen_images = HashSet::new();
        seen_images.insert(source_sha256);
        Ok(Self {
            source_order: source.source_order,
            source_sha256,
            source_len: source.bytes.len(),
            limits,
            current_image: source.clone(),
            current_sha256: source_sha256,
            seen_patches: HashSet::new(),
            seen_images,
            total_patch_bytes: 0,
            total_output_bytes: 0,
            receipts: Vec::new(),
        })
    }

    /// Remaining cumulative patch payload budget in bytes before the next step.
    pub fn remaining_patch_bytes(&self) -> u64 {
        self.limits
            .max_total_patch_bytes
            .saturating_sub(self.total_patch_bytes)
    }

    /// Remaining cumulative decoded output budget in bytes before the next step.
    pub fn remaining_output_bytes(&self) -> u64 {
        self.limits
            .max_total_output_bytes
            .saturating_sub(self.total_output_bytes)
    }

    /// Current step count executed so far.
    pub fn completed_steps(&self) -> usize {
        self.receipts.len()
    }

    /// Execute one patch step, enforcing step cap, input digest, patch cap,
    /// patch digest, duplicate check, format match, and remaining output cap
    /// BEFORE decoding the step.
    pub fn apply_step(
        &mut self,
        step: PatchStackStep<'_>,
    ) -> Result<&PatchStackStepReceipt, PatchStackError> {
        let step_index = self.receipts.len();
        if step_index >= self.limits.max_steps {
            return Err(PatchStackError::TooManySteps {
                count: step_index + 1,
                limit: self.limits.max_steps,
            });
        }

        if self.current_sha256 != step.expected_input_sha256 {
            return Err(PatchStackError::StepInputDigestMismatch {
                step_index,
                expected: step.expected_input_sha256,
                actual: self.current_sha256,
            });
        }

        let next_patch_total = self
            .total_patch_bytes
            .saturating_add(step.patch_bytes.len() as u64);
        if next_patch_total > self.limits.max_total_patch_bytes {
            return Err(PatchStackError::CumulativePatchBytesExceeded {
                step_index,
                total_bytes: next_patch_total,
                limit_bytes: self.limits.max_total_patch_bytes,
            });
        }
        self.total_patch_bytes = next_patch_total;

        let actual_patch_sha256 = sha256_bytes(step.patch_bytes);
        if actual_patch_sha256 != step.expected_patch_sha256 {
            return Err(PatchStackError::PatchPayloadDigestMismatch {
                step_index,
                expected: step.expected_patch_sha256,
                actual: actual_patch_sha256,
            });
        }

        if !self.seen_patches.insert(actual_patch_sha256) {
            return Err(PatchStackError::DuplicatePatchDigest {
                step_index,
                patch_sha256: actual_patch_sha256,
            });
        }

        let detected = detect_patch_format(step.patch_bytes)
            .map_err(|source| PatchStackError::StepApplyFailed { step_index, source })?;
        if detected != step.format {
            return Err(PatchStackError::FormatMismatch {
                step_index,
                declared: step.format,
                detected,
            });
        }

        let remaining_output = self.remaining_output_bytes();
        if remaining_output == 0 {
            return Err(PatchStackError::CumulativeOutputBytesExceeded {
                step_index,
                total_bytes: self.total_output_bytes.saturating_add(1),
                limit_bytes: self.limits.max_total_output_bytes,
            });
        }
        let step_output_cap = remaining_output.min(MAX_ROM_BYTES as u64) as usize;

        let input_len = self.current_image.bytes.len();
        let patched =
            apply_soft_patch_to_image_with_cap(&self.current_image, step.patch_bytes, step_output_cap)
                .map_err(|source| match &source {
                    PatchError::OutputExceedsLimit { target_bytes, .. }
                        if self.total_output_bytes.saturating_add(*target_bytes)
                            > self.limits.max_total_output_bytes =>
                    {
                        PatchStackError::CumulativeOutputBytesExceeded {
                            step_index,
                            total_bytes: self.total_output_bytes.saturating_add(*target_bytes),
                            limit_bytes: self.limits.max_total_output_bytes,
                        }
                    }
                    PatchError::Vcdiff(detail)
                        if detail.reason == VcdiffReason::SummedOutputExceedsLimit
                            && step_output_cap < MAX_ROM_BYTES =>
                    {
                        PatchStackError::CumulativeOutputBytesExceeded {
                            step_index,
                            total_bytes: self.limits.max_total_output_bytes.saturating_add(1),
                            limit_bytes: self.limits.max_total_output_bytes,
                        }
                    }
                    _ => PatchStackError::StepApplyFailed { step_index, source },
                })?;

        let output_len = patched.image.bytes.len();
        let next_output_total = self.total_output_bytes.saturating_add(output_len as u64);
        if next_output_total > self.limits.max_total_output_bytes {
            return Err(PatchStackError::CumulativeOutputBytesExceeded {
                step_index,
                total_bytes: next_output_total,
                limit_bytes: self.limits.max_total_output_bytes,
            });
        }
        self.total_output_bytes = next_output_total;

        let derived_sha256 = sha256_bytes(&patched.image.bytes);
        if derived_sha256 != step.expected_output_sha256 {
            return Err(PatchStackError::StepOutputDigestMismatch {
                step_index,
                expected: step.expected_output_sha256,
                actual: derived_sha256,
            });
        }

        if !self.seen_images.insert(derived_sha256) {
            return Err(PatchStackError::ReturnedToEarlierImage {
                step_index,
                image_sha256: derived_sha256,
            });
        }

        self.receipts.push(PatchStackStepReceipt {
            step_index,
            format: detected,
            input_sha256: self.current_sha256,
            input_len,
            patch_sha256: actual_patch_sha256,
            patch_len: step.patch_bytes.len(),
            output_sha256: derived_sha256,
            output_len,
            source_verified_by_patch: patched.provenance.source_verified_by_patch,
        });

        self.current_image = patched.image;
        self.current_sha256 = derived_sha256;
        Ok(self.receipts.last().expect("just pushed receipt"))
    }

    pub fn finish(self, expected_final_sha256: [u8; 32]) -> Result<PatchStackResult, PatchStackError> {
        if self.receipts.is_empty() && expected_final_sha256 != self.source_sha256 {
            return Err(PatchStackError::EmptyStackOutputMismatch {
                source_sha256: self.source_sha256,
                expected_output: expected_final_sha256,
            });
        }
        if self.current_sha256 != expected_final_sha256 {
            return Err(PatchStackError::FinalDigestMismatch {
                expected: expected_final_sha256,
                actual: self.current_sha256,
            });
        }
        Ok(PatchStackResult {
            source_order: self.source_order,
            source_sha256: self.source_sha256,
            source_len: self.source_len,
            image: self.current_image,
            final_sha256: self.current_sha256,
            steps: self.receipts,
        })
    }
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

    let mut runner = PatchStackRunner::new(source, expected_source_sha256, limits)?;
    for step in steps {
        runner.apply_step(PatchStackStep {
            format: step.format,
            patch_bytes: step.patch_bytes,
            expected_patch_sha256: step.expected_patch_sha256,
            expected_input_sha256: step.expected_input_sha256,
            expected_output_sha256: step.expected_output_sha256,
        })?;
    }
    runner.finish(expected_final_sha256)
}

#[cfg(test)]
mod tests;

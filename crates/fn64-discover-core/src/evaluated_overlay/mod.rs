//! Bounded evaluated-overlay admission for Stage A.
//!
//! Four clean-room mechanisms share the same [`EvaluatedOverlayV1`] output and
//! guarded generation-catalog path:
//! - [`paired_section`]: IPL3 interval initializer joined to a captured o32
//!   two-stream raw-DEFLATE descriptor loader.
//! - [`captured_pi_dma`]: captured-caller constant-argument calls to CFG-verified
//!   `boot` cartridge-ROM PI-DMA read wrappers (supporting shared-slot
//!   multi-generation overlays via `RawPhysicalRomCopyV1`).
//! - [`rnc1_loader`]: selector-driven `boot` PI-DMA + blocking `osRecvMesg` +
//!   `RNC\x01` format-checked compressed overlay loader verified against a
//!   bounded guest-decoder execution probe and clean-room RNC method 1 decoder.
//! - [`self_materialize_bss`]: pure two-run fill-independent deterministic
//!   evaluation of a physical section-recipe overlay that materializes
//!   executable code into its own `.bss` and invokes it after cache maintenance.

pub(crate) mod boot_stage2;
mod captured_pi_dma;
mod paired_section;
mod rnc1_loader;
pub(crate) mod self_materialize_bss;

use crate::boot_capture::BootCaptureBankV1;
use crate::materialized_image::MaterializedImageEvaluationV1;
use crate::{FactDb, NormalizedRom};

pub use boot_stage2::{admit_boot_stage2_evaluated_overlays_v1, BootStage2AdmissionV1};
pub use rnc1_loader::{admit_boot_rnc1_evaluated_overlays_v1, BootRnc1AdmissionV1};
pub use self_materialize_bss::admit_overlay_bss_self_materialized_overlays_v1;

pub fn admit_evaluated_overlays_v1(
    rom: &NormalizedRom,
    facts: &mut FactDb,
    boot_start: u32,
    boot: &[u8],
    captures: &[BootCaptureBankV1],
) -> Result<Vec<EvaluatedOverlayV1>, String> {
    let paired = paired_section::admit_evaluated_overlays_v1(rom, facts, boot_start, boot, captures)?;
    if !paired.is_empty() {
        return Ok(paired);
    }
    captured_pi_dma::admit_captured_pi_dma_overlays_v1(rom, facts, boot_start, boot, captures)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvaluatedOverlayV1 {
    pub(crate) bank: String,
    pub(crate) caller: String,
    pub(crate) caller_digest: String,
    pub(crate) start: u32,
    pub(crate) text_end: u32,
    pub(crate) bss_end: u32,
    pub(crate) image: MaterializedImageEvaluationV1,
}

impl EvaluatedOverlayV1 {
    pub fn input(&self) -> crate::snapshot::MaterializedBankInput<'_> {
        crate::snapshot::MaterializedBankInput {
            bank: &self.bank,
            va_start: self.start,
            bytes: &self.image.bytes()[..(self.text_end - self.start) as usize],
            seed_roots: &[],
        }
    }

    pub fn bank(&self) -> &str {
        &self.bank
    }

    pub fn start(&self) -> u32 {
        self.start
    }

    pub fn text_end(&self) -> u32 {
        self.text_end
    }

    pub fn bss_end(&self) -> u32 {
        self.bss_end
    }

    /// Physical RDRAM span `[phys_start, phys_end)` backing `[start, bss_end)`.
    ///
    /// Direct-mapped KSEG0/KSEG1 overlays derive their physical span directly
    /// from `[start, bss_end)`. TLB-mapped (`KUSEG`/`KSEG2`) overlays are
    /// admitted ONLY when the receipt's own evaluator explicitly proves
    /// `output_phys_start` (re-verified by `rederive_materialized_image_v1`).
    pub fn physical_span(&self) -> Option<std::ops::Range<u32>> {
        let len = self.bss_end.checked_sub(self.start)?;
        if len == 0 || !self.start.is_multiple_of(4) || !self.bss_end.is_multiple_of(4) {
            return None;
        }
        if let Some(direct) =
            crate::hardware_address::direct_mapped_physical_span(self.start, self.bss_end)
        {
            if direct.end as usize > fn64_cpu_runtime::RDRAM_LEN {
                return None;
            }
            if let crate::facts::MaterializationEvaluatorV1::BootStage2SelfMaterializeV1 {
                output_phys_start: Some(phys),
                ..
            } = self.image.receipt().evaluator
            {
                if phys != direct.start {
                    return None;
                }
            }
            return Some(direct);
        }
        match self.image.receipt().evaluator {
            crate::facts::MaterializationEvaluatorV1::BootStage2SelfMaterializeV1 {
                output_va_start,
                output_va_end,
                output_phys_start: Some(phys_start),
                ..
            } if output_va_start == self.start
                && output_va_end == self.bss_end
                && phys_start.is_multiple_of(4) =>
            {
                let phys_end = phys_start.checked_add(len)?;
                (phys_end as usize <= fn64_cpu_runtime::RDRAM_LEN).then_some(phys_start..phys_end)
            }
            _ => None,
        }
    }
}

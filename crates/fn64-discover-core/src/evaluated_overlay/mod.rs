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
}

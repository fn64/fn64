//! Bounded evaluated-overlay admission for Stage A.
//!
//! Two clean-room mechanisms share the same [`EvaluatedOverlayV1`] output and
//! guarded generation-catalog path:
//! - [`paired_section`]: IPL3 interval initializer joined to a captured o32
//!   two-stream raw-DEFLATE descriptor loader.
//! - [`rnc1_loader`]: selector-driven `boot` PI-DMA + blocking `osRecvMesg` +
//!   `RNC\x01` format-checked compressed overlay loader verified against a
//!   bounded guest-decoder execution probe and clean-room RNC method 1 decoder.

mod paired_section;
mod rnc1_loader;

use crate::materialized_image::MaterializedImageEvaluationV1;

pub use paired_section::admit_evaluated_overlays_v1;
pub use rnc1_loader::{admit_boot_rnc1_evaluated_overlays_v1, BootRnc1AdmissionV1};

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

//! Pure ROM discovery: everything a boot needs that the image alone decides.

use std::collections::HashSet;

use crate::bindings::{discover_bindings, DiscoveredBindings, KernelPlan};
use crate::context::tv_type_of;
use crate::elf_boot::{ElfBoot, ElfBootError};
use fn64_abi::recompiled::BootstrapImportErrorV1;
use fn64_discover_core::banks::{BootBankDiscovery, BOOT_BANK};
pub(crate) use fn64_discover_core::elf_boot::BootBank;
use fn64_discover_core::facts::{Fact, FactDb};
use fn64_discover_core::host_bindings::{
    discover_guest_thread_globals, guest_only_kernel_routines, CartridgeSaveInference,
    InferredCartridgeSave,
};
use fn64_discover_core::rom::RomRejectReason;
use fn64_runtime::{SaveType, TvType};
use sha2::{Digest, Sha256};

/// Why an image cannot become a session.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("cartridge image exceeds the {0}-byte limit")]
    RomTooLarge(usize),
    #[error("normalize rom: {0}")]
    Rom(#[from] RomRejectReason),
    #[error("soft-patch rom: {0}")]
    Patch(#[from] fn64_rom_intake::PatchError),
    /// The image's IPL3 or boot copy is not one discovery can prove.
    #[error("boot bank open: {0}")]
    BootBankOpen(String),
    /// The IPL3 is unknown and the ELF executable in the ROM cannot be booted.
    #[error("ELF boot: {0}")]
    Elf(#[from] ElfBootError),
    #[error("generated runner belongs to another ROM")]
    GeneratedProgramMismatch,
    #[error("generated runner provenance mismatch: {0}")]
    GeneratedProvenanceMismatch(String),
    #[error("invalid mod profile provenance: {0}")]
    InvalidProfileProvenance(String),
    #[error("generated runner clock {artifact:?} differs from engine clock {engine:?}")]
    GeneratedClockMismatch {
        artifact: fn64_runtime::TimingRevision,
        engine: fn64_runtime::TimingRevision,
    },
    #[error("exact caches cannot run {0}, which goes past them")]
    ExactCachesNeedSteps(&'static str),
    #[error("{stage}: {source}")]
    Bootstrap {
        stage: &'static str,
        source: BootstrapImportErrorV1,
    },
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DiscoverOptions {
    /// Prefix of discovery's stderr evidence lines; `None` keeps it quiet.
    pub log_tag: Option<&'static str>,
    /// Diagnostic: keep host shims when discovery binds a whole kernel core
    /// (docs/DESIGN.md, "Discovery-driven boots").
    pub host_kernel: bool,
}

/// Validated provenance for a mod-profiled session (`B`, `D`, `R`, `S`, and
/// ordered patch-stack step receipts), mutually exclusive with legacy single
/// [`fn64_rom_intake::PatchProvenance`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModProfileProvenance {
    source_sha256: [u8; 32],
    derived_sha256: [u8; 32],
    receipt_sha256: [u8; 32],
    simulation_policy_sha256: [u8; 32],
    steps: Vec<fn64_rom_intake::PatchStackStepReceipt>,
}

impl ModProfileProvenance {
    /// Validate adjacency, non-revisitation, duplicate patch exclusion, and
    /// final identity without panicking on malformed input.
    pub fn try_new(
        source_sha256: [u8; 32],
        derived_sha256: [u8; 32],
        receipt_sha256: [u8; 32],
        simulation_policy_sha256: [u8; 32],
        steps: Vec<fn64_rom_intake::PatchStackStepReceipt>,
    ) -> Result<Self, SessionError> {
        if steps.is_empty() {
            if source_sha256 != derived_sha256 {
                return Err(SessionError::InvalidProfileProvenance(
                    "empty patch stack requires source digest to equal derived digest".into(),
                ));
            }
            return Ok(Self {
                source_sha256,
                derived_sha256,
                receipt_sha256,
                simulation_policy_sha256,
                steps,
            });
        }

        let mut expected_in = source_sha256;
        let mut seen_patches = HashSet::with_capacity(steps.len());
        let mut seen_images = HashSet::with_capacity(steps.len() + 1);
        seen_images.insert(source_sha256);

        for (idx, step) in steps.iter().enumerate() {
            if step.step_index != idx {
                return Err(SessionError::InvalidProfileProvenance(format!(
                    "step {idx} has non-contiguous step_index {}",
                    step.step_index
                )));
            }
            if step.input_sha256 != expected_in {
                return Err(SessionError::InvalidProfileProvenance(format!(
                    "step {idx} input digest does not match previous image digest"
                )));
            }
            if step.input_sha256 == step.output_sha256 {
                return Err(SessionError::InvalidProfileProvenance(format!(
                    "step {idx} is a no-op patch"
                )));
            }
            if !seen_patches.insert(step.patch_sha256) {
                return Err(SessionError::InvalidProfileProvenance(format!(
                    "step {idx} duplicates an earlier patch digest"
                )));
            }
            if !seen_images.insert(step.output_sha256) {
                return Err(SessionError::InvalidProfileProvenance(format!(
                    "step {idx} returns to an earlier image digest"
                )));
            }
            expected_in = step.output_sha256;
        }

        if expected_in != derived_sha256 {
            return Err(SessionError::InvalidProfileProvenance(
                "final patch step output digest does not match derived digest".into(),
            ));
        }

        Ok(Self {
            source_sha256,
            derived_sha256,
            receipt_sha256,
            simulation_policy_sha256,
            steps,
        })
    }

    pub const fn source_sha256(&self) -> [u8; 32] {
        self.source_sha256
    }

    pub const fn derived_sha256(&self) -> [u8; 32] {
        self.derived_sha256
    }

    pub const fn receipt_sha256(&self) -> [u8; 32] {
        self.receipt_sha256
    }

    pub const fn simulation_policy_sha256(&self) -> [u8; 32] {
        self.simulation_policy_sha256
    }

    pub fn steps(&self) -> &[fn64_rom_intake::PatchStackStepReceipt] {
        &self.steps
    }

    /// Re-verify chain invariants and confirm `derived_sha256` matches the
    /// active normalized ROM image digest.
    pub fn verify_for_rom(&self, rom_sha256: [u8; 32]) -> Result<(), SessionError> {
        if self.derived_sha256 != rom_sha256 {
            return Err(SessionError::InvalidProfileProvenance(
                "mod-profile derived digest does not match effective ROM digest".into(),
            ));
        }
        Self::try_new(
            self.source_sha256,
            self.derived_sha256,
            self.receipt_sha256,
            self.simulation_policy_sha256,
            self.steps.clone(),
        )?;
        Ok(())
    }
}

/// Typed provenance binding verified before executing a generated native runner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GeneratedProvenance {
    /// Unpatched base ROM (neither soft patch nor mod profile active).
    BaseRom,
    /// Single soft-patch provenance (`source -> patch -> derived`).
    SoftPatch {
        source_sha256: [u8; 32],
        patch_sha256: [u8; 32],
        derived_sha256: [u8; 32],
    },
    /// Validated mod-profile provenance (`B`, `D`, `R`, `S`).
    ModProfile {
        source_sha256: [u8; 32],
        derived_sha256: [u8; 32],
        receipt_sha256: [u8; 32],
        simulation_policy_sha256: [u8; 32],
    },
}

pub(crate) fn parse_sha256_hex(raw: &str) -> Option<[u8; 32]> {
    if raw.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (idx, chunk) in raw.as_bytes().chunks_exact(2).enumerate() {
        let hi = hex_nibble(chunk[0])?;
        let lo = hex_nibble(chunk[1])?;
        out[idx] = (hi << 4) | lo;
    }
    Some(out)
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// A cartridge image proven bootable, with its inferred device profile.
pub struct PreparedRom {
    pub(crate) rom: Vec<u8>,
    pub(crate) sha256: [u8; 32],
    /// The boot copy, or the ELF segment that holds the entry point.
    pub(crate) bank: BootBank,
    /// Set when an ELF executable boots instead of the IPL3 copy.
    pub(crate) elf: Option<ElfBoot>,
    pub(crate) cp0_handoff: crate::Cp0Handoff,
    pub(crate) tv_type: TvType,
    pub(crate) kernel: KernelPlan,
    pub(crate) flash_handle_vram: Option<u32>,
    pub(crate) running_thread_global: Option<u32>,
    pub(crate) save_inference: CartridgeSaveInference,
    pub(crate) profile: fn64_abi::BootDeviceProfile,
    pub(crate) log_tag: Option<&'static str>,
    pub(crate) patch_provenance: Option<fn64_rom_intake::PatchProvenance>,
    pub(crate) mod_profile_provenance: Option<ModProfileProvenance>,
}

impl PreparedRom {
    /// Discover a boot from `raw` cartridge bytes in any of the three
    /// standard byte orders.
    pub fn discover(raw: &[u8], options: DiscoverOptions) -> Result<Self, SessionError> {
        if raw.len() > fn64_rom_intake::MAX_ROM_BYTES {
            return Err(SessionError::RomTooLarge(fn64_rom_intake::MAX_ROM_BYTES));
        }
        let rom = fn64_discover_core::rom::normalize(raw)?;
        if let Some(elf) = ElfBoot::find(&rom.bytes) {
            let elf = elf?;
            let mut prepared =
                Self::from_boot_bank(rom.bytes, elf.entry_segment().clone(), options);
            prepared.elf = Some(elf);
            return Ok(prepared);
        }
        let mut db = FactDb::new();
        if let BootBankDiscovery::Open { reason } =
            fn64_discover_core::banks::discover_boot_bank(&rom, &mut db)
        {
            return Err(SessionError::BootBankOpen(format!("{reason:?}")));
        }
        let bank = db
            .proven_rom_mappings()
            .iter()
            .find_map(|fact| match fact {
                Fact::RomMapping {
                    bank,
                    rom_start,
                    rom_end,
                    va_start,
                    ..
                } if bank == BOOT_BANK => Some(BootBank {
                    rom_start: *rom_start,
                    rom_end: *rom_end,
                    va_start: *va_start,
                    decoded: None,
                }),
                _ => None,
            })
            .expect("a proven boot bank publishes its mapping");
        Ok(Self::from_boot_bank(rom.bytes, bank, options))
    }

    /// Normalize `raw_rom` (in any byte order or supported archive), apply
    /// `raw_patch` (BPS v1 or IPS) in memory, revalidate the derived `.z64`
    /// image, and run pure boot discovery on the derived image.
    pub fn discover_patched(
        raw_rom: &[u8],
        raw_patch: &[u8],
        options: DiscoverOptions,
    ) -> Result<Self, SessionError> {
        if matches!(
            fn64_rom_intake::detect_patch_format(raw_patch),
            Ok(fn64_rom_intake::PatchFormat::Vcdiff)
        ) {
            return Err(SessionError::Patch(
                fn64_rom_intake::PatchError::VcdiffRequiresProfile,
            ));
        }
        let source = fn64_rom_intake::ingest_rom_payload(raw_rom.to_vec())
            .map_err(fn64_rom_intake::PatchError::from)?;
        let patched = fn64_rom_intake::apply_soft_patch_to_image(&source, raw_patch)?;
        Self::from_patched_image(patched, options)
    }

    /// Run pure boot discovery on an already-patched canonical `.z64` image,
    /// retaining its [`fn64_rom_intake::PatchProvenance`] receipt.
    pub fn from_patched_image(
        patched: fn64_rom_intake::PatchedRomImage,
        options: DiscoverOptions,
    ) -> Result<Self, SessionError> {
        if let Some(tag) = options.log_tag {
            eprintln!("[{tag}] {}", patched.provenance.identity_preview());
        }
        let prepared = Self::discover(&patched.image.bytes, options)?;
        Ok(prepared.with_patch_provenance(patched.provenance))
    }

    /// Attach soft-patch provenance to a discovered ROM image.
    pub fn with_patch_provenance(
        mut self,
        provenance: fn64_rom_intake::PatchProvenance,
    ) -> Self {
        assert!(
            self.mod_profile_provenance.is_none(),
            "single-patch provenance is mutually exclusive with mod-profile provenance"
        );
        assert_eq!(
            self.sha256_hex(),
            provenance.derived_sha256,
            "patch provenance derived_sha256 must match PreparedRom image digest"
        );
        assert_ne!(
            provenance.derived_sha256, provenance.source_sha256,
            "patch provenance must represent a distinct derived ROM identity"
        );
        self.patch_provenance = Some(provenance);
        self
    }

    /// Attach validated mod-profile provenance (`B`, `D`, `R`, `S`, and ordered
    /// patch steps) to a discovered ROM image without panicking on mismatch.
    /// Mutually exclusive with single-patch provenance.
    pub fn try_with_mod_profile_provenance(
        mut self,
        provenance: ModProfileProvenance,
    ) -> Result<Self, SessionError> {
        if self.patch_provenance.is_some() {
            return Err(SessionError::InvalidProfileProvenance(
                "mod-profile provenance is mutually exclusive with single-patch provenance".into(),
            ));
        }
        if provenance.derived_sha256 != self.sha256 {
            return Err(SessionError::InvalidProfileProvenance(
                "mod-profile derived digest does not match PreparedRom image digest".into(),
            ));
        }
        self.mod_profile_provenance = Some(provenance);
        Ok(self)
    }

    /// Construct a `PreparedRom` directly from a synthetic boot bank for
    /// cross-crate shell tests (no IPL3 CRC required; zero game content).
    #[doc(hidden)]
    pub fn from_boot_bank_for_test(
        rom: Vec<u8>,
        rom_start: u32,
        rom_end: u32,
        va_start: u32,
        options: DiscoverOptions,
    ) -> Self {
        assert!(
            rom_start < rom_end
                && (rom_end as usize) <= rom.len()
                && (rom_end - rom_start).is_multiple_of(4),
            "invalid synthetic boot bank {rom_start:#x}..{rom_end:#x} in {} bytes",
            rom.len()
        );
        Self::from_boot_bank(
            rom,
            BootBank {
                rom_start,
                rom_end,
                va_start,
                decoded: None,
            },
            options,
        )
    }

    /// `rom` is normalized and covers `bank`.
    pub(crate) fn from_boot_bank(rom: Vec<u8>, bank: BootBank, options: DiscoverOptions) -> Self {
        let DiscoverOptions {
            log_tag,
            host_kernel,
        } = options;
        let boot_words: Vec<u32> = bank
            .bytes(&rom)
            .as_chunks::<4>()
            .0
            .iter()
            .map(|word| u32::from_be_bytes(*word))
            .collect();
        let DiscoveredBindings {
            kernel,
            flash_handle_vram,
            save_inference,
        } = discover_bindings(&rom, &boot_words, bank.va_start, host_kernel);
        let thread_globals = discover_guest_thread_globals(&boot_words, bank.va_start);
        let tv_type = tv_type_of(&rom);
        if let Some(tag) = log_tag {
            match &thread_globals {
                Ok(_) => eprintln!("[{tag}] running_thread_global=ok"),
                Err(error) => eprintln!("[{tag}] running_thread_global=err({error:?})"),
            }
            eprintln!(
                "[{tag}] guest_only_kernel_routines={:?}",
                guest_only_kernel_routines(&boot_words)
            );
            match &kernel {
                KernelPlan::Guest { reason, dropped } => {
                    eprintln!("[{tag}] kernel_authority=GuestKernel ({reason}; dropped {dropped})")
                }
                KernelPlan::Host { bindings } => eprintln!(
                    "[{tag}] kernel_authority=HostKernel ({} host bindings)",
                    bindings.len()
                ),
            }
            eprintln!("[{tag}] tv_type={tv_type:?}");
            eprintln!(
                "[{tag}] inferred_save_chip={:?} provenance={:?}",
                save_inference.chip, save_inference.provenance
            );
        }
        Self {
            sha256: Sha256::digest(&rom).into(),
            rom,
            bank,
            elf: None,
            cp0_handoff: crate::Cp0Handoff::default(),
            tv_type,
            kernel,
            flash_handle_vram,
            running_thread_global: thread_globals
                .ok()
                .map(|globals| globals.running_thread_vram),
            save_inference,
            profile: fn64_abi::BootDeviceProfile::for_cartridge_save(
                save_inference.chip.save_type(),
            ),
            log_tag,
            patch_provenance: None,
            mod_profile_provenance: None,
        }
    }

    /// Select the loader state for a diagnostic boot independently of discovery.
    #[must_use]
    pub fn with_cp0_handoff(mut self, handoff: crate::Cp0Handoff) -> Self {
        self.cp0_handoff = handoff;
        self
    }

    pub(crate) fn entry_pc(&self) -> u32 {
        self.elf.as_ref().map_or(self.bank.va_start, |elf| elf.entry)
    }

    pub(crate) fn entry_word(&self) -> u32 {
        let at = (self.entry_pc() - self.bank.va_start) as usize;
        u32::from_be_bytes(
            self.bank.bytes(&self.rom)[at..at + 4]
                .try_into()
                .expect("four bytes"),
        )
    }

    pub fn tv_type(&self) -> TvType {
        self.tv_type
    }

    /// The cartridge save device inferred from ROM-intrinsic static boot-bank
    /// evidence (FlashRAM, 4K/16K EEPROM, SRAM, or `None` when no save driver
    /// is present in the boot bank).
    pub fn inferred_save_type(&self) -> Option<SaveType> {
        self.profile.save_type()
    }

    /// Closed cartridge save chip inferred from the boot bank.
    pub fn inferred_save_chip(&self) -> InferredCartridgeSave {
        self.save_inference.chip
    }

    /// Inferred cartridge save chip together with its static provenance.
    pub fn save_inference(&self) -> CartridgeSaveInference {
        self.save_inference
    }

    /// Digest of the normalized image, which keys this game's save states.
    pub fn sha256(&self) -> [u8; 32] {
        self.sha256
    }

    /// Lowercase hex SHA-256 of the normalized image.
    pub fn sha256_hex(&self) -> String {
        self.sha256.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// The header's four-character cartridge id and region.
    pub fn cart_id(&self) -> String {
        String::from_utf8_lossy(&self.rom[0x3b..0x3f]).into_owned()
    }

    /// Whether the diagnostic host-kernel arm was elected.
    pub fn uses_host_kernel(&self) -> bool {
        matches!(self.kernel, KernelPlan::Host { .. })
    }

    /// Soft-patch provenance receipt if this session boots a derived image.
    pub fn patch_provenance(&self) -> Option<&fn64_rom_intake::PatchProvenance> {
        self.patch_provenance.as_ref()
    }

    /// True when this session boots a soft-patched derived ROM image.
    pub fn is_soft_patched(&self) -> bool {
        self.patch_provenance.is_some()
    }

    /// Validated mod-profile provenance receipt if this session runs under an
    /// active mod profile.
    pub fn mod_profile_provenance(&self) -> Option<&ModProfileProvenance> {
        self.mod_profile_provenance.as_ref()
    }

    /// True when this session runs under an active mod profile.
    pub fn is_mod_profiled(&self) -> bool {
        self.mod_profile_provenance.is_some()
    }

    /// Active provenance binding for native runner verification, keyed by the
    /// post-patch effective normalized ROM digest.
    pub fn generated_provenance(&self) -> Result<GeneratedProvenance, SessionError> {
        if let Some(prov) = &self.mod_profile_provenance {
            prov.verify_for_rom(self.sha256)?;
            return Ok(GeneratedProvenance::ModProfile {
                source_sha256: prov.source_sha256(),
                derived_sha256: prov.derived_sha256(),
                receipt_sha256: prov.receipt_sha256(),
                simulation_policy_sha256: prov.simulation_policy_sha256(),
            });
        }
        if let Some(prov) = &self.patch_provenance {
            let source_sha256 = parse_sha256_hex(&prov.source_sha256).ok_or_else(|| {
                SessionError::GeneratedProvenanceMismatch(
                    "invalid source digest in patch provenance".into(),
                )
            })?;
            let patch_sha256 = parse_sha256_hex(&prov.patch_sha256).ok_or_else(|| {
                SessionError::GeneratedProvenanceMismatch(
                    "invalid patch digest in patch provenance".into(),
                )
            })?;
            let derived_sha256 = parse_sha256_hex(&prov.derived_sha256).ok_or_else(|| {
                SessionError::GeneratedProvenanceMismatch(
                    "invalid derived digest in patch provenance".into(),
                )
            })?;
            if derived_sha256 != self.sha256 || derived_sha256 == source_sha256 {
                return Err(SessionError::GeneratedProvenanceMismatch(
                    "patch provenance derived digest does not match effective ROM".into(),
                ));
            }
            return Ok(GeneratedProvenance::SoftPatch {
                source_sha256,
                patch_sha256,
                derived_sha256,
            });
        }
        Ok(GeneratedProvenance::BaseRom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_discover_core::host_bindings::SaveChipInferenceProvenance;

    const VA: u32 = 0x8000_0400;
    const JR_RA: u32 = 0x03e0_0008;

    fn i_op(opcode: u32, rs: u32, rt: u32, imm: u16) -> u32 {
        (opcode << 26) | (rs << 21) | (rt << 16) | u32::from(imm)
    }
    fn addiu(rt: u32, rs: u32, imm: i16) -> u32 {
        i_op(0x09, rs, rt, imm as u16)
    }
    fn ori(rt: u32, rs: u32, imm: u16) -> u32 {
        i_op(0x0d, rs, rt, imm)
    }
    fn andi(rt: u32, rs: u32, imm: u16) -> u32 {
        i_op(0x0c, rs, rt, imm)
    }
    fn lui(rt: u32, imm: u16) -> u32 {
        i_op(0x0f, 0, rt, imm)
    }
    fn lhu(rt: u32, off: i16, rs: u32) -> u32 {
        i_op(0x25, rs, rt, off as u16)
    }
    fn lw(rt: u32, off: i16, rs: u32) -> u32 {
        i_op(0x23, rs, rt, off as u16)
    }
    fn sw(rt: u32, off: i16, rs: u32) -> u32 {
        i_op(0x2b, rs, rt, off as u16)
    }
    fn sb(rt: u32, off: i16, rs: u32) -> u32 {
        i_op(0x28, rs, rt, off as u16)
    }
    fn beq(rs: u32, rt: u32, off: i16) -> u32 {
        i_op(0x04, rs, rt, off as u16)
    }
    fn jal(target: u32) -> u32 {
        (0x03 << 26) | ((target & 0x0fff_ffff) >> 2)
    }

    fn prepared_from_words(words: &[u32]) -> PreparedRom {
        let mut rom = vec![0u8; 0x1000 + words.len() * 4];
        rom[0x3b..0x3f].copy_from_slice(b"NTSE");
        for (idx, word) in words.iter().enumerate() {
            rom[0x1000 + idx * 4..0x1000 + (idx + 1) * 4].copy_from_slice(&word.to_be_bytes());
        }
        PreparedRom::from_boot_bank_for_test(
            rom,
            0x1000,
            0x1000 + (words.len() as u32) * 4,
            VA,
            DiscoverOptions::default(),
        )
    }

    #[test]
    fn prepared_rom_infers_all_cartridge_save_types_without_sram_default() {
        // 1. No save driver -> None (never defaults to SramBanked).
        let none = prepared_from_words(&[0; 32]);
        assert_eq!(none.inferred_save_type(), None);
        assert_eq!(none.inferred_save_chip(), InferredCartridgeSave::None);
        assert_eq!(
            none.save_inference().provenance,
            SaveChipInferenceProvenance::NoBootBankSaveDriver
        );

        // 2. FlashRAM via osFlashInit.
        let flash = prepared_from_words(&[
            addiu(29, 29, -24),
            lui(8, 0xa800),
            beq(8, 0, 1),
            sw(8, 12, 4),
            addiu(9, 0, 8),
            sb(9, 4, 4),
            addiu(9, 0, 5),
            sb(9, 5, 4),
            addiu(9, 0, 0x0f),
            sb(9, 6, 4),
            addiu(9, 0, 2),
            sb(9, 7, 4),
            addiu(9, 0, 0x0c),
            sb(9, 8, 4),
            addiu(9, 0, 1),
            sb(9, 9, 4),
            JR_RA,
            addiu(29, 29, 24),
        ]);
        assert_eq!(flash.inferred_save_type(), Some(SaveType::FlashRam));

        // 3. SRAM via OSPiHandle.
        let sram = prepared_from_words(&[
            addiu(29, 29, -24),
            lui(8, 0xa800),
            sw(8, 12, 4),
            addiu(9, 0, 5),
            sb(9, 4, 4),
            sb(9, 5, 4),
            addiu(10, 0, 0x0d),
            sb(10, 6, 4),
            addiu(11, 0, 2),
            sb(11, 7, 4),
            addiu(12, 0, 0x0c),
            sb(12, 8, 4),
            addiu(13, 0, 1),
            sb(13, 9, 4),
            JR_RA,
            addiu(29, 29, 24),
        ]);
        assert_eq!(sram.inferred_save_type(), Some(SaveType::SramBanked));

        // 4. 4K EEPROM (4K-only SDK osEepromProbe).
        let mut eep4k_words = vec![0u32; 8];
        let status_vram = VA + (eep4k_words.len() as u32) * 4;
        eep4k_words.extend([
            addiu(29, 29, -32),
            sw(31, 20, 29),
            addiu(8, 0, 1),
            sb(8, 4, 4),
            addiu(9, 0, 3),
            sb(9, 5, 4),
            sb(0, 6, 4),
            ori(10, 0, 0x00fe),
            sb(10, 10, 4),
            jal(VA),
            0,
            jal(VA),
            0,
            lw(31, 20, 29),
            JR_RA,
            addiu(29, 29, 32),
        ]);
        eep4k_words.extend([
            addiu(29, 29, -32),
            sw(31, 20, 29),
            jal(VA),
            0,
            jal(status_vram),
            0,
            lhu(8, 16, 29),
            andi(9, 8, 0x8000),
            beq(9, 0, 2),
            addiu(2, 0, 0),
            addiu(2, 0, 1),
            jal(VA),
            0,
            lw(31, 20, 29),
            JR_RA,
            addiu(29, 29, 32),
        ]);
        let eep4k = prepared_from_words(&eep4k_words);
        assert_eq!(eep4k.inferred_save_type(), Some(SaveType::Eeprom4k));

        // 5. 16K EEPROM (16K-capable SDK osEepromProbe with no 4K-restricting callers).
        let mut eep16k_words = vec![0u32; 8];
        let status16_vram = VA + (eep16k_words.len() as u32) * 4;
        eep16k_words.extend(&eep4k_words[8..24]);
        eep16k_words.extend([
            addiu(29, 29, -48),
            sw(31, 20, 29),
            jal(VA),
            0,
            jal(status16_vram),
            0,
            lhu(14, 36, 29),
            andi(15, 14, 0xc000),
            ori(1, 0, 0x8000),
            beq(15, 1, 3),
            ori(1, 0, 0xc000),
            beq(15, 1, 3),
            addiu(3, 0, 2),
            addiu(3, 0, 0),
            addiu(3, 0, 1),
            jal(VA),
            0,
            lw(31, 20, 29),
            JR_RA,
            addiu(29, 29, 48),
        ]);
        let eep16k = prepared_from_words(&eep16k_words);
        assert_eq!(eep16k.inferred_save_type(), Some(SaveType::Eeprom16k));
    }

    #[test]
    fn prepared_rom_infers_advanced_homebrew_rom_header_across_save_types() {
        for (byte_3f, expected_save, expected_chip) in [
            (0x00, None, InferredCartridgeSave::None),
            (0x02, None, InferredCartridgeSave::None),
            (0x10, Some(SaveType::Eeprom4k), InferredCartridgeSave::Eeprom4k),
            (0x12, Some(SaveType::Eeprom4k), InferredCartridgeSave::Eeprom4k),
            (0x20, Some(SaveType::Eeprom16k), InferredCartridgeSave::Eeprom16k),
            (0x32, Some(SaveType::SramBanked), InferredCartridgeSave::SramBanked),
            (0x50, Some(SaveType::FlashRam), InferredCartridgeSave::FlashRam),
        ] {
            let mut rom = vec![0u8; 0x1080];
            rom[0..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
            rom[0x3b..0x3f].copy_from_slice(b"NED\0");
            rom[0x3f] = byte_3f;
            let prepared = PreparedRom::from_boot_bank_for_test(
                rom,
                0x1000,
                0x1080,
                VA,
                DiscoverOptions::default(),
            );
            assert_eq!(prepared.inferred_save_type(), expected_save, "byte_3f={byte_3f:#04x}");
            assert_eq!(prepared.inferred_save_chip(), expected_chip, "byte_3f={byte_3f:#04x}");
            assert_eq!(
                prepared.save_inference().provenance,
                SaveChipInferenceProvenance::HomebrewRomHeader,
                "byte_3f={byte_3f:#04x}"
            );
        }
    }

    fn build_uncompressed_elf_rom(
        header_magic: [u8; 2],
        byte_3f: u8,
        code_words: &[u32],
    ) -> Vec<u8> {
        const ELF_AT: usize = 0x1000;
        const PAYLOAD_OFF: u32 = 0x80;
        let payload_len = (code_words.len() * 4) as u32;
        let mut rom = vec![0u8; ELF_AT + PAYLOAD_OFF as usize + payload_len as usize];
        rom[0..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
        rom[0x3b] = b'N';
        rom[0x3c..0x3e].copy_from_slice(&header_magic);
        rom[0x3f] = byte_3f;
        let elf = &mut rom[ELF_AT..];
        elf[0..4].copy_from_slice(b"\x7fELF");
        elf[4] = 1; // ELF32
        elf[5] = 2; // big-endian
        elf[0x10..0x12].copy_from_slice(&2u16.to_be_bytes()); // ET_EXEC
        elf[0x12..0x14].copy_from_slice(&8u16.to_be_bytes()); // EM_MIPS
        elf[0x18..0x1c].copy_from_slice(&VA.to_be_bytes());
        elf[0x1c..0x20].copy_from_slice(&0x34u32.to_be_bytes());
        elf[0x2a..0x2c].copy_from_slice(&0x20u16.to_be_bytes());
        elf[0x2c..0x2e].copy_from_slice(&1u16.to_be_bytes());
        let ph = &mut elf[0x34..0x54];
        ph[0..4].copy_from_slice(&1u32.to_be_bytes()); // PT_LOAD
        ph[4..8].copy_from_slice(&PAYLOAD_OFF.to_be_bytes());
        ph[8..12].copy_from_slice(&VA.to_be_bytes());
        ph[12..16].copy_from_slice(&VA.to_be_bytes());
        ph[16..20].copy_from_slice(&payload_len.to_be_bytes());
        ph[20..24].copy_from_slice(&payload_len.to_be_bytes());
        ph[24..28].copy_from_slice(&5u32.to_be_bytes()); // PF_R | PF_X
        for (idx, word) in code_words.iter().enumerate() {
            let at = PAYLOAD_OFF as usize + idx * 4;
            elf[at..at + 4].copy_from_slice(&word.to_be_bytes());
        }
        rom
    }

    #[test]
    fn prepared_rom_discover_normalizes_byte_order_before_homebrew_header_and_libdragon_probe() {
        let nop_code = [0u32; 16];
        let z64 = build_uncompressed_elf_rom(*b"ED", 0x12, &nop_code);
        let mut v64 = Vec::with_capacity(z64.len());
        for pair in z64.chunks_exact(2) {
            v64.extend_from_slice(&[pair[1], pair[0]]);
        }
        let mut n64 = Vec::with_capacity(z64.len());
        for word in z64.chunks_exact(4) {
            n64.extend_from_slice(&[word[3], word[2], word[1], word[0]]);
        }
        for (label, raw) in [("z64", &z64), ("v64", &v64), ("n64", &n64)] {
            let prepared = PreparedRom::discover(raw, DiscoverOptions::default()).unwrap();
            assert_eq!(prepared.inferred_save_type(), Some(SaveType::Eeprom4k), "{label}");
            assert_eq!(
                prepared.save_inference().provenance,
                SaveChipInferenceProvenance::HomebrewRomHeader,
                "{label}"
            );
        }

        // ELF ROM without "ED" header falls back to libdragon `eeprom_present()`.
        let libdragon_probe = [
            addiu(29, 29, -168),
            addiu(2, 0, 0x0103),
            i_op(0x29, 29, 2, 100), // sh
            addiu(2, 0, -2),
            sb(2, 106, 29),
            addiu(2, 0, 1),
            sb(2, 159, 29),
            jal(VA),
            0,
            i_op(0x24, 29, 3, 39), // lbu
            i_op(0x24, 29, 2, 40), // lbu
            addiu(3, 0, 0x0080),
            beq(2, 3, 4),
            0,
            i_op(0x0e, 2, 2, 0x00c0), // xori
            i_op(0x0b, 2, 2, 1),      // sltiu
            JR_RA,
            addiu(29, 29, 168),
        ];
        let no_ed_rom = build_uncompressed_elf_rom([0, 0], 0x00, &libdragon_probe);
        let fallback = PreparedRom::discover(&no_ed_rom, DiscoverOptions::default()).unwrap();
        assert_eq!(fallback.inferred_save_type(), Some(SaveType::Eeprom16k));
        assert_eq!(
            fallback.save_inference().provenance,
            SaveChipInferenceProvenance::LibdragonEepromProbe
        );
    }
}

//! Pure ROM discovery: everything a boot needs that the image alone decides.

use crate::bindings::{discover_bindings, DiscoveredBindings, KernelPlan};
use crate::context::tv_type_of;
use crate::elf_boot::{ElfBoot, ElfBootError};
use fn64_abi::recompiled::BootstrapImportErrorV1;
use fn64_discover_core::banks::{BootBankDiscovery, BootBankOpenReason, BOOT_BANK};
use fn64_discover_core::facts::{Fact, FactDb};
use fn64_discover_core::host_bindings::{
    discover_guest_thread_globals, guest_only_kernel_routines,
};
use fn64_discover_core::rom::RomRejectReason;
use fn64_runtime::{SaveType, TvType};
use sha2::{Digest, Sha256};

/// Why an image cannot become a session.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("normalize rom: {0}")]
    Rom(#[from] RomRejectReason),
    /// The image's IPL3 or boot copy is not one discovery can prove.
    #[error("boot bank open: {0}")]
    BootBankOpen(String),
    /// The IPL3 is unknown and the ELF executable in the ROM cannot be booted.
    #[error("ELF boot: {0}")]
    Elf(#[from] ElfBootError),
    #[error("generated runner belongs to another ROM")]
    GeneratedProgramMismatch,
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

/// The ROM span IPL3 copies to RDRAM before jumping to the entry point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BootBank {
    pub rom_start: u32,
    pub rom_end: u32,
    pub va_start: u32,
}

/// A cartridge image proven bootable, with its inferred device profile.
pub struct PreparedRom {
    pub(crate) rom: Vec<u8>,
    pub(crate) sha256: [u8; 32],
    /// The boot copy, or the ELF segment that holds the entry point.
    pub(crate) bank: BootBank,
    /// Set when an ELF executable boots instead of the IPL3 copy.
    pub(crate) elf: Option<ElfBoot>,
    pub(crate) tv_type: TvType,
    pub(crate) kernel: KernelPlan,
    pub(crate) flash_handle_vram: Option<u32>,
    pub(crate) running_thread_global: Option<u32>,
    pub(crate) profile: fn64_abi::BootDeviceProfile,
    pub(crate) log_tag: Option<&'static str>,
}

impl PreparedRom {
    /// Discover a boot from `raw` cartridge bytes in any of the three
    /// standard byte orders.
    pub fn discover(raw: &[u8], options: DiscoverOptions) -> Result<Self, SessionError> {
        let rom = fn64_discover_core::rom::normalize(raw)?;
        let mut db = FactDb::new();
        if let BootBankDiscovery::Open { reason } =
            fn64_discover_core::banks::discover_boot_bank(&rom, &mut db)
        {
            if let BootBankOpenReason::UnrecognizedIpl3 { .. } = reason {
                if let Some(elf) = ElfBoot::find(&rom.bytes) {
                    let elf = elf?;
                    let bank = elf.entry_segment;
                    let mut prepared = Self::from_boot_bank(rom.bytes, bank, options);
                    prepared.elf = Some(elf);
                    return Ok(prepared);
                }
            }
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
                }),
                _ => None,
            })
            .expect("a proven boot bank publishes its mapping");
        Ok(Self::from_boot_bank(rom.bytes, bank, options))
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
        Self::from_boot_bank(rom, BootBank { rom_start, rom_end, va_start }, options)
    }

    /// `rom` is normalized and covers `bank`.
    pub(crate) fn from_boot_bank(rom: Vec<u8>, bank: BootBank, options: DiscoverOptions) -> Self {
        let DiscoverOptions {
            log_tag,
            host_kernel,
        } = options;
        let boot_words: Vec<u32> = rom[bank.rom_start as usize..bank.rom_end as usize]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|word| u32::from_be_bytes(*word))
            .collect();
        let DiscoveredBindings {
            kernel,
            flash_handle_vram,
            has_flash,
        } = discover_bindings(&boot_words, bank.va_start, host_kernel);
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
        }
        Self {
            sha256: Sha256::digest(&rom).into(),
            rom,
            bank,
            elf: None,
            tv_type,
            kernel,
            flash_handle_vram,
            running_thread_global: thread_globals
                .ok()
                .map(|globals| globals.running_thread_vram),
            profile: fn64_abi::BootDeviceProfile::neutral_v1(!has_flash),
            log_tag,
        }
    }

    pub(crate) fn entry_pc(&self) -> u32 {
        self.elf.as_ref().map_or(self.bank.va_start, |elf| elf.entry)
    }

    pub(crate) fn entry_word(&self) -> u32 {
        let at = (self.bank.rom_start + (self.entry_pc() - self.bank.va_start)) as usize;
        u32::from_be_bytes(self.rom[at..at + 4].try_into().expect("four bytes"))
    }

    pub fn tv_type(&self) -> TvType {
        self.tv_type
    }

    /// The save device inferred from the image: FlashRAM when the boot bank
    /// links `osFlash*`, else banked SRAM. An EEPROM cartridge is not
    /// recognizable this way, so this is a default, not evidence.
    pub fn inferred_save_type(&self) -> SaveType {
        self.profile.save_type()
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
}

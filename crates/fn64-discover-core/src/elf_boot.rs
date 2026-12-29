//! Boot of a cartridge whose IPL3 loads an ELF executable from the ROM, as
//! libdragon's open IPL3 does.
//!
//! This stands in for that IPL3; it does not run it. The rules come from
//! libdragon's `boot/` sources (Unlicense, commit
//! `12b2a0780bdf57899001c7fa2297dae6c5069f0e`). What the program finds at its
//! entry point is recorded in `docs/HARDWARE-AMBIGUITY.md`, entry 26.

use crate::banks::BOOT_BANK;
use crate::facts::{
    function_entry_subject, BankAddr, CandidateDetector, Fact, FactDb, FunctionEntryEvidence,
    MaterializationEvaluatorV1, MaterializedImageSourceV1, ProofState, RomAddressSpace,
};
use crate::materialized_image::{evaluate_materialized_image_v1, MaterializedImageLimitsV1};
use crate::NormalizedRom;
use std::sync::Arc;

// Standalone discovery links the ABI without its recompiled runtime. Compile
// the same bounded decoder there, and use the ABI's publication type in hosts.
#[cfg(not(feature = "dynamic-host-binding-adapter"))]
#[path = "../../fn64-abi/src/recompiled/receipts/lz4.rs"]
mod lz4;
#[cfg(feature = "dynamic-host-binding-adapter")]
pub use fn64_abi::recompiled::Lz4RomBlock;
use fn64_runtime::{Ipl3Build, TvType};
#[cfg(not(feature = "dynamic-host-binding-adapter"))]
pub use lz4::Lz4RomBlock;

const SCAN_START: usize = 0x1000;
const SCAN_STEP: usize = 0x100;
pub const MAX_ROM_BYTES: usize = 128 * 1024 * 1024;
const PT_LOAD: u32 = 1;
const PT_N64_DECOMP: u32 = 0x64e3_6341;
const PF_X: u32 = 1;
const PF_N64_COMPRESSED: u32 = 0x1000;
const ET_EXEC: u16 = 2;
const EM_MIPS: u16 = 8;
const RDRAM_LEN: u32 = fn64_cpu_runtime::RDRAM_LEN as u32;

/// libdragon seeds this from hardware noise. fn64 needs every boot to be the
/// same, so it is a fixed nonzero word.
const ENTROPY: u32 = 0x9e37_79b9;

/// Why an ELF executable found in the ROM cannot be booted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ElfBootError {
    #[error("cartridge exceeds the ELF loader's 128 MiB limit")]
    RomTooLarge,
    #[error("initialized ELF loads overlap in RDRAM")]
    OverlappingLoads,
    #[error("not a big-endian MIPS executable")]
    NotMipsExecutable,
    #[error("header or program header table runs past the end of the ROM")]
    Truncated,
    #[error("compressed segment {0} has no preceding decompressor header")]
    Compressed(u16),
    #[error("segment {0} is not a valid level-1 LZ4 block within its memory limit")]
    InvalidLz4(u16),
    #[error("segment {0} is misaligned")]
    Misaligned(u16),
    #[error("segment {0} runs past the end of the ROM")]
    SegmentOutsideRom(u16),
    #[error("segment {0} does not fit in directly mapped RDRAM")]
    SegmentOutsideRdram(u16),
    #[error("entry point {0:#010x} is not in a loaded executable segment")]
    EntryNotLoaded(u32),
}

/// A cartridge span and the initialized bytes IPL3 places at `va_start`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootBank {
    pub rom_start: u32,
    pub rom_end: u32,
    pub va_start: u32,
    pub decoded: Option<Arc<Lz4RomBlock>>,
}

impl BootBank {
    pub fn bytes<'a>(&'a self, rom: &'a [u8]) -> &'a [u8] {
        match &self.decoded {
            Some(block) => block.bytes(),
            None => &rom[self.rom_start as usize..self.rom_end as usize],
        }
    }
}

/// An ELF executable, checked against the ROM and RDRAM bounds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ElfBoot {
    pub entry: u32,
    pub segments: Vec<BootBank>,
    rom_offset: u32,
    executable: Vec<usize>,
    entry_index: usize,
}

impl ElfBoot {
    /// The first ELF the loader would find. `None` when the ROM has none.
    pub fn find(rom: &[u8]) -> Option<Result<Self, ElfBootError>> {
        if Ipl3Build::identify(rom) != Ipl3Build::Unrecognized {
            return None;
        }
        let at = (SCAN_START..rom.len().min(MAX_ROM_BYTES))
            .step_by(SCAN_STEP)
            .find(|&at| rom[at..].starts_with(b"\x7fELF"))?;
        Some(Self::parse(rom, at))
    }

    fn parse(rom: &[u8], at: usize) -> Result<Self, ElfBootError> {
        if rom.len() > MAX_ROM_BYTES {
            return Err(ElfBootError::RomTooLarge);
        }
        let elf = &rom[at..];
        let class = *elf.get(4).ok_or(ElfBootError::Truncated)?;
        if !matches!(class, 1 | 2) || elf.get(5) != Some(&2) {
            return Err(ElfBootError::NotMipsExecutable);
        }
        if (half(elf, 0x10)?, half(elf, 0x12)?) != (ET_EXEC, EM_MIPS) {
            return Err(ElfBootError::NotMipsExecutable);
        }
        let wide = class == 2;
        // Low 32 bits: the loader ignores the upper half of 64-bit addresses.
        let entry = if wide {
            word(elf, 0x1c)?
        } else {
            word(elf, 0x18)?
        };
        let table = offset(elf, if wide { 0x20 } else { 0x1c }, wide)?;
        let (stride, count) = if wide {
            (half(elf, 0x36)?, half(elf, 0x38)?)
        } else {
            (half(elf, 0x2a)?, half(elf, 0x2c)?)
        };

        let header_size = if wide { 0x38 } else { 0x20 };
        if stride < header_size {
            return Err(ElfBootError::Truncated);
        }
        let mut segments = Vec::new();
        let mut has_decompressor = false;
        let mut remaining = RDRAM_LEN as usize;
        let mut entry_index = None;
        let mut executable = Vec::new();
        for index in 0..count {
            let header = table
                .checked_add(usize::from(index) * usize::from(stride))
                .and_then(|start| elf.get(start..))
                .and_then(|tail| tail.get(..usize::from(stride)))
                .ok_or(ElfBootError::Truncated)?;
            let kind = word(header, 0)?;
            if !matches!(kind, PT_LOAD | PT_N64_DECOMP) {
                continue;
            }
            let (flags, file_at, vaddr, paddr, file_len, mem_len) = if wide {
                (
                    word(header, 4)?,
                    offset(header, 0x08, true)?,
                    word(header, 0x14)?,
                    word(header, 0x1c)?,
                    offset(header, 0x20, true)?,
                    offset(header, 0x28, true)?,
                )
            } else {
                (
                    word(header, 0x18)?,
                    offset(header, 0x04, false)?,
                    word(header, 0x08)?,
                    word(header, 0x0c)?,
                    offset(header, 0x10, false)?,
                    offset(header, 0x14, false)?,
                )
            };
            if kind == PT_LOAD && file_len == 0 && flags & PF_N64_COMPRESSED == 0 {
                if !fits_rdram(vaddr, mem_len) {
                    return Err(ElfBootError::SegmentOutsideRdram(index));
                }
                continue;
            }
            let rom_start = at
                .checked_add(file_at)
                .ok_or(ElfBootError::SegmentOutsideRom(index))?;
            let rom_end = rom_start
                .checked_add(file_len)
                .filter(|&end| end <= rom.len().min(MAX_ROM_BYTES))
                .ok_or(ElfBootError::SegmentOutsideRom(index))?;
            if kind == PT_N64_DECOMP {
                // IPL3 calls this code. We only admit the standard level-1
                // block format and never execute a cartridge decoder.
                has_decompressor = file_len != 0;
                continue;
            }
            let compressed = flags & PF_N64_COMPRESSED != 0;
            if compressed && !has_decompressor {
                return Err(ElfBootError::Compressed(index));
            }
            // n64elfcompress stages input at p_vaddr and expands at p_paddr.
            // The staging area can extend beyond the destination's BSS.
            let target = if compressed { paddr } else { vaddr };
            if !fits_rdram(target, mem_len)
                || !fits_rdram(vaddr, file_len)
                || (!compressed && mem_len < file_len)
            {
                return Err(ElfBootError::SegmentOutsideRdram(index));
            }
            if vaddr % 8 != 0 || target % 8 != 0 || file_at % 2 != 0 {
                return Err(ElfBootError::Misaligned(index));
            }
            // Even aliased or repeated headers share a single memory budget.
            remaining = remaining
                .checked_sub(mem_len)
                .ok_or(ElfBootError::SegmentOutsideRdram(index))?;
            let decoded = if compressed {
                let block = Lz4RomBlock::decode(&rom[rom_start..rom_end], mem_len)
                    .ok_or(ElfBootError::InvalidLz4(index))?;
                Some(block.into())
            } else {
                None
            };
            let segment = BootBank {
                rom_start: rom_start as u32,
                rom_end: rom_end as u32,
                va_start: target,
                decoded,
            };
            if flags & PF_X != 0 && segment.bytes(rom).len() >= 4 {
                executable.push(segments.len());
            }
            if flags & PF_X != 0
                && entry.is_multiple_of(4)
                && entry >= target
                && u64::from(entry - target) + 4 <= segment.bytes(rom).len() as u64
            {
                entry_index = Some(segments.len());
            }
            segments.push(segment);
        }
        let entry_index = entry_index.ok_or(ElfBootError::EntryNotLoaded(entry))?;
        // The boot ABI publishes all initialized bytes at once. Two virtual
        // aliases must not assign competing provenance to the same instruction.
        let mut ranges: Vec<_> = segments
            .iter()
            .map(|segment| {
                let start = segment.va_start & 0x1fff_ffff;
                start..start + segment.bytes(rom).len() as u32
            })
            .collect();
        ranges.sort_unstable_by_key(|range| range.start);
        if ranges.windows(2).any(|pair| pair[0].end > pair[1].start) {
            return Err(ElfBootError::OverlappingLoads);
        }
        Ok(Self {
            entry,
            executable,
            entry_index,
            segments,
            rom_offset: u32::try_from(at).expect("the scan ends at 128 MiB"),
        })
    }

    pub fn entry_segment(&self) -> &BootBank {
        &self.segments[self.entry_index]
    }

    /// Only initialized executable loads supply instruction words. The bank
    /// containing e_entry is resident even when it is not the first load.
    pub fn executable_segments(&self) -> impl Iterator<Item = (String, &BootBank)> {
        self.executable.iter().map(|&index| {
            let name = if index == self.entry_index {
                BOOT_BANK.to_owned()
            } else {
                format!("elf_load_{index}")
            };
            (name, &self.segments[index])
        })
    }

    pub(crate) fn facts(&self, rom: &NormalizedRom) -> FactDb {
        let mut db = FactDb::new();
        for (bank, segment) in self.executable_segments() {
            let BootBank {
                rom_start,
                rom_end,
                va_start,
                ..
            } = *segment;
            let initialized_len = segment.bytes(&rom.bytes).len() as u32;
            let output_len = initialized_len & !3;
            let va_end = va_start + output_len;
            let mapping = if segment.decoded.is_some() {
                let image = evaluate_materialized_image_v1(
                    rom,
                    &db,
                    &MaterializedImageSourceV1 {
                        rom_space: RomAddressSpace::Physical,
                        rom_start,
                        rom_end,
                        cursor: 0,
                    },
                    &MaterializationEvaluatorV1::RawLz4CodeV1 { initialized_len },
                    MaterializedImageLimitsV1::default(),
                )
                .expect("the loader validated this raw block with the same decoder");
                Fact::EvaluatedImage {
                    bank: bank.clone(),
                    va_start,
                    va_end,
                    receipt: image.receipt().clone(),
                }
            } else {
                Fact::RomMapping {
                    bank: bank.clone(),
                    rom_space: RomAddressSpace::Physical,
                    rom_start,
                    rom_end: rom_start + output_len,
                    va_start,
                    va_end,
                }
            };
            let mapping = db.insert(mapping);
            db.conclude(
                format!("bank:{bank}"),
                ProofState::Proven,
                vec![mapping],
                "elf_executable_load",
            )
            .expect("each executable load has a distinct bank");
            if bank == BOOT_BANK {
                let target = BankAddr::new(bank, self.entry);
                let claim = db.insert(Fact::FunctionEntryClaim {
                    target: target.clone(),
                    detector: CandidateDetector::HardwareEntrypoint,
                    evidence: FunctionEntryEvidence::ElfEntrypoint {
                        elf_offset: self.rom_offset,
                    },
                    proposed_state: ProofState::Proven,
                });
                db.conclude(
                    function_entry_subject(&target),
                    ProofState::Proven,
                    vec![mapping, claim],
                    "elf_entry_in_initialized_executable_load",
                )
                .expect("one ELF entry");
            }
        }
        db
    }

    /// Stack pointer at the entry point.
    pub const STACK: u64 = 0xffff_ffff_8000_0000 + RDRAM_LEN as u64 - 0x10;

    /// SP DMEM at the entry point: the loader's boot flags, then zeros.
    pub fn sp_dmem(&self, tv_type: TvType) -> [u8; 0x1000] {
        let mut dmem = [0; 0x1000];
        dmem[0..4].copy_from_slice(&RDRAM_LEN.to_be_bytes());
        dmem[4..8].copy_from_slice(&ENTROPY.to_be_bytes());
        // 8: cartridge. 10: cold reset. 11: retail console. All zero.
        dmem[9] = tv_type as u8;
        dmem[12..16].copy_from_slice(&(self.rom_offset << 8).to_be_bytes());
        dmem
    }
}

fn fits_rdram(address: u32, len: usize) -> bool {
    let physical = address & 0x1fff_ffff;
    (0x8000_0000..0xc000_0000).contains(&address)
        && RDRAM_LEN
            .checked_sub(physical)
            .is_some_and(|left| len <= left as usize)
}

fn half(bytes: &[u8], at: usize) -> Result<u16, ElfBootError> {
    let field = bytes.get(at..at + 2).ok_or(ElfBootError::Truncated)?;
    Ok(u16::from_be_bytes([field[0], field[1]]))
}

fn word(bytes: &[u8], at: usize) -> Result<u32, ElfBootError> {
    let field = bytes.get(at..at + 4).ok_or(ElfBootError::Truncated)?;
    Ok(u32::from_be_bytes([field[0], field[1], field[2], field[3]]))
}

/// A file offset or size field, 64 bits wide in a 64-bit ELF.
fn offset(bytes: &[u8], at: usize, wide: bool) -> Result<usize, ElfBootError> {
    if !wide {
        return Ok(word(bytes, at)? as usize);
    }
    let value = u64::from(word(bytes, at)?) << 32 | u64::from(word(bytes, at + 4)?);
    usize::try_from(value).map_err(|_| ElfBootError::Truncated)
}

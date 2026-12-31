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
pub use fn64_abi::recompiled::{ElfCompression, Lz4RomBlock};
use fn64_runtime::{Ipl3Build, TvType};
#[cfg(not(feature = "dynamic-host-binding-adapter"))]
pub use lz4::{ElfCompression, Lz4RomBlock};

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
    #[error("segment {0} is not a valid level-2 aPLib block within its memory limit")]
    InvalidAplib(u16),
    #[error("segment {0} is not a valid level-3 Shrinkler block within its memory limit")]
    InvalidShrinkler(u16),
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
        let mut decompressor: Option<DecompressorKind> = None;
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
                // IPL3 calls this code. We classify the standard libdragon
                // level-1/2/3 codecs without ever executing a cartridge decoder.
                decompressor = (file_len != 0).then(|| classify_decompressor(&rom[rom_start..rom_end]));
                continue;
            }
            let compressed = flags & PF_N64_COMPRESSED != 0;
            if compressed && decompressor.is_none() {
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
                let block = decode_compressed_segment(
                    decompressor.expect("checked above"),
                    &rom[rom_start..rom_end],
                    mem_len,
                    index,
                )?;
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
            let mapping = if let Some(block) = &segment.decoded {
                let evaluator = match block.codec() {
                    ElfCompression::Lz4 => MaterializationEvaluatorV1::RawLz4CodeV1 {
                        initialized_len,
                    },
                    ElfCompression::Aplib => MaterializationEvaluatorV1::RawAplibCodeV1 {
                        initialized_len,
                    },
                    ElfCompression::Shrinkler => MaterializationEvaluatorV1::RawShrinklerCodeV1 {
                        initialized_len,
                    },
                };
                let image = evaluate_materialized_image_v1(
                    rom,
                    &db,
                    &MaterializedImageSourceV1 {
                        rom_space: RomAddressSpace::Physical,
                        rom_start,
                        rom_end,
                        cursor: 0,
                    },
                    &evaluator,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecompressorKind {
    Fixed(ElfCompression),
    Probe,
}

/// Identify libdragon's hand-written MIPS assembly decompressor prologues
/// (`lz4_dec_fast.S`, `aplib_dec_fast.S`, `shrinkler_dec_fast.S`). An
/// all-zero placeholder selects level-1 LZ4; an unrecognized non-zero binary
/// probes level-1/2/3 in order.
fn classify_decompressor(bytes: &[u8]) -> DecompressorKind {
    // Shrinkler prologue: `li $t2, 0x80008000` (`lui t2, 0x8000; ori t2, t2, 0x8000`)
    // initializing the 1025 probability contexts.
    const SHRINKLER_INIT: [u8; 8] = [0x3c, 0x0a, 0x80, 0x00, 0x35, 0x4a, 0x80, 0x00];
    // aPLib prologue: `move $a3, $ra; move $t7, $a2` followed by `li $t8, 0` and `li $t4, -1`.
    const APLIB_HEAD: [u8; 8] = [0x03, 0xe0, 0x38, 0x25, 0x00, 0xc0, 0x78, 0x25];
    // LZ4 prologue: `add $a1, $a0; move $t4, $ra; move $v1, $a2; lui $t8, 0x8000`.
    const LZ4_HEAD: [u8; 16] = [
        0x00, 0xa4, 0x28, 0x20, 0x03, 0xe0, 0x60, 0x25, 0x00, 0xc0, 0x18, 0x25, 0x3c, 0x18, 0x80,
        0x00,
    ];

    if bytes.iter().all(|&b| b == 0) {
        return DecompressorKind::Fixed(ElfCompression::Lz4);
    }
    let prefix = &bytes[..bytes.len().min(32)];
    if prefix.windows(SHRINKLER_INIT.len()).any(|w| w == SHRINKLER_INIT) {
        return DecompressorKind::Fixed(ElfCompression::Shrinkler);
    }
    if bytes.starts_with(&APLIB_HEAD)
        && bytes.get(12..16) == Some(&[0x24, 0x18, 0x00, 0x00])
        && bytes.get(20..24) == Some(&[0x24, 0x0c, 0xff, 0xff])
    {
        return DecompressorKind::Fixed(ElfCompression::Aplib);
    }
    if bytes.starts_with(&LZ4_HEAD) {
        return DecompressorKind::Fixed(ElfCompression::Lz4);
    }
    DecompressorKind::Probe
}

fn decode_compressed_segment(
    kind: DecompressorKind,
    source: &[u8],
    limit: usize,
    index: u16,
) -> Result<Lz4RomBlock, ElfBootError> {
    match kind {
        DecompressorKind::Fixed(ElfCompression::Lz4) => {
            Lz4RomBlock::decode(source, limit).ok_or(ElfBootError::InvalidLz4(index))
        }
        DecompressorKind::Fixed(ElfCompression::Aplib) => {
            Lz4RomBlock::decode_aplib(source, limit).ok_or(ElfBootError::InvalidAplib(index))
        }
        DecompressorKind::Fixed(ElfCompression::Shrinkler) => {
            Lz4RomBlock::decode_shrinkler(source, limit).ok_or(ElfBootError::InvalidShrinkler(index))
        }
        DecompressorKind::Probe => [
            ElfCompression::Lz4,
            ElfCompression::Aplib,
            ElfCompression::Shrinkler,
        ]
        .into_iter()
        .find_map(|codec| Lz4RomBlock::decode_with(codec, source, limit))
        .ok_or(ElfBootError::InvalidLz4(index)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::materialized_image::rederive_materialized_image_v1;
    use crate::rom::normalize;

    const APLIB_STREAM: &[u8] = &[60, 10, 8, 128, 0, 170, 1, 219, 135, 28, 5, 85, 132, 192, 0];
    const SHRINKLER_STREAM: &[u8] = &[
        195, 251, 221, 255, 253, 18, 55, 19, 42, 102, 142, 46, 158, 142, 185, 237, 31, 255, 236,
    ];

    fn expected_aplib_payload() -> Vec<u8> {
        let mut out = vec![0x3c, 0x08, 0x80, 0x00];
        out.extend([0xaa; 16]);
        out.extend([0x00, 0x00, 0x00, 0x00, 0x00, 0x55, 0x00, 0x55, 0x00, 0x55]);
        out
    }

    fn expected_shrinkler_payload() -> Vec<u8> {
        let mut out = vec![0x3c, 0x08, 0x80, 0x00, 0x25, 0x08, 0x04, 0x00];
        out.extend([0xaa; 16]);
        out.extend([0x03, 0xe0, 0x00, 0x08, 0x00, 0x00, 0x00, 0x00]);
        out
    }

    fn build_compressed_elf_rom(decomp: &[u8], payload: &[u8], mem_len: u32) -> Vec<u8> {
        const ELF_AT: usize = 0x1000;
        const ENTRY: u32 = 0x8000_0400;
        let mut rom = vec![0u8; 0x3000];
        rom[..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
        // Unrecognized IPL3 so ElfBoot::find scans for the embedded ELF.
        let elf = &mut rom[ELF_AT..];
        elf[0..4].copy_from_slice(b"\x7fELF");
        elf[4] = 1; // ELF32
        elf[5] = 2; // big-endian
        elf[0x10..0x12].copy_from_slice(&ET_EXEC.to_be_bytes());
        elf[0x12..0x14].copy_from_slice(&EM_MIPS.to_be_bytes());
        elf[0x18..0x1c].copy_from_slice(&ENTRY.to_be_bytes());
        elf[0x1c..0x20].copy_from_slice(&0x34u32.to_be_bytes());
        elf[0x2a..0x2c].copy_from_slice(&0x20u16.to_be_bytes());
        elf[0x2c..0x2e].copy_from_slice(&2u16.to_be_bytes());

        let decomp_off = 0x80u32;
        let payload_off = 0x100u32;
        let write_ph = |dst: &mut [u8],
                        kind: u32,
                        off: u32,
                        vaddr: u32,
                        paddr: u32,
                        filesz: u32,
                        memsz: u32,
                        flags: u32| {
            dst[0..4].copy_from_slice(&kind.to_be_bytes());
            dst[4..8].copy_from_slice(&off.to_be_bytes());
            dst[8..12].copy_from_slice(&vaddr.to_be_bytes());
            dst[12..16].copy_from_slice(&paddr.to_be_bytes());
            dst[16..20].copy_from_slice(&filesz.to_be_bytes());
            dst[20..24].copy_from_slice(&memsz.to_be_bytes());
            dst[24..28].copy_from_slice(&flags.to_be_bytes());
        };
        write_ph(
            &mut elf[0x34..0x54],
            PT_N64_DECOMP,
            decomp_off,
            0,
            0,
            decomp.len() as u32,
            0,
            5,
        );
        write_ph(
            &mut elf[0x54..0x74],
            PT_LOAD,
            payload_off,
            ENTRY + 0x100,
            ENTRY,
            payload.len() as u32,
            mem_len,
            PF_X | PF_N64_COMPRESSED,
        );
        elf[decomp_off as usize..decomp_off as usize + decomp.len()].copy_from_slice(decomp);
        elf[payload_off as usize..payload_off as usize + payload.len()].copy_from_slice(payload);
        rom
    }

    #[test]
    fn aplib_decoder_round_trips_and_rejects_truncation_and_limits() {
        let expected = expected_aplib_payload();
        let block = Lz4RomBlock::decode_aplib(APLIB_STREAM, expected.len() + 16).unwrap();
        assert_eq!(block.codec(), ElfCompression::Aplib);
        assert_eq!(block.bytes(), expected.as_slice());

        // Exact limit succeeds; one byte under limit fails.
        assert!(Lz4RomBlock::decode_aplib(APLIB_STREAM, expected.len()).is_some());
        assert!(Lz4RomBlock::decode_aplib(APLIB_STREAM, expected.len() - 1).is_none());

        // Every truncation fails cleanly.
        for cut in 0..APLIB_STREAM.len() {
            assert!(
                Lz4RomBlock::decode_aplib(&APLIB_STREAM[..cut], expected.len() + 16).is_none(),
                "truncated aPLib at {cut} must fail"
            );
        }
        // Trailing unconsumed byte fails.
        let mut trailing = APLIB_STREAM.to_vec();
        trailing.push(0);
        assert!(Lz4RomBlock::decode_aplib(&trailing, expected.len() + 16).is_none());
    }

    #[test]
    fn shrinkler_decoder_round_trips_and_rejects_truncation_and_limits() {
        let expected = expected_shrinkler_payload();
        let block = Lz4RomBlock::decode_shrinkler(SHRINKLER_STREAM, expected.len() + 16).unwrap();
        assert_eq!(block.codec(), ElfCompression::Shrinkler);
        assert_eq!(block.bytes(), expected.as_slice());

        assert!(Lz4RomBlock::decode_shrinkler(SHRINKLER_STREAM, expected.len()).is_some());
        assert!(Lz4RomBlock::decode_shrinkler(SHRINKLER_STREAM, expected.len() - 1).is_none());
        assert!(Lz4RomBlock::decode_shrinkler(&SHRINKLER_STREAM[..3], 64).is_none());

        // Oversized trailing garbage after EOF marker fails the consumption check.
        let mut trailing = SHRINKLER_STREAM.to_vec();
        trailing.extend([0x55; 16]);
        assert!(Lz4RomBlock::decode_shrinkler(&trailing, expected.len() + 64).is_none());
    }

    #[test]
    fn elf_boot_admits_level2_aplib_and_level3_shrinkler_segments_and_receipts() {
        let aplib_decomp: [u8; 24] = [
            0x03, 0xe0, 0x38, 0x25, 0x00, 0xc0, 0x78, 0x25, 0x04, 0x11, 0x00, 0x10, 0x24, 0x18,
            0x00, 0x00, 0x10, 0x00, 0x00, 0x08, 0x24, 0x0c, 0xff, 0xff,
        ];
        let shrinkler_decomp: [u8; 24] = [
            0x00, 0xc0, 0xc8, 0x25, 0x27, 0xa9, 0xff, 0xf0, 0x27, 0xbd, 0xf7, 0xe8, 0x03, 0xa0,
            0x40, 0x25, 0x3c, 0x0a, 0x80, 0x00, 0x35, 0x4a, 0x80, 0x00,
        ];
        assert_eq!(
            classify_decompressor(&aplib_decomp),
            DecompressorKind::Fixed(ElfCompression::Aplib)
        );
        assert_eq!(
            classify_decompressor(&shrinkler_decomp),
            DecompressorKind::Fixed(ElfCompression::Shrinkler)
        );

        for (decomp, stream, expected, codec) in [
            (
                &aplib_decomp[..],
                APLIB_STREAM,
                expected_aplib_payload(),
                ElfCompression::Aplib,
            ),
            (
                &shrinkler_decomp[..],
                SHRINKLER_STREAM,
                expected_shrinkler_payload(),
                ElfCompression::Shrinkler,
            ),
        ] {
            let rom_bytes = build_compressed_elf_rom(decomp, stream, (expected.len() + 32) as u32);
            let boot = ElfBoot::find(&rom_bytes)
                .expect("ELF present")
                .expect("compressed ELF should boot");
            let entry_seg = boot.entry_segment();
            assert_eq!(entry_seg.bytes(&rom_bytes), expected.as_slice());
            assert_eq!(entry_seg.decoded.as_ref().unwrap().codec(), codec);

            // Facts and materialized-image rederivation round-trip deterministically.
            let normalized = normalize(&rom_bytes).unwrap();
            let db = boot.facts(&normalized);
            let receipt = db
                .facts()
                .iter()
                .find_map(|fact| match fact {
                    Fact::EvaluatedImage { receipt, .. } => Some(receipt),
                    _ => None,
                })
                .expect("compressed executable load emits an evaluated-image receipt");
            let rederived = rederive_materialized_image_v1(
                &normalized,
                &db,
                receipt,
                MaterializedImageLimitsV1::default(),
            )
            .expect("receipt must rederive cleanly");
            assert_eq!(rederived.bytes(), &expected[..expected.len() & !3]);
        }

        // Corrupt level-2 and level-3 streams report their specific codec error.
        let bad_aplib = build_compressed_elf_rom(&aplib_decomp, &[0xff, 0xff], 64);
        assert_eq!(ElfBoot::find(&bad_aplib), Some(Err(ElfBootError::InvalidAplib(1))));
        let bad_shrinkler = build_compressed_elf_rom(&shrinkler_decomp, &[0xff, 0xff], 64);
        assert_eq!(
            ElfBoot::find(&bad_shrinkler),
            Some(Err(ElfBootError::InvalidShrinkler(1)))
        );
    }
}

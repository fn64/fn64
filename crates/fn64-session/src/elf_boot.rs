//! Boot of a cartridge whose IPL3 loads an ELF executable from the ROM, as
//! libdragon's open IPL3 does.
//!
//! This stands in for that IPL3; it does not run it. The rules come from
//! libdragon's `boot/` sources (Unlicense, commit
//! `12b2a0780bdf57899001c7fa2297dae6c5069f0e`). What the program finds at its
//! entry point is recorded in `docs/HARDWARE-AMBIGUITY.md`, entry 26.

use crate::discover::BootBank;
use fn64_runtime::TvType;

const SCAN_START: usize = 0x1000;
const SCAN_STEP: usize = 0x100;
const SCAN_END: usize = 0x400_0000;
const PT_LOAD: u32 = 1;
const PF_X: u32 = 1;
const PF_N64_COMPRESSED: u32 = 0x1000;
const ET_EXEC: u16 = 2;
const EM_MIPS: u16 = 8;
const RDRAM_LEN: u32 = crate::GUEST_RDRAM_LEN as u32;

/// libdragon seeds this from hardware noise. fn64 needs every boot to be the
/// same, so it is a fixed nonzero word.
const ENTROPY: u32 = 0x9e37_79b9;

/// Why an ELF executable found in the ROM cannot be booted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ElfBootError {
    #[error("not a big-endian MIPS executable")]
    NotMipsExecutable,
    #[error("header or program header table runs past the end of the ROM")]
    Truncated,
    #[error("segment {0} is compressed; fn64 does not run the ROM's own decompressor")]
    Compressed(u16),
    #[error("segment {0} is misaligned")]
    Misaligned(u16),
    #[error("segment {0} runs past the end of the ROM")]
    SegmentOutsideRom(u16),
    #[error("segment {0} does not fit in directly mapped RDRAM")]
    SegmentOutsideRdram(u16),
    #[error("entry point {0:#010x} is not in a loaded executable segment")]
    EntryNotLoaded(u32),
}

/// An uncompressed ELF executable, checked against the ROM and RDRAM bounds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ElfBoot {
    pub entry: u32,
    pub segments: Vec<BootBank>,
    /// The executable segment that holds `entry`.
    pub entry_segment: BootBank,
    rom_offset: u32,
}

impl ElfBoot {
    /// The first ELF the loader would find. `None` when the ROM has none.
    pub(crate) fn find(rom: &[u8]) -> Option<Result<Self, ElfBootError>> {
        let at = (SCAN_START..rom.len().min(SCAN_END))
            .step_by(SCAN_STEP)
            .find(|&at| rom[at..].starts_with(b"\x7fELF"))?;
        Some(Self::parse(rom, at))
    }

    fn parse(rom: &[u8], at: usize) -> Result<Self, ElfBootError> {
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
        let entry = if wide { word(elf, 0x1c)? } else { word(elf, 0x18)? };
        let table = offset(elf, if wide { 0x20 } else { 0x1c }, wide)?;
        let (stride, count) = if wide {
            (half(elf, 0x36)?, half(elf, 0x38)?)
        } else {
            (half(elf, 0x2a)?, half(elf, 0x2c)?)
        };

        let mut segments = Vec::new();
        let mut entry_segment = None;
        for index in 0..count {
            let header = table
                .checked_add(usize::from(index) * usize::from(stride))
                .and_then(|start| elf.get(start..))
                .ok_or(ElfBootError::Truncated)?;
            if word(header, 0)? != PT_LOAD {
                continue;
            }
            let (flags, file_at, vaddr, file_len, mem_len) = if wide {
                (
                    word(header, 4)?,
                    offset(header, 0x08, true)?,
                    word(header, 0x14)?,
                    offset(header, 0x20, true)?,
                    offset(header, 0x28, true)?,
                )
            } else {
                (
                    word(header, 0x18)?,
                    offset(header, 0x04, false)?,
                    word(header, 0x08)?,
                    offset(header, 0x10, false)?,
                    offset(header, 0x14, false)?,
                )
            };
            if flags & PF_N64_COMPRESSED != 0 {
                return Err(ElfBootError::Compressed(index));
            }
            let physical = vaddr & 0x1fff_ffff;
            if !(0x8000_0000..0xc000_0000).contains(&vaddr)
                || mem_len < file_len
                || mem_len > (RDRAM_LEN.saturating_sub(physical)) as usize
            {
                return Err(ElfBootError::SegmentOutsideRdram(index));
            }
            if file_len == 0 {
                continue;
            }
            if vaddr % 8 != 0 || file_at % 2 != 0 {
                return Err(ElfBootError::Misaligned(index));
            }
            let rom_start = at
                .checked_add(file_at)
                .ok_or(ElfBootError::SegmentOutsideRom(index))?;
            let rom_end = rom_start
                .checked_add(file_len)
                .filter(|&end| end <= rom.len())
                .ok_or(ElfBootError::SegmentOutsideRom(index))?;
            let segment = BootBank {
                rom_start: u32::try_from(rom_start).expect("inside a scanned ROM"),
                rom_end: u32::try_from(rom_end).expect("inside a scanned ROM"),
                va_start: vaddr,
            };
            if flags & PF_X != 0
                && entry.is_multiple_of(4)
                && entry >= vaddr
                && u64::from(entry - vaddr) + 4 <= file_len as u64
            {
                entry_segment = Some(segment);
            }
            segments.push(segment);
        }
        Ok(Self {
            entry,
            segments,
            entry_segment: entry_segment.ok_or(ElfBootError::EntryNotLoaded(entry))?,
            rom_offset: u32::try_from(at).expect("the scan ends at 64 MiB"),
        })
    }

    /// Stack pointer at the entry point.
    pub(crate) const STACK: u64 = 0xffff_ffff_8000_0000 + RDRAM_LEN as u64 - 0x10;

    /// SP DMEM at the entry point: the loader's boot flags, then zeros.
    pub(crate) fn sp_dmem(&self, tv_type: TvType) -> [u8; 0x1000] {
        let mut dmem = [0; 0x1000];
        dmem[0..4].copy_from_slice(&RDRAM_LEN.to_be_bytes());
        dmem[4..8].copy_from_slice(&ENTROPY.to_be_bytes());
        // 8: cartridge. 10: cold reset. 11: retail console. All zero.
        dmem[9] = tv_type as u8;
        dmem[12..16].copy_from_slice(&(self.rom_offset << 8).to_be_bytes());
        dmem
    }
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

#[cfg(test)]
mod tests;

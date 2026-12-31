//! Clean-room static inference of cartridge save hardware from the N64
//! Advanced Homebrew ROM Header (`0x3C..=0x3D == "ED"`, `0x3F` upper nibble)
//! and boot-bank MIPS code, using only public hardware/homebrew header
//! specifications, public libultra API semantics, public Unlicense libdragon
//! Joybus EEPROM probe semantics, and public N64 hardware constants (Joybus
//! channel-4 EEPROM commands, PI Domain 2 Address 2 SRAM handles/DMA, and
//! FlashRAM host bindings).
//!
//! For message-mediated libultra `osEepromProbe` calls, follow the SI request
//! tag and stack reply to the caller. An equality branch to a permanent loop
//! excludes that probe type. Explicit large transfers still take precedence.
//!
//! No per-ROM digest, game code, or title lookup table is used anywhere here.
//! When neither the standardized Advanced Homebrew ROM Header nor the boot
//! bank declares a recognizable save driver (for example, a Controller-Pak-only
//! title, a save-free cartridge, or a compressed loader stub), inference
//! returns [`InferredCartridgeSave::None`] rather than assuming writable
//! banked SRAM.

use super::core::{imm, is_addiu, is_jr_ra, jal_field, op, rd, rs, rt, HostBinding, HostBindingSymbol};
use fn64_runtime::SaveType;
use std::collections::BTreeSet;

/// Cartridge save device inferred purely from ROM-intrinsic static boot-bank
/// evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InferredCartridgeSave {
    /// No cartridge save device detected in the boot bank.
    None,
    /// 4 Kbit (512 B) Joybus EEPROM on channel 4.
    Eeprom4k,
    /// 16 Kbit (2048 B) Joybus EEPROM on channel 4.
    Eeprom16k,
    /// 256 Kbit (32 KiB) banked SRAM on PI Domain 2 Address 2 (`0x0800_0000`).
    SramBanked,
    /// 1 Mbit (128 KiB) FlashRAM on PI Domain 2 Address 2 (`0x0800_0000`).
    FlashRam,
}

impl InferredCartridgeSave {
    pub const fn save_type(self) -> Option<SaveType> {
        match self {
            Self::None => None,
            Self::Eeprom4k => Some(SaveType::Eeprom4k),
            Self::Eeprom16k => Some(SaveType::Eeprom16k),
            Self::SramBanked => Some(SaveType::SramBanked),
            Self::FlashRam => Some(SaveType::FlashRam),
        }
    }
}

/// Which static ROM header or boot-bank evidence established an
/// [`InferredCartridgeSave`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveChipInferenceProvenance {
    /// Public N64 Advanced Homebrew ROM Header (`0x3C..=0x3D == "ED"`,
    /// `0x3F` bits `4..=7` save type nibble).
    HomebrewRomHeader,
    /// `osFlash*` bindings discovered in the boot bank.
    FlashBindings,
    /// Public libultra FlashRAM `OSPiHandle` (`baseAddress = 0xA800_0000`,
    /// `pageSize = 0x0F`, `domain = 1`) paired with FlashRAM command words.
    FlashPiHandle,
    /// Pre-16K libultra `osEepromProbe` (checks `CONT_EEPROM = 0x8000` only).
    Eeprom4kOnlySdk,
    /// 16K-capable libultra `osEepromProbe` narrowed to 4K by boot-bank caller
    /// `EEPROM_TYPE_4K` (`1`) checks or `512`-byte transfer bounds.
    Eeprom4kCallerBounds,
    /// Joybus channel-4 EEPROM packet builders (`cmd 0x04`/`0x05`) without a
    /// 16K-capable `osEepromProbe`.
    Eeprom4kJoybusPack,
    /// 16K-capable libultra `osEepromProbe` with boot-bank caller
    /// `EEPROM_TYPE_16K` (`2`) checks or `> 512`-byte / `>= 64`-block bounds.
    Eeprom16kCallerBounds,
    /// 16K-capable libultra `osEepromProbe` (`0x8000 -> 1`, `0xC000 -> 2`)
    /// with no 4K-restricting boot-bank callers (e.g. compressed game code).
    Eeprom16kSdkDefault,
    /// Public libdragon `eeprom_present()` Joybus channel-4 Identify probe
    /// (`0x0080` / `0x00C0` or legacy swapped `0x8000` / `0xC000`) when no
    /// Advanced Homebrew ROM Header is present.
    LibdragonEepromProbe,
    /// Public libultra SRAM `OSPiHandle` initializer on PI Domain 2 Address 2.
    SramPiHandle,
    /// Direct PI DMA targeting `PI_CART_ADDR` (`0xA460_0004`) in PI Domain 2
    /// Address 2 (`0x0800_0000`).
    SramDirectPiDma,
    /// No FlashRAM, EEPROM, or SRAM driver found in the boot bank.
    NoBootBankSaveDriver,
}

/// Result of static save-chip inference together with its provenance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CartridgeSaveInference {
    pub chip: InferredCartridgeSave,
    pub provenance: SaveChipInferenceProvenance,
}

/// Decode the public N64 Advanced Homebrew ROM Header save-type field from a
/// normalized big-endian `.z64` ROM header (`>= 0x40` bytes).
///
/// Per the public N64brew ROM Header specification (cross-checked with ISC
/// `ares` `mia/medium/nintendo-64.cpp`), bytes `0x3C..=0x3D` equal ASCII
/// `"ED"` and byte `0x3F` bits `4..=7` carry the save type:
/// `0` = None, `1` = 4K EEPROM, `2` = 16K EEPROM, `3` = 256K SRAM,
/// `5` = FlashRAM. Values `4` (768K banked SRAM), `6` (1M SRAM), and reserved
/// values `7..=15` return `None` rather than silently mis-sizing into 32 KiB
/// SRAM.
pub fn infer_homebrew_rom_header_save_chip(rom_header: &[u8]) -> Option<CartridgeSaveInference> {
    const MAGIC_OFFSET: usize = 0x3c;
    const SAVETYPE_OFFSET: usize = 0x3f;
    const MAGIC: [u8; 2] = *b"ED";

    if rom_header.len() < 0x40 || rom_header.get(MAGIC_OFFSET..MAGIC_OFFSET + 2) != Some(&MAGIC) {
        return None;
    }
    let chip = match rom_header[SAVETYPE_OFFSET] >> 4 {
        0 => InferredCartridgeSave::None,
        1 => InferredCartridgeSave::Eeprom4k,
        2 => InferredCartridgeSave::Eeprom16k,
        3 => InferredCartridgeSave::SramBanked,
        5 => InferredCartridgeSave::FlashRam,
        _ => return None,
    };
    Some(CartridgeSaveInference {
        chip,
        provenance: SaveChipInferenceProvenance::HomebrewRomHeader,
    })
}

/// Infer the cartridge save chip from the normalized `.z64` ROM header (when
/// the standardized Advanced Homebrew ROM Header is present) and otherwise
/// from normalized boot-bank MIPS words and FlashRAM host bindings.
pub fn infer_cartridge_save_chip_with_header(
    rom_header: &[u8],
    boot_words: &[u32],
    va_start: u32,
    flash_bindings: &[HostBinding],
) -> CartridgeSaveInference {
    if let Some(inferred) = infer_homebrew_rom_header_save_chip(rom_header) {
        return inferred;
    }
    infer_cartridge_save_chip(boot_words, va_start, flash_bindings)
}

/// Infer the cartridge save chip from normalized boot-bank MIPS words and
/// already-discovered FlashRAM host bindings.
pub fn infer_cartridge_save_chip(
    boot_words: &[u32],
    va_start: u32,
    flash_bindings: &[HostBinding],
) -> CartridgeSaveInference {
    if !va_start.is_multiple_of(4) || boot_words.len() < 6 {
        return CartridgeSaveInference {
            chip: InferredCartridgeSave::None,
            provenance: SaveChipInferenceProvenance::NoBootBankSaveDriver,
        };
    }

    let has_flash_command = flash_bindings
        .iter()
        .any(|binding| binding.symbol != HostBindingSymbol::OsFlashInit);
    if has_flash_command {
        return CartridgeSaveInference {
            chip: InferredCartridgeSave::FlashRam,
            provenance: SaveChipInferenceProvenance::FlashBindings,
        };
    }

    let flash_init_vram = flash_bindings
        .iter()
        .find(|binding| binding.symbol == HostBindingSymbol::OsFlashInit)
        .map(|binding| binding.vram);
    let flash_init_called = flash_init_vram
        .is_some_and(|vram| has_direct_caller_near(boot_words, va_start, vram));
    if flash_init_called {
        return CartridgeSaveInference {
            chip: InferredCartridgeSave::FlashRam,
            provenance: SaveChipInferenceProvenance::FlashBindings,
        };
    }

    let flash_handle_driver = detect_flash_pi_handle_driver(boot_words, va_start);
    if flash_handle_driver == Some(FlashDriverCallState::Called) {
        return CartridgeSaveInference {
            chip: InferredCartridgeSave::FlashRam,
            provenance: SaveChipInferenceProvenance::FlashPiHandle,
        };
    }

    let sram_handles = find_sram_pi_handles(boot_words, va_start);
    let sram_handle_called = sram_handles
        .iter()
        .any(|&vram| has_direct_caller_near(boot_words, va_start, vram));

    if let Some(eeprom) = detect_eeprom_inference(boot_words, va_start, sram_handle_called) {
        return eeprom;
    }

    // An unreferenced `osFlashInit` or FlashRAM `OSPiHandle` with no EEPROM
    // drivers still indicates a FlashRAM cartridge whose command wrappers live
    // in an overlay or compressed segment.
    if flash_init_vram.is_some() {
        return CartridgeSaveInference {
            chip: InferredCartridgeSave::FlashRam,
            provenance: SaveChipInferenceProvenance::FlashBindings,
        };
    }
    if flash_handle_driver.is_some() {
        return CartridgeSaveInference {
            chip: InferredCartridgeSave::FlashRam,
            provenance: SaveChipInferenceProvenance::FlashPiHandle,
        };
    }

    if !sram_handles.is_empty() {
        return CartridgeSaveInference {
            chip: InferredCartridgeSave::SramBanked,
            provenance: SaveChipInferenceProvenance::SramPiHandle,
        };
    }

    if has_sram_direct_pi_dma(boot_words) || has_sram_direct_dom2_access(boot_words) {
        return CartridgeSaveInference {
            chip: InferredCartridgeSave::SramBanked,
            provenance: SaveChipInferenceProvenance::SramDirectPiDma,
        };
    }

    CartridgeSaveInference {
        chip: InferredCartridgeSave::None,
        provenance: SaveChipInferenceProvenance::NoBootBankSaveDriver,
    }
}

fn is_frame_prologue(word: u32) -> bool {
    is_addiu(word, 29, 29, imm(word)) && imm(word) < 0
}

fn func_end(words: &[u32], start: usize, max_words: usize) -> Option<usize> {
    let limit = words.len().min(start.saturating_add(max_words));
    for idx in start.saturating_add(4)..limit {
        if is_jr_ra(words[idx]) {
            return Some(words.len().min(idx + 2));
        }
    }
    None
}

fn func_start_before(words: &[u32], idx: usize, max_back: usize) -> Option<usize> {
    let floor = idx.saturating_sub(max_back);
    (floor..=idx).rev().find(|&j| is_frame_prologue(words[j]))
}

fn jal_target_vram(word: u32, va_start: u32) -> Option<u32> {
    let field = jal_field(word)?;
    Some((va_start & 0xf000_0000) | (field << 2))
}

fn jal_word_for(target_vram: u32) -> u32 {
    (0x03u32 << 26) | ((target_vram & 0x0fff_ffff) >> 2)
}

/// Match `jal` calls targeting `func_vram` or up to 3 hoisted pre-frame
/// instructions ahead of `addiu $sp, $sp, -N`.
fn caller_jal_words(func_vram: u32) -> [u32; 4] {
    [0, 4, 8, 12].map(|hoist| jal_word_for(func_vram.wrapping_sub(hoist)))
}

fn has_direct_caller_near(words: &[u32], va_start: u32, func_vram: u32) -> bool {
    let _ = va_start;
    let targets = caller_jal_words(func_vram);
    words.iter().any(|word| targets.contains(word))
}

fn is_zero_imm(word: u32, value: u16) -> bool {
    matches!(op(word), 0x09 | 0x0d) && rs(word) == 0 && (word as u16) == value
}

fn is_lui_imm(word: u32, value: u16) -> bool {
    op(word) == 0x0f && rs(word) == 0 && (word as u16) == value
}

/// Validate libultra's `__osEepStatus(OSMesgQueue *, OSContStatus *)` callee:
/// constructs a 64-byte PIF frame for Joybus channel 4 status (`tx=1, rx=3`,
/// end marker `0xFE`), performs SI DMA / message wait, and unpacks status.
fn is_eep_status_callee(words: &[u32], va_start: u32, target_vram: u32) -> bool {
    let Some(byte_off) = target_vram.checked_sub(va_start) else {
        return false;
    };
    if !byte_off.is_multiple_of(4) {
        return false;
    }
    let start = (byte_off / 4) as usize;
    if start + 8 >= words.len() {
        return false;
    }
    let Some(end) = func_end(words, start, 140) else {
        return false;
    };
    let body = &words[start..end];
    let sb_count = body.iter().filter(|&&w| op(w) == 0x28).count();
    let jal_count = body.iter().filter(|&&w| jal_field(w).is_some()).count();
    let has_fe = body
        .iter()
        .any(|&w| is_zero_imm(w, 0x00fe) || is_zero_imm(w, 0xfffe));
    let has_tx_1 = body.iter().any(|&w| is_zero_imm(w, 1));
    let has_rx_3 = body.iter().any(|&w| is_zero_imm(w, 3));
    sb_count >= 4 && jal_count >= 2 && has_fe && has_tx_1 && has_rx_3
}

fn detect_eeprom_inference(
    words: &[u32],
    va_start: u32,
    sram_handle_called: bool,
) -> Option<CartridgeSaveInference> {
    let mut probes_16: Vec<u32> = Vec::new();
    let mut probes_4: Vec<u32> = Vec::new();
    let mut eep_statuses: BTreeSet<u32> = BTreeSet::new();
    let mut has_pack_read = false;
    let mut has_pack_write = false;

    for i in 0..words.len().saturating_sub(6) {
        if !is_frame_prologue(words[i]) {
            continue;
        }
        let Some(end) = func_end(words, i, 120) else {
            continue;
        };
        let body = &words[i..end];
        let blen = body.len();
        let sb_count = body.iter().filter(|&&w| op(w) == 0x28).count();

        // Public libultra `osEepromProbe(OSMesgQueue *) -> s32`:
        // calls `__osSiGetAccess`, `__osEepStatus`, `__osSiRelAccess`, loads
        // `OSContStatus.type` with `lhu`, and tests `CONT_EEPROM` (`0x8000`) /
        // `CONT_EEP16K` (`0x4000`, combined mask `0xC000`).
        if blen <= 55 && body.iter().any(|&w| op(w) == 0x25) {
            let jals: Vec<u32> = body
                .iter()
                .filter_map(|&w| jal_target_vram(w, va_start))
                .collect();
            if (2..=5).contains(&jals.len()) {
                let has_andi_c000 = body
                    .iter()
                    .any(|&w| op(w) == 0x0c && (w as u16) == 0xc000);
                let has_ori_8000 = body
                    .iter()
                    .any(|&w| matches!(op(w), 0x0c | 0x0d) && (w as u16) == 0x8000);
                let has_ori_c000 = body
                    .iter()
                    .any(|&w| op(w) == 0x0d && (w as u16) == 0xc000);
                let has_slti_64 = body
                    .iter()
                    .any(|&w| matches!(op(w), 0x0a | 0x0b) && matches!(w as u16, 64 | 65));

                if has_andi_c000 && has_ori_8000 && has_ori_c000 && !has_slti_64 && sb_count <= 1 {
                    let matched_statuses: Vec<u32> = jals
                        .iter()
                        .copied()
                        .filter(|&t| is_eep_status_callee(words, va_start, t))
                        .collect();
                    if !matched_statuses.is_empty() {
                        probes_16.push(va_start + (i as u32) * 4);
                        eep_statuses.extend(matched_statuses);
                    }
                } else if has_ori_8000
                    && !has_andi_c000
                    && !has_slti_64
                    && sb_count == 0
                    && blen <= 40
                {
                    let has_andi_8000 = body
                        .iter()
                        .any(|&w| op(w) == 0x0c && (w as u16) == 0x8000);
                    let has_ret_1 = body.iter().any(|&w| is_zero_imm(w, 1));
                    if has_andi_8000 && has_ret_1 {
                        let matched_statuses: Vec<u32> = jals
                            .iter()
                            .copied()
                            .filter(|&t| is_eep_status_callee(words, va_start, t))
                            .collect();
                        if !matched_statuses.is_empty() {
                            probes_4.push(va_start + (i as u32) * 4);
                            eep_statuses.extend(matched_statuses);
                        }
                    }
                }
            }
        }

        // Public Joybus channel-4 EEPROM packet builders:
        // - Read (`cmd 0x04`): `tx=2, rx=8, cmd=4, end=0xFE, exe=1`
        // - Write (`cmd 0x05`): `tx=10, rx=1, cmd=5, end=0xFE, exe=1`
        if sb_count >= 5 && blen <= 80 {
            let has_fe = body
                .iter()
                .any(|&w| is_zero_imm(w, 0x00fe) || is_zero_imm(w, 0xfffe));
            if has_fe {
                if [2u16, 8, 4, 1]
                    .into_iter()
                    .all(|v| body.iter().any(|&w| is_zero_imm(w, v)))
                {
                    has_pack_read = true;
                }
                if [10u16, 1, 5]
                    .into_iter()
                    .all(|v| body.iter().any(|&w| is_zero_imm(w, v)))
                {
                    has_pack_write = true;
                }
            }
        }
    }

    if !probes_4.is_empty() && probes_16.is_empty() {
        return Some(CartridgeSaveInference {
            chip: InferredCartridgeSave::Eeprom4k,
            provenance: SaveChipInferenceProvenance::Eeprom4kOnlySdk,
        });
    }

    if !probes_16.is_empty() {
        return classify_16k_capable_eeprom(
            words,
            va_start,
            &probes_16,
            &eep_statuses,
            sram_handle_called,
        );
    }

    if has_pack_read && has_pack_write {
        return Some(CartridgeSaveInference {
            chip: InferredCartridgeSave::Eeprom4k,
            provenance: SaveChipInferenceProvenance::Eeprom4kJoybusPack,
        });
    }

    if detect_libdragon_eeprom_probe(words) {
        return Some(CartridgeSaveInference {
            chip: InferredCartridgeSave::Eeprom16k,
            provenance: SaveChipInferenceProvenance::LibdragonEepromProbe,
        });
    }

    None
}

/// Recognize public Unlicense libdragon `eeprom_present()` (`src/joybus/eeprom.c`)
/// in decompressed boot-bank code when no Advanced Homebrew ROM Header is set.
///
/// Both modern libdragon (big-endian `joybus_identifier_t`: packed `0x0103`
/// `tx=1/rx=3`, `0xFE` end marker, `jal`, `lbu` identifier pair compared
/// against `0x0080` and `0x00C0`) and older libdragon (64-bit `sd` PIF frame
/// fill with `lui 0xFE00`, `ori 0xFEFE`, `jal`, `lbu` pair compared against
/// `0x8000` and `0xC000`) are matched.
fn detect_libdragon_eeprom_probe(words: &[u32]) -> bool {
    for i in 0..words.len().saturating_sub(6) {
        if !is_frame_prologue(words[i]) {
            continue;
        }
        let Some(end) = func_end(words, i, 80) else {
            continue;
        };
        // Include up to 8 hoisted pre-prologue words for GCC instruction scheduling.
        let body = &words[i.saturating_sub(8)..end];
        if !body.iter().any(|&w| jal_field(w).is_some()) {
            continue;
        }
        let lbu_count = body.iter().filter(|&&w| op(w) == 0x24).count();
        if lbu_count < 2 {
            continue;
        }

        // Modern libdragon (`tx=1, rx=3` as `0x0103`, end `0xFE`, IDs `0x0080` / `0x00C0`).
        let has_103 = body.iter().any(|&w| is_zero_imm(w, 0x0103));
        let has_fe = body
            .iter()
            .any(|&w| is_zero_imm(w, 0x00fe) || is_zero_imm(w, 0xfffe));
        let has_80 = body
            .iter()
            .any(|&w| matches!(op(w), 0x09 | 0x0d | 0x0e) && (w as u16) == 0x0080);
        let has_c0 = body
            .iter()
            .any(|&w| matches!(op(w), 0x09 | 0x0d | 0x0e) && (w as u16) == 0x00c0);
        if has_103 && has_fe && has_80 && has_c0 {
            return true;
        }

        // Legacy libdragon (`sd` PIF frame, `lui 0xFE00`, `ori 0xFEFE`, IDs `0x8000` / `0xC000`).
        let sd_count = body.iter().filter(|&&w| op(w) == 0x3f).count();
        let has_lui_fe00 = body.iter().any(|&w| is_lui_imm(w, 0xfe00));
        let has_ori_fefe = body.iter().any(|&w| op(w) == 0x0d && (w as u16) == 0xfefe);
        let has_8000 = body.iter().any(|&w| op(w) == 0x0d && rs(w) == 0 && (w as u16) == 0x8000);
        let has_c000 = body
            .iter()
            .any(|&w| matches!(op(w), 0x0d | 0x0e) && (w as u16) == 0xc000);
        if sd_count >= 6 && has_lui_fe00 && has_ori_fefe && has_8000 && has_c000 {
            return true;
        }
    }
    false
}

fn step_const_reg(regs: &mut [Option<u32>; 32], word: u32, clear_on_jal: bool) {
    let opcode = op(word);
    let r_rs = rs(word) as usize;
    let r_rt = rt(word) as usize;
    let r_rd = rd(word) as usize;
    match opcode {
        0x09 => {
            if r_rt != 0 {
                regs[r_rt] = regs[r_rs].map(|v| v.wrapping_add(i32::from(imm(word)) as u32));
            }
        }
        0x0d => {
            if r_rt != 0 {
                regs[r_rt] = regs[r_rs].map(|v| v | u32::from(word as u16));
            }
        }
        0x0f => {
            if r_rt != 0 {
                regs[r_rt] = Some(u32::from(word as u16) << 16);
            }
        }
        0x00 => match word & 0x3f {
            0x21 | 0x25 => {
                if r_rd != 0 {
                    if r_rt == 0 {
                        regs[r_rd] = regs[r_rs];
                    } else if r_rs == 0 {
                        regs[r_rd] = regs[r_rt];
                    } else {
                        regs[r_rd] = None;
                    }
                }
            }
            _ => {
                if r_rd != 0 {
                    regs[r_rd] = None;
                }
            }
        },
        0x03 if clear_on_jal => {
            *regs = [None; 32];
            regs[0] = Some(0);
        }
        0x20..=0x25 => {
            if r_rt != 0 {
                regs[r_rt] = None;
            }
        }
        _ => {}
    }
    regs[0] = Some(0);
}

fn eval_call_arg_regs(words: &[u32], call_idx: usize) -> [Option<u32>; 32] {
    let mut regs = [None::<u32>; 32];
    regs[0] = Some(0);
    let win_start = call_idx.saturating_sub(16);
    for &word in &words[win_start..call_idx] {
        step_const_reg(&mut regs, word, true);
    }
    if let Some(&delay_slot) = words.get(call_idx + 1) {
        step_const_reg(&mut regs, delay_slot, false);
    }
    regs
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WrapperArgSource {
    /// Fixed constant computed inside the wrapper before the callee `jal`.
    Const(u32),
    /// Wrapper incoming o32 argument register (`4..=7`) forwarded unmodified.
    DirectParam(usize),
    /// Wrapper incoming o32 byte-offset argument (`4..=7`) divided by 8
    /// (`srl`/`sra` by 3, optionally masked with `andi 0xff`/`0xffff`).
    Div8Param(usize),
    /// Dynamic value whose bound cannot be determined statically.
    Unknown,
}

/// Trace how a wrapper starting at `func_start` populates `target_reg` at
/// `call_idx` from its incoming o32 argument registers (`$a0..$a3`, registers
/// `4..=7`), including stack-homed slots and `>> 3` byte-to-block conversion.
fn trace_wrapper_arg_source(
    words: &[u32],
    func_start: usize,
    call_idx: usize,
    target_reg: usize,
) -> WrapperArgSource {
    let mut origin = [WrapperArgSource::Unknown; 32];
    for r in 4..=7 {
        origin[r] = WrapperArgSource::DirectParam(r);
    }
    let mut stack_slots: std::collections::BTreeMap<i16, WrapperArgSource> =
        std::collections::BTreeMap::new();
    // o32 caller-allocated argument home slots sit at `$sp + frame_size + {0,4,8,12}`.
    let frame_size = i32::from(imm(words[func_start])).unsigned_abs();
    if let Ok(base) = i16::try_from(frame_size) {
        for (i, r) in (4..=7).enumerate() {
            if let Some(off) = base.checked_add((i as i16) * 4) {
                stack_slots.insert(off, WrapperArgSource::DirectParam(r));
            }
        }
    }
    let end = words.len().min(call_idx.saturating_add(2));
    for (idx, &w) in words[func_start..end].iter().enumerate() {
        if func_start + idx == call_idx {
            // Delay slot at `call_idx + 1` still executes before the callee.
            continue;
        }
        let opcode = op(w);
        let r_rs = rs(w) as usize;
        let r_rt = rt(w) as usize;
        let r_rd = rd(w) as usize;
        let simm = imm(w);
        match opcode {
            0x2b if r_rs == 29 => {
                stack_slots.insert(simm, origin[r_rt]);
            }
            0x23 if r_rs == 29 => {
                if r_rt != 0 {
                    origin[r_rt] = stack_slots
                        .get(&simm)
                        .copied()
                        .unwrap_or(WrapperArgSource::Unknown);
                }
            }
            0x00 => match w & 0x3f {
                0x21 | 0x25 if r_rd != 0 => {
                    origin[r_rd] = if r_rt == 0 {
                        origin[r_rs]
                    } else if r_rs == 0 {
                        origin[r_rt]
                    } else {
                        WrapperArgSource::Unknown
                    };
                }
                0x02 | 0x03 if r_rd != 0 => {
                    let shamt = (w >> 6) & 0x1f;
                    origin[r_rd] = match (shamt, origin[r_rt]) {
                        (3, WrapperArgSource::DirectParam(p)) => WrapperArgSource::Div8Param(p),
                        _ => WrapperArgSource::Unknown,
                    };
                }
                _ if r_rd != 0 => {
                    origin[r_rd] = WrapperArgSource::Unknown;
                }
                _ => {}
            },
            0x03 => {
                for r in (1..=15).chain(24..=25) {
                    origin[r] = WrapperArgSource::Unknown;
                }
            }
            0x09 if r_rt != 0 => {
                origin[r_rt] = if simm == 0 {
                    origin[r_rs]
                } else {
                    WrapperArgSource::Unknown
                };
            }
            0x0c if r_rt != 0 => {
                let mask = w as u16;
                origin[r_rt] = if matches!(mask, 0x00ff | 0xffff) {
                    origin[r_rs]
                } else {
                    WrapperArgSource::Unknown
                };
            }
            0x0a | 0x0b | 0x0d | 0x0f | 0x20..=0x25 if r_rt != 0 => {
                origin[r_rt] = WrapperArgSource::Unknown;
            }
            _ => {}
        }
        origin[0] = WrapperArgSource::Unknown;
    }
    origin[target_reg]
}

fn resolve_wrapper_arg(source: WrapperArgSource, regs: &[Option<u32>; 32], is_block: bool) -> Option<u32> {
    match source {
        WrapperArgSource::Const(v) => Some(v),
        WrapperArgSource::DirectParam(r) => {
            let limit = if is_block { 0x1000 } else { 0x1_0001 };
            regs[r].filter(|&v| v < limit)
        }
        // Preserve the full unmasked `byte_offset >> 3` block index so an
        // out-of-4K offset such as `2048 >> 3 == 256` never wraps to block 0.
        WrapperArgSource::Div8Param(r) if is_block => {
            regs[r].filter(|&v| v <= 0x1_0000).map(|v| v >> 3)
        }
        WrapperArgSource::Div8Param(_) | WrapperArgSource::Unknown => None,
    }
}

fn bank_index(base: u32, addr: u32) -> Option<usize> {
    addr.checked_sub(base)
        .filter(|v| v.is_multiple_of(4))
        .map(|v| (v / 4) as usize)
}

// Match a stack request to its reply by the message pointer and result offset.
fn returns_reply(body: &[u32], tag_reg: u32, result: i16, send: Option<u32>) -> bool {
    body.iter().enumerate().any(|(i, &sh)| {
        if op(sh) != 0x29 || rs(sh) != 29 || rt(sh) != tag_reg {
            return false;
        }
        let Some(offset) = imm(sh).checked_add(result) else {
            return false;
        };
        body[i..].iter().enumerate().any(|(j, &w)| {
            op(w) == 0x23
                && rs(w) == 29
                && rt(w) == 2
                && imm(w) == offset
                && body[..i + j].iter().any(|&a| is_addiu(a, 5, 29, imm(sh)))
                && body[i..i + j]
                    .iter()
                    .any(|&a| op(a) == 3 && send.is_none_or(|s| a == s))
        })
    })
}

// Switch-based SI managers branch on the request halfword and jump to a
// common reply tail that stores the probe result in the send delay slot.
fn queued_probe(words: &[u32], base: u32, call: usize) -> Option<u32> {
    let jump = *words.get(call + 2)?;
    if op(jump) != 2 {
        return None;
    }
    let tail = bank_index(base, (base & 0xf000_0000) | ((jump & 0x03ff_ffff) << 2))?;
    let pair = words
        .get(tail..)?
        .windows(2)
        .take(8)
        .find(|p| op(p[0]) == 3 && op(p[1]) == 0x2b && rt(p[1]) == 2)?;
    let start = func_start_before(words, call, 48)?;
    let tag = words[start..call]
        .windows(3)
        .enumerate()
        .find_map(|(i, p)| {
            let (load, tag, branch) = (p[0], p[1], p[2]);
            (matches!(op(load), 0x21 | 0x25)
                && rs(load) == rs(pair[1])
                && imm(load) == 0
                && is_zero_imm(tag, tag as u16)
                && op(branch) == 4
                && rs(branch) == rt(load)
                && rt(branch) == rt(tag)
                && (start + i + 3)
                    .checked_add_signed(imm(branch) as isize)
                    .is_some_and(|t| (call - 1..=call).contains(&t)))
            .then_some(tag as u16)
        })?;
    words.iter().enumerate().find_map(|(i, &w)| {
        if !is_zero_imm(w, tag) {
            return None;
        }
        let frame = func_start_before(words, i, 12)?;
        let end = func_end(words, frame, 64)?;
        returns_reply(words.get(i..end)?, rt(w), imm(pair[1]), Some(pair[0]))
            .then_some(base + frame as u32 * 4)
    })
}

// Table-based SI managers split the selector into a device group and a
// handler index. The descriptor following the table points back to it.
fn table_probe(words: &[u32], base: u32, call: usize) -> Option<u32> {
    let frame = func_start_before(words, call, 8)?;
    let end = func_end(words, frame, 14)?;
    if end != call + 6 && end != call + 5 {
        return None;
    }
    let handler = base + frame as u32 * 4;
    let selector = words.windows(2).enumerate().find_map(|(descriptor, p)| {
        let table = bank_index(base, p[0])?;
        // A null-terminated callback array precedes the link, table pointer
        // and group halfword. Slot zero is reserved for initialization.
        let handlers = words.get(table..descriptor.checked_sub(2)?)?;
        if handlers.len() > 256 || handlers.first() != Some(&0) || words[descriptor - 2] != 0 {
            return None;
        }
        let slot = handlers.iter().position(|&a| a == handler)?;
        let group = (p[1] >> 16) as u16;
        (group != 0 && group & 0xff == 0).then_some(group | slot as u16)
    })?;
    words.iter().enumerate().find_map(|(i, &w)| {
        if rt(w) != 4 || !is_zero_imm(w, selector) {
            return None;
        }
        let request = func_start_before(words, i, 6)?;
        let target = words[i..]
            .iter()
            .take(4)
            .find_map(|&a| jal_target_vram(a, base))?;
        let sender = bank_index(base, target)?;
        let end = func_end(words, sender, 48)?;
        returns_reply(&words[sender..end], 4, 8, None).then_some(base + request as u32 * 4)
    })
}

fn message_probe_requires_4k(words: &[u32], base: u32, probes: &BTreeSet<u32>) -> bool {
    let mut checks_one = false;
    for (i, &word) in words.iter().enumerate() {
        if !probes.contains(&word) {
            continue;
        }
        let Some(sender) = queued_probe(words, base, i).or_else(|| table_probe(words, base, i))
        else {
            continue;
        };
        let targets = caller_jal_words(sender);
        for (j, &w) in words.iter().enumerate() {
            if !targets.contains(&w) {
                continue;
            }
            for (k, pair) in words[j..].windows(2).enumerate().skip(2).take(12) {
                let (value, branch) = (pair[0], pair[1]);
                // Stay within a chain of immediate comparisons on the original v0.
                if value == 0 || matches!(op(value), 4 | 5 | 0x14 | 0x15) {
                    continue;
                }
                if !is_zero_imm(value, value as u16) || matches!(rt(value), 0 | 2) {
                    break;
                }
                if !matches!(op(branch), 4 | 5 | 0x14 | 0x15)
                    || rs(branch) != 2
                    || rt(branch) != rt(value)
                {
                    continue;
                }
                let dest = (j + k + 2).checked_add_signed(imm(branch) as isize);
                let traps = dest.is_some_and(|t| words.get(t..t + 2) == Some(&[0x1000_ffff, 0]));
                let equal = matches!(op(branch), 4 | 0x14);
                // A type-2 equality edge into a self-loop rejects 16K.
                // Other type-2 checks or a rejected type 1 are ambiguous.
                match (value as u16, equal, traps) {
                    (2, true, true) => {}
                    (2, _, _) | (1, true, true) => return false,
                    (1, _, _) => checks_one = true,
                    _ => {}
                }
            }
        }
    }
    checks_one
}

fn classify_16k_capable_eeprom(
    words: &[u32],
    va_start: u32,
    probes_16: &[u32],
    eep_statuses: &BTreeSet<u32>,
    sram_handle_called: bool,
) -> Option<CartridgeSaveInference> {
    // 1. Locate `osEepromRead` / `osEepromWrite` via callers of `__osEepStatus`.
    let probe_set: BTreeSet<u32> = probes_16.iter().copied().collect();
    let mut rw_funcs: BTreeSet<u32> = BTreeSet::new();
    for &st in eep_statuses {
        let jal_st = jal_word_for(st);
        for (ci, &word) in words.iter().enumerate() {
            if word == jal_st {
                if let Some(f0) = func_start_before(words, ci, 45) {
                    let fva = va_start + (f0 as u32) * 4;
                    if !probe_set.contains(&fva) {
                        rw_funcs.insert(fva);
                    }
                }
            }
        }
    }

    // 2. Locate `osEepromLongRead` / `osEepromLongWrite` via callers of
    //    `osEepromRead`/`osEepromWrite` that step buffer/length by 8 / -8.
    let mut rw_jals: BTreeSet<u32> = BTreeSet::new();
    for &fva in &rw_funcs {
        rw_jals.extend(caller_jal_words(fva));
    }
    let mut long_funcs: BTreeSet<u32> = BTreeSet::new();
    for (ci, &word) in words.iter().enumerate() {
        if rw_jals.contains(&word) {
            if let Some(f0) = func_start_before(words, ci, 35) {
                if let Some(end) = func_end(words, f0, 80) {
                    let body = &words[f0..end];
                    let has_minus_8 = body.iter().any(|&w| op(w) == 0x09 && imm(w) == -8);
                    let has_plus_8 = body.iter().any(|&w| op(w) == 0x09 && imm(w) == 8);
                    if has_minus_8 && has_plus_8 {
                        long_funcs.insert(va_start + (f0 as u32) * 4);
                    }
                }
            }
        }
    }

    // 3. Inspect callers of `osEepromLongRead` / `osEepromLongWrite` for
    //    constant `$a1` (block) and `$a3` (byte length) arguments.
    let mut long_jals: BTreeSet<u32> = BTreeSet::new();
    for &fva in &long_funcs {
        long_jals.extend(caller_jal_words(fva));
    }
    let mut save_funcs: BTreeSet<u32> = BTreeSet::new();
    let mut wrapper_calls: Vec<(u32, WrapperArgSource, WrapperArgSource)> = Vec::new();
    let mut max_end_byte: u32 = 0;
    let mut max_block: u32 = 0;
    let mut saw_proven_4k_transfer = false;
    let mut saw_whole_4k_transfer = false;
    let mut saw_unbounded_transfer = false;
    let mut saw_unbounded_512_transfer = false;

    for (ci, &word) in words.iter().enumerate() {
        if long_jals.contains(&word) {
            let regs = eval_call_arg_regs(words, ci);
            let a1 = regs[5].filter(|&v| v < 0x1000);
            let a3 = regs[7].filter(|&v| v > 0 && v <= 0x1_0000);
            if let Some(block) = a1 {
                max_block = max_block.max(block);
            }
            if let Some(nbytes) = a3 {
                max_end_byte = max_end_byte.max(nbytes);
            }
            let mut forwarded_wrapper = false;
            if let Some(f0) = func_start_before(words, ci, 50) {
                let fva = va_start + (f0 as u32) * 4;
                save_funcs.insert(fva);
                let len_src = match a3 {
                    Some(n) => WrapperArgSource::Const(n),
                    None => trace_wrapper_arg_source(words, f0, ci, 7),
                };
                let block_src = match a1 {
                    Some(b) => WrapperArgSource::Const(b),
                    None => trace_wrapper_arg_source(words, f0, ci, 5),
                };
                if (!matches!(len_src, WrapperArgSource::Const(_))
                    || !matches!(block_src, WrapperArgSource::Const(_)))
                    && (matches!(len_src, WrapperArgSource::DirectParam(_))
                        || matches!(
                            block_src,
                            WrapperArgSource::DirectParam(_) | WrapperArgSource::Div8Param(_)
                        ))
                {
                    wrapper_calls.push((fva, block_src, len_src));
                    forwarded_wrapper = true;
                }
            }
            match (a1, a3) {
                (Some(block), Some(nbytes)) => {
                    let end_byte = block.saturating_mul(8).saturating_add(nbytes);
                    max_end_byte = max_end_byte.max(end_byte);
                    if end_byte > 0 && end_byte <= 512 {
                        saw_proven_4k_transfer = true;
                    }
                    if end_byte == 512 {
                        saw_whole_4k_transfer = true;
                    }
                }
                (None, Some(512)) if !forwarded_wrapper => {
                    saw_unbounded_transfer = true;
                    saw_unbounded_512_transfer = true;
                }
                _ if !forwarded_wrapper => {
                    saw_unbounded_transfer = true;
                }
                _ => {}
            }
        }
    }

    // 3b. Inspect callers of thin wrappers that forward their starting block
    //     (`$a1`) and/or byte-length (`$a3`) parameters into
    //     `osEepromLongRead`/`osEepromLongWrite`. Only transfers whose starting
    //     block AND byte length are both statically known (`block * 8 + len <= 512`)
    //     can narrow a 16K-capable SDK to 4K; unknown starting blocks fail closed.
    for (wrapper_vram, block_src, len_src) in wrapper_calls {
        let targets = caller_jal_words(wrapper_vram);
        let mut saw_caller = false;
        for (ci, &word) in words.iter().enumerate() {
            if targets.contains(&word) {
                saw_caller = true;
                let regs = eval_call_arg_regs(words, ci);
                let block = resolve_wrapper_arg(block_src, &regs, true);
                let nbytes = resolve_wrapper_arg(len_src, &regs, false).filter(|&v| v > 0);
                if let Some(b) = block {
                    max_block = max_block.max(b);
                }
                if let Some(n) = nbytes {
                    max_end_byte = max_end_byte.max(n);
                }
                match (block, nbytes) {
                    (Some(b), Some(n)) => {
                        let end_byte = b.saturating_mul(8).saturating_add(n);
                        max_end_byte = max_end_byte.max(end_byte);
                        if end_byte > 0 && end_byte <= 512 {
                            saw_proven_4k_transfer = true;
                        }
                        if end_byte == 512 {
                            saw_whole_4k_transfer = true;
                        }
                    }
                    (None, Some(512)) => {
                        saw_unbounded_transfer = true;
                        saw_unbounded_512_transfer = true;
                    }
                    _ => {
                        saw_unbounded_transfer = true;
                    }
                }
            }
        }
        if !saw_caller {
            saw_unbounded_transfer = true;
            if matches!(len_src, WrapperArgSource::Const(512)) {
                saw_unbounded_512_transfer = true;
            }
        }
    }

    // 4. Inspect callers of `osEepromProbe` for comparisons of its return
    //    value against `EEPROM_TYPE_4K` (`1`) or `EEPROM_TYPE_16K` (`2`),
    //    tracking register moves and `$sp` stack spill/reload slots.
    let mut probe_jals: BTreeSet<u32> = BTreeSet::new();
    for &fva in probes_16 {
        probe_jals.extend(caller_jal_words(fva));
    }
    let mut cmp_1 = false;
    let mut cmp_2 = false;
    for (ci, &word) in words.iter().enumerate() {
        if !probe_jals.contains(&word) {
            continue;
        }
        if let Some(f0) = func_start_before(words, ci, 60) {
            save_funcs.insert(va_start + (f0 as u32) * 4);
        }
        let win_start = words.len().min(ci + 2);
        let win_end = words.len().min(ci + 48);
        let mut v_regs = [false; 32];
        v_regs[2] = true;
        let mut v_slots: BTreeSet<i16> = BTreeSet::new();
        let mut consts = [None::<i32>; 32];
        consts[0] = Some(0);

        for &w in &words[win_start..win_end] {
            if is_jr_ra(w) {
                break;
            }
            let opcode = op(w);
            let r_rs = rs(w) as usize;
            let r_rt = rt(w) as usize;
            let r_rd = rd(w) as usize;
            let simm = imm(w);

            match opcode {
                0x03 => {
                    // Preserve callee-saved regs (`$s0..$s7`) and stack slots;
                    // allow a delay-slot `sw $v0, k($sp)` right after `jal`.
                    for r in (1..=15).chain(24..=25) {
                        if r != 2 {
                            v_regs[r] = false;
                        }
                        consts[r] = None;
                    }
                }
                0x2b if r_rs == 29 => {
                    if v_regs[r_rt] {
                        v_slots.insert(simm);
                    } else {
                        v_slots.remove(&simm);
                    }
                }
                0x23 if r_rs == 29 => {
                    if r_rt != 0 {
                        v_regs[r_rt] = v_slots.contains(&simm);
                        consts[r_rt] = None;
                    }
                }
                0x09 => {
                    if r_rs == 0 {
                        if r_rt != 0 {
                            consts[r_rt] = Some(i32::from(simm));
                            v_regs[r_rt] = false;
                        }
                    } else if v_regs[r_rs] && matches!(simm, -1 | -2) {
                        if simm == -1 {
                            cmp_1 = true;
                        } else if simm == -2 {
                            cmp_2 = true;
                        }
                        if r_rt != 0 {
                            consts[r_rt] = None;
                            v_regs[r_rt] = false;
                        }
                    } else if r_rt != 0 {
                        consts[r_rt] = None;
                        v_regs[r_rt] = false;
                    }
                }
                0x0c => {
                    if r_rt != 0 {
                        v_regs[r_rt] = v_regs[r_rs] && (w as u16) >= 3;
                        consts[r_rt] = None;
                    }
                }
                0x0d => {
                    if r_rs == 0 {
                        if r_rt != 0 {
                            consts[r_rt] = Some(i32::from(w as u16));
                            v_regs[r_rt] = false;
                        }
                    } else if r_rt != 0 {
                        consts[r_rt] = None;
                        v_regs[r_rt] = false;
                    }
                }
                0x00 if matches!(w & 0x3f, 0x21 | 0x25) => {
                    let src = if r_rt == 0 {
                        Some(r_rs)
                    } else if r_rs == 0 {
                        Some(r_rt)
                    } else {
                        None
                    };
                    if let (Some(src), true) = (src, r_rd != 0) {
                        v_regs[r_rd] = v_regs[src];
                        consts[r_rd] = consts[src];
                    }
                }
                // Narrowing/widening shifts (`sll`/`srl`/`sra`, e.g. C `(s8)`/`(u8)`
                // sign/zero-extension of `osEepromProbe`'s return value).
                0x00 if matches!(w & 0x3f, 0x00 | 0x02 | 0x03) => {
                    if r_rd != 0 {
                        v_regs[r_rd] = v_regs[r_rt];
                        consts[r_rd] = None;
                    }
                }
                0x04 | 0x05 | 0x14 | 0x15 => {
                    for (a, b) in [(r_rs, r_rt), (r_rt, r_rs)] {
                        if v_regs[a] {
                            match consts[b] {
                                Some(1) => cmp_1 = true,
                                Some(2) => cmp_2 = true,
                                _ => {}
                            }
                        }
                    }
                }
                _ => {}
            }
            consts[0] = Some(0);
            v_regs[0] = false;
        }
    }

    // 5. Inspect save wrapper bodies for 4K (`512`) vs 16K (`2048` / `256`)
    //    size constants.
    let mut saw_512 = false;
    let mut saw_2048 = false;
    for &sf in &save_funcs {
        if let Some(off) = sf.checked_sub(va_start) {
            let idx0 = (off / 4) as usize;
            if let Some(end) = func_end(words, idx0, 140) {
                for &w in &words[idx0..end] {
                    if matches!(op(w), 0x09 | 0x0a | 0x0b | 0x0d) {
                        match w as u16 {
                            2048 | 256 => saw_2048 = true,
                            512 => saw_512 = true,
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    // A generic runtime-dispatching EEPROM probe that branches on both 4K (`1`/512)
    // and 16K (`2`/2048) alongside a directly called SRAM PI handle belongs to a
    // multi-device save engine running on an SRAM cartridge.
    if cmp_1 && cmp_2 && saw_512 && saw_2048 && sram_handle_called {
        return None;
    }

    Some(if cmp_2 || max_end_byte > 512 || max_block >= 64 || saw_2048 {
        CartridgeSaveInference {
            chip: InferredCartridgeSave::Eeprom16k,
            provenance: SaveChipInferenceProvenance::Eeprom16kCallerBounds,
        }
    } else if cmp_1
        || message_probe_requires_4k(words, va_start, &probe_jals)
        || (saw_whole_4k_transfer && !saw_unbounded_512_transfer)
        || ((saw_512 || saw_proven_4k_transfer) && !saw_unbounded_transfer)
    {
        CartridgeSaveInference {
            chip: InferredCartridgeSave::Eeprom4k,
            provenance: SaveChipInferenceProvenance::Eeprom4kCallerBounds,
        }
    } else {
        CartridgeSaveInference {
            chip: InferredCartridgeSave::Eeprom16k,
            provenance: SaveChipInferenceProvenance::Eeprom16kSdkDefault,
        }
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FlashDriverCallState {
    Called,
    Uncalled,
}

/// Public libultra FlashRAM `OSPiHandle` initializer (`baseAddress = 0xA800_0000`
/// or `0x0800_0000`, `latency = 5`, `pulse = 0x0C`, `pageSize = 0x0F`,
/// `relDuration = 2`, `domain = 1`) paired with FlashRAM command words
/// (`0xE100_0000` Read ID, `0xD200_0000` Status, and `0x4B00_0000` Sector Erase
/// or `0x7800_0000` Clear Status).
fn detect_flash_pi_handle_driver(words: &[u32], va_start: u32) -> Option<FlashDriverCallState> {
    let mut handle_vrams = Vec::new();
    for i in 0..words.len().saturating_sub(6) {
        if !is_frame_prologue(words[i]) {
            continue;
        }
        let Some(end) = func_end(words, i, 120) else {
            continue;
        };
        let body = &words[i..end];
        let has_dom2_base = body
            .iter()
            .any(|&w| is_lui_imm(w, 0xa800) || is_lui_imm(w, 0x0800));
        if !has_dom2_base {
            continue;
        }
        let sb_count = body.iter().filter(|&&w| op(w) == 0x28).count();
        if sb_count < 5 {
            continue;
        }
        let has_flash_fields = [5u16, 0x0c, 0x0f, 2, 1]
            .into_iter()
            .all(|v| body.iter().any(|&w| is_zero_imm(w, v)));
        if has_flash_fields {
            handle_vrams.push(va_start + (i as u32) * 4);
        }
    }
    if handle_vrams.is_empty() {
        return None;
    }
    let has_read_id = words.iter().any(|&w| is_lui_imm(w, 0xe100));
    let has_status = words.iter().any(|&w| is_lui_imm(w, 0xd200));
    let has_erase_or_clear = words
        .iter()
        .any(|&w| is_lui_imm(w, 0x4b00) || is_lui_imm(w, 0x7800));
    if !(has_read_id && has_status && has_erase_or_clear) {
        return None;
    }
    if handle_vrams
        .iter()
        .any(|&vram| has_direct_caller_near(words, va_start, vram))
    {
        Some(FlashDriverCallState::Called)
    } else {
        Some(FlashDriverCallState::Uncalled)
    }
}

/// Public libultra SRAM `OSPiHandle` initializer (N64 Programming Manual,
/// `sram.c`): sets `baseAddress = 0xA800_0000` (or physical `0x0800_0000`) and
/// byte-width handle fields `latency=5`, `pulse=0x0C`, `pageSize=0x0D`,
/// `relDuration=2`, `domain=1` without FlashRAM command immediates.
fn find_sram_pi_handles(words: &[u32], va_start: u32) -> Vec<u32> {
    let mut handles = Vec::new();
    for i in 0..words.len().saturating_sub(6) {
        if !is_frame_prologue(words[i]) {
            continue;
        }
        let Some(end) = func_end(words, i, 120) else {
            continue;
        };
        let body = &words[i..end];
        let has_dom2_base = body
            .iter()
            .any(|&w| is_lui_imm(w, 0xa800) || is_lui_imm(w, 0x0800));
        if !has_dom2_base {
            continue;
        }
        let sb_count = body.iter().filter(|&&w| op(w) == 0x28).count();
        if sb_count < 5 {
            continue;
        }
        let has_sram_fields = [5u16, 0x0c, 0x0d, 2, 1]
            .into_iter()
            .all(|v| body.iter().any(|&w| is_zero_imm(w, v)));
        if has_sram_fields {
            handles.push(va_start + (i as u32) * 4);
        }
    }
    handles
}

/// Bare-metal / direct PI DMA targeting PI Domain 2 Address 2 (`0x0800_0000`):
/// stores a `0x0800_xxxx` cartridge address into `PI_CART_ADDR` (`0xA460_0004`).
fn has_sram_direct_pi_dma(words: &[u32]) -> bool {
    for (i, &word) in words.iter().enumerate() {
        if !is_lui_imm(word, 0xa460) {
            continue;
        }
        let mut regs = [None::<u32>; 32];
        regs[0] = Some(0);
        regs[rt(word) as usize] = Some(0xa460_0000);
        let end = words.len().min(i + 13);
        for &w in &words[i + 1..end] {
            let opcode = op(w);
            let r_rs = rs(w) as usize;
            let r_rt = rt(w) as usize;
            match opcode {
                0x0f if r_rs == 0 => {
                    if r_rt != 0 {
                        regs[r_rt] = Some(u32::from(w as u16) << 16);
                    }
                }
                0x0d => {
                    if r_rt != 0 {
                        regs[r_rt] = regs[r_rs].map(|v| v | u32::from(w as u16));
                    }
                }
                0x09 => {
                    if r_rt != 0 {
                        regs[r_rt] = regs[r_rs].map(|v| v.wrapping_add(i32::from(imm(w)) as u32));
                    }
                }
                0x2b => {
                    if let (Some(base), Some(val)) = (regs[r_rs], regs[r_rt]) {
                        let addr = base.wrapping_add(i32::from(imm(w)) as u32);
                        if addr == 0xa460_0004 && (val & 0x1fff_0000) == 0x0800_0000 {
                            return true;
                        }
                    }
                }
                0x03 | 0x20..=0x25 => {
                    if r_rt != 0 {
                        regs[r_rt] = None;
                    }
                }
                _ => {}
            }
            regs[0] = Some(0);
        }
    }
    false
}

/// Bare-metal / direct CPU load or store through KSEG1 PI Domain 2 Address 2
/// (`0xA800_0000`): `lui $r, 0xA800` followed within 5 instructions by a memory
/// load/store using `$r` as base before `$r` is overwritten.
fn has_sram_direct_dom2_access(words: &[u32]) -> bool {
    for (i, &word) in words.iter().enumerate() {
        if !is_lui_imm(word, 0xa800) {
            continue;
        }
        let base = rt(word);
        if base == 0 {
            continue;
        }
        let end = words.len().min(i + 6);
        for &w in &words[i + 1..end] {
            let opcode = op(w);
            if matches!(
                opcode,
                0x20 | 0x21 | 0x23 | 0x24 | 0x25 | 0x28 | 0x29 | 0x2b
            ) && rs(w) == base
            {
                return true;
            }
            if matches!(
                opcode,
                0x08 | 0x09 | 0x0c | 0x0d | 0x0f | 0x20 | 0x21 | 0x23 | 0x24 | 0x25
            ) && rt(w) == base
            {
                break;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    const VA_START: u32 = 0x8000_0400;
    const NOP: u32 = 0;
    const JR_RA: u32 = 0x03e0_0008;

    fn i_type(opcode: u32, rs: u32, rt: u32, imm: u16) -> u32 {
        (opcode << 26) | (rs << 21) | (rt << 16) | u32::from(imm)
    }

    fn r_type(rs: u32, rt: u32, rd: u32, funct: u32) -> u32 {
        (rs << 21) | (rt << 16) | (rd << 11) | funct
    }

    fn addiu(rt: u32, rs: u32, imm: i16) -> u32 {
        i_type(0x09, rs, rt, imm as u16)
    }

    fn ori(rt: u32, rs: u32, imm: u16) -> u32 {
        i_type(0x0d, rs, rt, imm)
    }

    fn andi(rt: u32, rs: u32, imm: u16) -> u32 {
        i_type(0x0c, rs, rt, imm)
    }

    fn lui(rt: u32, imm: u16) -> u32 {
        i_type(0x0f, 0, rt, imm)
    }

    fn lhu(rt: u32, off: i16, rs: u32) -> u32 {
        i_type(0x25, rs, rt, off as u16)
    }

    fn lw(rt: u32, off: i16, rs: u32) -> u32 {
        i_type(0x23, rs, rt, off as u16)
    }

    fn sw(rt: u32, off: i16, rs: u32) -> u32 {
        i_type(0x2b, rs, rt, off as u16)
    }

    fn sb(rt: u32, off: i16, rs: u32) -> u32 {
        i_type(0x28, rs, rt, off as u16)
    }

    fn beq(rs: u32, rt: u32, off: i16) -> u32 {
        i_type(0x04, rs, rt, off as u16)
    }

    fn bne(rs: u32, rt: u32, off: i16) -> u32 {
        i_type(0x05, rs, rt, off as u16)
    }

    fn jal(target_vram: u32) -> u32 {
        jal_word_for(target_vram)
    }

    fn addu(rd: u32, rs: u32, rt: u32) -> u32 {
        r_type(rs, rt, rd, 0x21)
    }

    /// Minimal synthetic `__osEepStatus` building a Joybus channel-4 Info packet.
    fn synthetic_eep_status(helper_vram: u32) -> Vec<u32> {
        vec![
            addiu(29, 29, -32),
            sw(31, 20, 29),
            addiu(8, 0, 1),
            sb(8, 4, 4),
            addiu(9, 0, 3),
            sb(9, 5, 4),
            sb(0, 6, 4),
            ori(10, 0, 0x00fe),
            sb(10, 10, 4),
            jal(helper_vram),
            NOP,
            jal(helper_vram),
            NOP,
            lw(31, 20, 29),
            JR_RA,
            addiu(29, 29, 32),
        ]
    }

    /// Minimal synthetic 4K-only `osEepromProbe`.
    fn synthetic_probe_4k_only(lock_vram: u32, status_vram: u32, unlock_vram: u32) -> Vec<u32> {
        vec![
            addiu(29, 29, -32),
            sw(31, 20, 29),
            jal(lock_vram),
            NOP,
            jal(status_vram),
            NOP,
            lhu(8, 16, 29),
            andi(9, 8, 0x8000),
            beq(9, 0, 2),
            addiu(2, 0, 0),
            addiu(2, 0, 1),
            jal(unlock_vram),
            NOP,
            lw(31, 20, 29),
            JR_RA,
            addiu(29, 29, 32),
        ]
    }

    /// Minimal synthetic 16K-capable `osEepromProbe` returning 1 (4K) or 2 (16K).
    fn synthetic_probe_16k(lock_vram: u32, status_vram: u32, unlock_vram: u32) -> Vec<u32> {
        vec![
            addiu(29, 29, -48),
            sw(31, 20, 29),
            jal(lock_vram),
            NOP,
            jal(status_vram),
            NOP,
            lhu(14, 36, 29),
            andi(15, 14, 0xc000),
            ori(1, 0, 0x8000),
            beq(15, 1, 3),
            ori(1, 0, 0xc000),
            beq(15, 1, 3),
            addiu(3, 0, 2),
            addiu(3, 0, 0),
            addiu(3, 0, 1),
            jal(unlock_vram),
            NOP,
            lw(31, 20, 29),
            JR_RA,
            addiu(29, 29, 48),
        ]
    }

    /// Minimal synthetic `osEepromRead` calling `__osEepStatus` + `osEepromLongRead` looping by +/-8.
    fn append_eep_rw_and_long(words: &mut Vec<u32>, status_vram: u32) -> u32 {
        let rw_vram = VA_START + (words.len() as u32) * 4;
        words.extend([
            addiu(29, 29, -48),
            sw(31, 20, 29),
            jal(status_vram),
            NOP,
            lw(31, 20, 29),
            JR_RA,
            addiu(29, 29, 48),
        ]);
        let long_vram = VA_START + (words.len() as u32) * 4;
        words.extend([
            addiu(29, 29, -32),
            sw(31, 20, 29),
            jal(rw_vram),
            NOP,
            addiu(7, 7, -8),
            addiu(6, 6, 8),
            bne(7, 0, -4),
            NOP,
            lw(31, 20, 29),
            JR_RA,
            addiu(29, 29, 32),
        ]);
        long_vram
    }

    fn append_joybus_eeprom_packers(words: &mut Vec<u32>) {
        // __osPackEepReadData: tx=2, rx=8, cmd=4, end=0xfe, exe=1
        words.extend([
            addiu(29, 29, -24),
            addiu(8, 0, 2),
            sb(8, 4, 4),
            addiu(9, 0, 8),
            sb(9, 5, 4),
            addiu(10, 0, 4),
            sb(10, 6, 4),
            ori(11, 0, 0x00fe),
            sb(11, 16, 4),
            addiu(12, 0, 1),
            sb(12, 63, 4),
            JR_RA,
            addiu(29, 29, 24),
        ]);
        // __osPackEepWriteData: tx=10, rx=1, cmd=5, end=0xfe, exe=1
        words.extend([
            addiu(29, 29, -24),
            addiu(8, 0, 10),
            sb(8, 4, 4),
            addiu(9, 0, 1),
            sb(9, 5, 4),
            addiu(10, 0, 5),
            sb(10, 6, 4),
            ori(11, 0, 0x00fe),
            sb(11, 16, 4),
            sb(9, 63, 4),
            JR_RA,
            addiu(29, 29, 24),
        ]);
    }

    #[test]
    fn empty_or_no_driver_boot_bank_infers_none_not_sram() {
        let words = vec![NOP; 64];
        let result = infer_cartridge_save_chip(&words, VA_START, &[]);
        assert_eq!(result.chip, InferredCartridgeSave::None);
        assert_eq!(
            result.provenance,
            SaveChipInferenceProvenance::NoBootBankSaveDriver
        );
        assert_eq!(result.chip.save_type(), None);
    }

    #[test]
    fn flash_command_bindings_infer_flash_ram() {
        let words = vec![NOP; 32];
        let bindings = [HostBinding {
            symbol: HostBindingSymbol::OsFlashReadId,
            vram: VA_START,
        }];
        let result = infer_cartridge_save_chip(&words, VA_START, &bindings);
        assert_eq!(result.chip, InferredCartridgeSave::FlashRam);
        assert_eq!(result.provenance, SaveChipInferenceProvenance::FlashBindings);
    }

    #[test]
    fn uncalled_flash_init_beside_eeprom_packers_yields_to_eeprom() {
        let mut words = vec![NOP; 8];
        let dead_flash_init_vram = VA_START;
        append_joybus_eeprom_packers(&mut words);
        let bindings = [HostBinding {
            symbol: HostBindingSymbol::OsFlashInit,
            vram: dead_flash_init_vram,
        }];
        let result = infer_cartridge_save_chip(&words, VA_START, &bindings);
        assert_eq!(result.chip, InferredCartridgeSave::Eeprom4k);
        assert_eq!(
            result.provenance,
            SaveChipInferenceProvenance::Eeprom4kJoybusPack
        );
    }

    #[test]
    fn eeprom_4k_only_sdk_probe_infers_eeprom4k() {
        let mut words = vec![NOP; 8];
        let helper = VA_START;
        let status_vram = VA_START + (words.len() as u32) * 4;
        words.extend(synthetic_eep_status(helper));
        words.extend(synthetic_probe_4k_only(helper, status_vram, helper));
        let result = infer_cartridge_save_chip(&words, VA_START, &[]);
        assert_eq!(result.chip, InferredCartridgeSave::Eeprom4k);
        assert_eq!(
            result.provenance,
            SaveChipInferenceProvenance::Eeprom4kOnlySdk
        );
    }

    #[test]
    fn eeprom_16k_sdk_with_512_byte_caller_bounds_infers_eeprom4k() {
        let mut words = vec![NOP; 8];
        let helper = VA_START;
        let status_vram = VA_START + (words.len() as u32) * 4;
        words.extend(synthetic_eep_status(helper));
        let probe_vram = VA_START + (words.len() as u32) * 4;
        words.extend(synthetic_probe_16k(helper, status_vram, helper));
        let long_vram = append_eep_rw_and_long(&mut words, status_vram);
        // Caller checks `osEepromProbe() != 0`, then reads 512 bytes.
        words.extend([
            addiu(29, 29, -32),
            sw(31, 20, 29),
            jal(probe_vram),
            NOP,
            beq(2, 0, 4),
            NOP,
            addiu(5, 0, 0),
            jal(long_vram),
            addiu(7, 0, 512),
            lw(31, 20, 29),
            JR_RA,
            addiu(29, 29, 32),
        ]);
        let result = infer_cartridge_save_chip(&words, VA_START, &[]);
        assert_eq!(result.chip, InferredCartridgeSave::Eeprom4k);
        assert_eq!(
            result.provenance,
            SaveChipInferenceProvenance::Eeprom4kCallerBounds
        );
    }

    fn message_probe_bank() -> (Vec<u32>, u32) {
        let mut words = vec![NOP; 8];
        let status = VA_START + words.len() as u32 * 4;
        words.extend(synthetic_eep_status(VA_START));
        let probe = VA_START + words.len() as u32 * 4;
        words.extend(synthetic_probe_16k(VA_START, status, VA_START));
        (words, probe)
    }

    #[test]
    fn queued_probe_matches_request_tag_and_reply_slot() {
        let (mut words, probe) = message_probe_bank();
        let send = jal(VA_START);
        let reply = VA_START + (words.len() as u32 + 9) * 4;
        words.extend([
            addiu(29, 29, -32),
            i_type(0x21, 17, 8, 0),
            addiu(9, 0, 77),
            beq(8, 9, 1),
            NOP,
            jal(probe),
            NOP,
            (2 << 26) | ((reply >> 2) & 0x03ff_ffff),
            NOP,
            lw(4, 4, 17),
            send,
            sw(2, 12, 17),
            JR_RA,
            addiu(29, 29, 32),
        ]);
        let sender = VA_START + words.len() as u32 * 4;
        let tag = words.len() + 1;
        words.extend([
            addiu(29, 29, -64),
            addiu(16, 0, 77),
            addiu(5, 29, 24),
            i_type(0x29, 29, 16, 24),
            send,
            NOP,
            jal(VA_START + 4),
            NOP,
            lw(2, 36, 29),
            JR_RA,
            addiu(29, 29, 64),
            jal(sender),
            NOP,
            addiu(3, 0, 1),
            bne(2, 3, 3),
            NOP,
        ]);
        let infer = |w: &[u32]| infer_cartridge_save_chip(w, VA_START, &[]).provenance;
        assert_eq!(
            infer(&words),
            SaveChipInferenceProvenance::Eeprom4kCallerBounds
        );
        words[tag] = addiu(16, 0, 78);
        assert_eq!(
            infer(&words),
            SaveChipInferenceProvenance::Eeprom16kSdkDefault
        );
        words[tag] = addiu(16, 0, 77);
        words[tag + 7] = lw(2, 40, 29);
        assert_eq!(
            infer(&words),
            SaveChipInferenceProvenance::Eeprom16kSdkDefault
        );
    }

    #[test]
    fn table_probe_rejects_type_two_only_when_branch_traps() {
        let (mut words, probe) = message_probe_bank();
        let handler = VA_START + words.len() as u32 * 4;
        words.extend([
            addiu(29, 29, -24),
            jal(probe),
            NOP,
            lw(31, 16, 29),
            JR_RA,
            addiu(29, 29, 24),
        ]);
        let table = VA_START + words.len() as u32 * 4;
        words.extend([0, handler, handler + 24, handler + 48, 0, 0, table, 7 << 24]);
        let dispatch = VA_START + words.len() as u32 * 4;
        words.extend([
            addiu(29, 29, -64),
            i_type(0x29, 29, 4, 32),
            addiu(5, 29, 32),
            jal(VA_START),
            NOP,
            jal(VA_START + 4),
            NOP,
            lw(2, 40, 29),
            JR_RA,
            addiu(29, 29, 64),
        ]);
        let request = VA_START + words.len() as u32 * 4;
        words.extend([
            addiu(29, 29, -24),
            addiu(4, 0, 0x701),
            addu(5, 0, 0),
            jal(dispatch),
            NOP,
            lw(31, 16, 29),
            JR_RA,
            addiu(29, 29, 24),
            jal(request),
            NOP,
            addiu(3, 0, 2),
            beq(2, 3, 4),
            NOP,
            addiu(3, 0, 1),
            beq(2, 3, 3),
            NOP,
            beq(0, 0, -1),
            NOP,
            JR_RA,
            NOP,
        ]);
        let infer = |w: &[u32]| infer_cartridge_save_chip(w, VA_START, &[]).provenance;
        assert_eq!(
            infer(&words),
            SaveChipInferenceProvenance::Eeprom4kCallerBounds
        );
        let trap = words.len() - 4;
        words[trap - 3] = addiu(2, 0, 1);
        assert_eq!(
            infer(&words),
            SaveChipInferenceProvenance::Eeprom16kSdkDefault
        );
        words[trap - 3] = addiu(3, 0, 1);
        words[trap] = NOP;
        assert_eq!(
            infer(&words),
            SaveChipInferenceProvenance::Eeprom16kSdkDefault
        );
    }

    #[test]
    fn eeprom_16k_sdk_with_type_1_check_infers_eeprom4k() {
        let mut words = vec![NOP; 8];
        let helper = VA_START;
        let status_vram = VA_START + (words.len() as u32) * 4;
        words.extend(synthetic_eep_status(helper));
        let probe_vram = VA_START + (words.len() as u32) * 4;
        words.extend(synthetic_probe_16k(helper, status_vram, helper));
        words.extend([
            addiu(29, 29, -24),
            sw(31, 20, 29),
            jal(probe_vram),
            NOP,
            addiu(1, 0, 1),
            beq(2, 1, 1),
            NOP,
            lw(31, 20, 29),
            JR_RA,
            addiu(29, 29, 24),
        ]);
        let result = infer_cartridge_save_chip(&words, VA_START, &[]);
        assert_eq!(result.chip, InferredCartridgeSave::Eeprom4k);
        assert_eq!(
            result.provenance,
            SaveChipInferenceProvenance::Eeprom4kCallerBounds
        );
    }

    #[test]
    fn eeprom_16k_sdk_with_spilled_type_2_check_infers_eeprom16k() {
        let mut words = vec![NOP; 8];
        let helper = VA_START;
        let status_vram = VA_START + (words.len() as u32) * 4;
        words.extend(synthetic_eep_status(helper));
        let probe_vram = VA_START + (words.len() as u32) * 4;
        words.extend(synthetic_probe_16k(helper, status_vram, helper));
        words.extend([
            addiu(29, 29, -48),
            sw(31, 20, 29),
            jal(probe_vram),
            NOP,
            jal(helper),
            sw(2, 44, 29),
            lw(4, 44, 29),
            addiu(1, 0, 2),
            beq(4, 1, 1),
            NOP,
            lw(31, 20, 29),
            JR_RA,
            addiu(29, 29, 48),
        ]);
        let result = infer_cartridge_save_chip(&words, VA_START, &[]);
        assert_eq!(result.chip, InferredCartridgeSave::Eeprom16k);
        assert_eq!(
            result.provenance,
            SaveChipInferenceProvenance::Eeprom16kCallerBounds
        );
    }

    #[test]
    fn eeprom_16k_sdk_without_boot_bank_callers_infers_eeprom16k() {
        let mut words = vec![NOP; 8];
        let helper = VA_START;
        let status_vram = VA_START + (words.len() as u32) * 4;
        words.extend(synthetic_eep_status(helper));
        words.extend(synthetic_probe_16k(helper, status_vram, helper));
        let result = infer_cartridge_save_chip(&words, VA_START, &[]);
        assert_eq!(result.chip, InferredCartridgeSave::Eeprom16k);
        assert_eq!(
            result.provenance,
            SaveChipInferenceProvenance::Eeprom16kSdkDefault
        );
    }

    #[test]
    fn eeprom_16k_sdk_with_high_block_argument_infers_eeprom16k() {
        let mut words = vec![NOP; 8];
        let helper = VA_START;
        let status_vram = VA_START + (words.len() as u32) * 4;
        words.extend(synthetic_eep_status(helper));
        let probe_vram = VA_START + (words.len() as u32) * 4;
        words.extend(synthetic_probe_16k(helper, status_vram, helper));
        let long_vram = append_eep_rw_and_long(&mut words, status_vram);
        words.extend([
            addiu(29, 29, -32),
            sw(31, 20, 29),
            jal(probe_vram),
            NOP,
            addu(16, 2, 0),
            addiu(5, 0, 240),
            jal(long_vram),
            addiu(7, 0, 128),
            lw(31, 20, 29),
            JR_RA,
            addiu(29, 29, 32),
        ]);
        let result = infer_cartridge_save_chip(&words, VA_START, &[]);
        assert_eq!(result.chip, InferredCartridgeSave::Eeprom16k);
        assert_eq!(
            result.provenance,
            SaveChipInferenceProvenance::Eeprom16kCallerBounds
        );
    }

    #[test]
    fn sram_pi_handle_infers_sram_banked() {
        let words = vec![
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
        ];
        let result = infer_cartridge_save_chip(&words, VA_START, &[]);
        assert_eq!(result.chip, InferredCartridgeSave::SramBanked);
        assert_eq!(result.provenance, SaveChipInferenceProvenance::SramPiHandle);
    }

    #[test]
    fn sram_direct_pi_dma_to_dom2_infers_sram_banked() {
        let words = vec![
            lui(8, 0xa460),
            ori(8, 8, 0x0004),
            lui(9, 0x0800),
            ori(9, 9, 0x0000),
            sw(9, 0, 8),
            NOP,
        ];
        let result = infer_cartridge_save_chip(&words, VA_START, &[]);
        assert_eq!(result.chip, InferredCartridgeSave::SramBanked);
        assert_eq!(
            result.provenance,
            SaveChipInferenceProvenance::SramDirectPiDma
        );
    }

    #[test]
    fn sram_direct_dom2_kseg1_access_infers_sram_banked() {
        let words = vec![lui(11, 0xa800), lw(12, 0, 11), JR_RA, NOP, NOP, NOP];
        let result = infer_cartridge_save_chip(&words, VA_START, &[]);
        assert_eq!(result.chip, InferredCartridgeSave::SramBanked);
        assert_eq!(
            result.provenance,
            SaveChipInferenceProvenance::SramDirectPiDma
        );
    }

    fn append_flash_pi_handle_and_cmds(words: &mut Vec<u32>) -> u32 {
        let handle_vram = VA_START + (words.len() as u32) * 4;
        words.extend([
            addiu(29, 29, -24),
            lui(8, 0xa800),
            sw(8, 12, 4),
            addiu(9, 0, 5),
            sb(9, 4, 4),
            sb(9, 5, 4),
            addiu(10, 0, 0x0f),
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
        // FlashRAM command words: Read ID (0xE100), Status (0xD200), Sector Erase (0x4B00).
        words.extend([
            lui(8, 0xe100),
            lui(9, 0xd200),
            lui(10, 0x4b00),
            JR_RA,
            NOP,
        ]);
        handle_vram
    }

    #[test]
    fn called_flash_pi_handle_overrides_generic_eeprom_probe() {
        let mut words = vec![NOP; 8];
        let helper = VA_START;
        let status_vram = VA_START + (words.len() as u32) * 4;
        words.extend(synthetic_eep_status(helper));
        words.extend(synthetic_probe_16k(helper, status_vram, helper));
        let flash_handle_vram = append_flash_pi_handle_and_cmds(&mut words);
        words.extend([
            addiu(29, 29, -24),
            sw(31, 20, 29),
            jal(flash_handle_vram),
            NOP,
            lw(31, 20, 29),
            JR_RA,
            addiu(29, 29, 24),
        ]);
        let result = infer_cartridge_save_chip(&words, VA_START, &[]);
        assert_eq!(result.chip, InferredCartridgeSave::FlashRam);
        assert_eq!(result.provenance, SaveChipInferenceProvenance::FlashPiHandle);
    }

    #[test]
    fn uncalled_flash_pi_handle_infers_flash_without_eeprom_and_yields_with_eeprom() {
        let mut only_flash = vec![NOP; 8];
        append_flash_pi_handle_and_cmds(&mut only_flash);
        let result = infer_cartridge_save_chip(&only_flash, VA_START, &[]);
        assert_eq!(result.chip, InferredCartridgeSave::FlashRam);
        assert_eq!(result.provenance, SaveChipInferenceProvenance::FlashPiHandle);

        let mut with_eeprom = vec![NOP; 8];
        append_flash_pi_handle_and_cmds(&mut with_eeprom);
        append_joybus_eeprom_packers(&mut with_eeprom);
        let result = infer_cartridge_save_chip(&with_eeprom, VA_START, &[]);
        assert_eq!(result.chip, InferredCartridgeSave::Eeprom4k);
        assert_eq!(
            result.provenance,
            SaveChipInferenceProvenance::Eeprom4kJoybusPack
        );
    }

    #[test]
    fn extended_joybus_eeprom_packers_up_to_80_words_infer_eeprom4k() {
        let mut words = vec![NOP; 8];
        // Pad each packer body to 70 words (above old 65-word cutoff, within 80).
        words.push(addiu(29, 29, -24));
        words.extend([
            addiu(8, 0, 2),
            sb(8, 4, 4),
            addiu(9, 0, 8),
            sb(9, 5, 4),
            addiu(10, 0, 4),
            sb(10, 6, 4),
            ori(11, 0, 0x00fe),
            sb(11, 16, 4),
            addiu(12, 0, 1),
            sb(12, 63, 4),
        ]);
        words.extend(std::iter::repeat_n(NOP, 57));
        words.extend([JR_RA, addiu(29, 29, 24)]);

        words.push(addiu(29, 29, -24));
        words.extend([
            addiu(8, 0, 10),
            sb(8, 4, 4),
            addiu(9, 0, 1),
            sb(9, 5, 4),
            addiu(10, 0, 5),
            sb(10, 6, 4),
            ori(11, 0, 0x00fe),
            sb(11, 16, 4),
            sb(9, 63, 4),
        ]);
        words.extend(std::iter::repeat_n(NOP, 58));
        words.extend([JR_RA, addiu(29, 29, 24)]);

        let result = infer_cartridge_save_chip(&words, VA_START, &[]);
        assert_eq!(result.chip, InferredCartridgeSave::Eeprom4k);
        assert_eq!(
            result.provenance,
            SaveChipInferenceProvenance::Eeprom4kJoybusPack
        );
    }

    #[test]
    fn shift_extended_probe_type_2_check_infers_eeprom16k() {
        let mut words = vec![NOP; 8];
        let helper = VA_START;
        let status_vram = VA_START + (words.len() as u32) * 4;
        words.extend(synthetic_eep_status(helper));
        let probe_vram = VA_START + (words.len() as u32) * 4;
        words.extend(synthetic_probe_16k(helper, status_vram, helper));
        let sll_v0_a0_24 = (4u32 << 16) | (2u32 << 11) | (24u32 << 6);
        let sra_v0_v0_24 = (2u32 << 16) | (2u32 << 11) | (24u32 << 6) | 0x03;
        words.extend([
            addiu(29, 29, -32),
            sw(31, 20, 29),
            jal(probe_vram),
            NOP,
            addu(4, 2, 0),
            sll_v0_a0_24,
            sra_v0_v0_24,
            addiu(3, 0, 2),
            beq(2, 3, 1),
            NOP,
            lw(31, 20, 29),
            JR_RA,
            addiu(29, 29, 32),
        ]);
        let result = infer_cartridge_save_chip(&words, VA_START, &[]);
        assert_eq!(result.chip, InferredCartridgeSave::Eeprom16k);
        assert_eq!(
            result.provenance,
            SaveChipInferenceProvenance::Eeprom16kCallerBounds
        );
    }

    #[test]
    fn small_direct_and_wrapper_eeprom_long_bounds_narrow_4k_and_16k() {
        for (block, len, expected_chip, expected_prov) in [
            // Positive control: fixed starting block `$a1 = 0`, forwarded `len = 64`
            // accesses bytes `0..64` (<= 512) -> narrows to 4K.
            (
                Some(0i16),
                64i16,
                InferredCartridgeSave::Eeprom4k,
                SaveChipInferenceProvenance::Eeprom4kCallerBounds,
            ),
            // High starting block `$a1 = 60` + forwarded `len = 64` accesses
            // bytes `480..544` (> 512) -> must detect 16K, never narrow to 4K.
            (
                Some(60i16),
                64i16,
                InferredCartridgeSave::Eeprom16k,
                SaveChipInferenceProvenance::Eeprom16kCallerBounds,
            ),
            // Unknown starting block + forwarded `len = 64` -> fails closed
            // (`Eeprom16kSdkDefault`), never narrows to 4K.
            (
                None,
                64i16,
                InferredCartridgeSave::Eeprom16k,
                SaveChipInferenceProvenance::Eeprom16kSdkDefault,
            ),
            // Unknown starting block + fixed `len = 512` (would trigger `saw_512`)
            // -> still fails closed (`Eeprom16kSdkDefault`), never narrows to 4K.
            (
                None,
                512i16,
                InferredCartridgeSave::Eeprom16k,
                SaveChipInferenceProvenance::Eeprom16kSdkDefault,
            ),
            // Forwarded length > 512 (`1928`) proves 16K even with unknown block.
            (
                None,
                1928i16,
                InferredCartridgeSave::Eeprom16k,
                SaveChipInferenceProvenance::Eeprom16kCallerBounds,
            ),
        ] {
            let mut words = vec![NOP; 8];
            let helper = VA_START;
            let status_vram = VA_START + (words.len() as u32) * 4;
            words.extend(synthetic_eep_status(helper));
            words.extend(synthetic_probe_16k(helper, status_vram, helper));
            let long_vram = append_eep_rw_and_long(&mut words, status_vram);
            // Thin wrapper forwarding o32 stack-homed `$a2` (frame 32 + 8 = 40) to `$a3`
            // and setting `$a1` to `block` (or leaving `$a1` dynamic when `None`).
            let wrapper_vram = VA_START + (words.len() as u32) * 4;
            words.push(addiu(29, 29, -32));
            words.push(sw(31, 20, 29));
            words.push(sw(6, 40, 29));
            if let Some(b) = block {
                words.push(addiu(5, 0, b));
            } else {
                // Load `$a1` dynamically from memory so starting block is unknown.
                words.push(lw(5, 0, 4));
            }
            words.extend([
                jal(long_vram),
                lw(7, 40, 29),
                lw(31, 20, 29),
                JR_RA,
                addiu(29, 29, 32),
            ]);
            // Caller passes `len` in `$a2` (reg 6).
            words.extend([
                addiu(29, 29, -24),
                sw(31, 20, 29),
                jal(wrapper_vram),
                addiu(6, 0, len),
                lw(31, 20, 29),
                JR_RA,
                addiu(29, 29, 24),
            ]);
            let result = infer_cartridge_save_chip(&words, VA_START, &[]);
            assert_eq!(result.chip, expected_chip, "block={block:?} len={len}");
            assert_eq!(result.provenance, expected_prov, "block={block:?} len={len}");
        }
    }

    #[test]
    fn wrapper_forwarding_byte_offset_shift3_and_length_respects_combined_end_byte() {
        for (byte_offset, len, expected_chip, expected_prov) in [
            (
                0i16,
                64i16,
                InferredCartridgeSave::Eeprom4k,
                SaveChipInferenceProvenance::Eeprom4kCallerBounds,
            ),
            (
                480i16,
                64i16,
                InferredCartridgeSave::Eeprom16k,
                SaveChipInferenceProvenance::Eeprom16kCallerBounds,
            ),
            // Byte offset 2048 (`2048 >> 3 == 256`) must NOT wrap to block 0;
            // even without an `andi 0xff` mask or with one, it stays 16K.
            (
                2048i16,
                64i16,
                InferredCartridgeSave::Eeprom16k,
                SaveChipInferenceProvenance::Eeprom16kCallerBounds,
            ),
        ] {
            let mut words = vec![NOP; 8];
            let helper = VA_START;
            let status_vram = VA_START + (words.len() as u32) * 4;
            words.extend(synthetic_eep_status(helper));
            words.extend(synthetic_probe_16k(helper, status_vram, helper));
            let long_vram = append_eep_rw_and_long(&mut words, status_vram);
            // Wrapper: `$a0` = byte_offset -> `$a1 = $a0 >> 3`, `$a2` = len -> `$a3`.
            let sra_a1_a0_3 = (4u32 << 16) | (5u32 << 11) | (3u32 << 6) | 0x03;
            let wrapper_vram = VA_START + (words.len() as u32) * 4;
            words.extend([
                addiu(29, 29, -32),
                sw(31, 20, 29),
                sra_a1_a0_3,
                jal(long_vram),
                addu(7, 6, 0),
                lw(31, 20, 29),
                JR_RA,
                addiu(29, 29, 32),
            ]);
            words.extend([
                addiu(29, 29, -24),
                sw(31, 20, 29),
                addiu(4, 0, byte_offset),
                jal(wrapper_vram),
                addiu(6, 0, len),
                lw(31, 20, 29),
                JR_RA,
                addiu(29, 29, 24),
            ]);
            let result = infer_cartridge_save_chip(&words, VA_START, &[]);
            assert_eq!(result.chip, expected_chip, "offset={byte_offset} len={len}");
            assert_eq!(
                result.provenance, expected_prov,
                "offset={byte_offset} len={len}"
            );
        }
    }

    #[test]
    fn direct_long_call_with_dynamic_block_and_len_512_does_not_narrow_to_4k() {
        let mut words = vec![NOP; 8];
        let helper = VA_START;
        let status_vram = VA_START + (words.len() as u32) * 4;
        words.extend(synthetic_eep_status(helper));
        words.extend(synthetic_probe_16k(helper, status_vram, helper));
        let long_vram = append_eep_rw_and_long(&mut words, status_vram);
        // Caller loads `$a1` dynamically (unknown starting block) and passes fixed `len = 512`.
        words.extend([
            addiu(29, 29, -32),
            sw(31, 20, 29),
            lw(5, 0, 4),
            jal(long_vram),
            addiu(7, 0, 512),
            lw(31, 20, 29),
            JR_RA,
            addiu(29, 29, 32),
        ]);
        let result = infer_cartridge_save_chip(&words, VA_START, &[]);
        assert_eq!(result.chip, InferredCartridgeSave::Eeprom16k);
        assert_eq!(
            result.provenance,
            SaveChipInferenceProvenance::Eeprom16kSdkDefault
        );
    }

    #[test]
    fn unresolved_512_wrapper_with_forwarded_block_blocks_4k_narrowing_beside_512_transfer() {
        for use_div8 in [false, true] {
            let mut words = vec![NOP; 8];
            let helper = VA_START;
            let status_vram = VA_START + (words.len() as u32) * 4;
            words.extend(synthetic_eep_status(helper));
            words.extend(synthetic_probe_16k(helper, status_vram, helper));
            let long_vram = append_eep_rw_and_long(&mut words, status_vram);

            // One statically bounded transfer ending at 512 (`block=0, len=512`).
            words.extend([
                addiu(29, 29, -32),
                sw(31, 20, 29),
                addiu(5, 0, 0),
                jal(long_vram),
                addiu(7, 0, 512),
                lw(31, 20, 29),
                JR_RA,
                addiu(29, 29, 32),
            ]);

            // Plus an unresolved (no boot-bank caller) wrapper with fixed `len=512`
            // and forwarded starting block (`DirectParam` or `Div8Param`).
            let sra_a1_a0_3 = (4u32 << 16) | (5u32 << 11) | (3u32 << 6) | 0x03;
            words.push(addiu(29, 29, -32));
            words.push(sw(31, 20, 29));
            if use_div8 {
                words.push(sra_a1_a0_3);
            } else {
                words.push(addu(5, 4, 0));
            }
            words.extend([
                jal(long_vram),
                addiu(7, 0, 512),
                lw(31, 20, 29),
                JR_RA,
                addiu(29, 29, 32),
            ]);

            let result = infer_cartridge_save_chip(&words, VA_START, &[]);
            assert_eq!(
                result.chip,
                InferredCartridgeSave::Eeprom16k,
                "use_div8={use_div8}"
            );
            assert_eq!(
                result.provenance,
                SaveChipInferenceProvenance::Eeprom16kSdkDefault,
                "use_div8={use_div8}"
            );
        }
    }

    #[test]
    fn dual_size_eeprom_probe_with_called_sram_pi_handle_infers_sram() {
        let mut words = vec![NOP; 8];
        let helper = VA_START;
        let status_vram = VA_START + (words.len() as u32) * 4;
        words.extend(synthetic_eep_status(helper));
        let probe_vram = VA_START + (words.len() as u32) * 4;
        words.extend(synthetic_probe_16k(helper, status_vram, helper));
        // Generic dual-size EEPROM probe caller handling both 4K (1 -> 512) and 16K (2 -> 2048).
        words.extend([
            addiu(29, 29, -32),
            sw(31, 20, 29),
            jal(probe_vram),
            NOP,
            addiu(1, 0, 1),
            beq(2, 1, 3),
            addiu(1, 0, 2),
            beq(2, 1, 3),
            NOP,
            addiu(8, 0, 512),
            addiu(9, 0, 2048),
            lw(31, 20, 29),
            JR_RA,
            addiu(29, 29, 32),
        ]);
        // Called SRAM PI handle initializer.
        let sram_vram = VA_START + (words.len() as u32) * 4;
        words.extend([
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
        words.extend([
            addiu(29, 29, -24),
            sw(31, 20, 29),
            jal(sram_vram),
            NOP,
            lw(31, 20, 29),
            JR_RA,
            addiu(29, 29, 24),
        ]);
        let result = infer_cartridge_save_chip(&words, VA_START, &[]);
        assert_eq!(result.chip, InferredCartridgeSave::SramBanked);
        assert_eq!(result.provenance, SaveChipInferenceProvenance::SramPiHandle);
    }

    fn xori(rt: u32, rs: u32, imm: u16) -> u32 {
        i_type(0x0e, rs, rt, imm)
    }

    fn lbu(rt: u32, off: i16, rs: u32) -> u32 {
        i_type(0x24, rs, rt, off as u16)
    }

    fn sh(rt: u32, off: i16, rs: u32) -> u32 {
        i_type(0x29, rs, rt, off as u16)
    }

    fn sd(rt: u32, off: i16, rs: u32) -> u32 {
        i_type(0x3f, rs, rt, off as u16)
    }

    fn sltiu(rt: u32, rs: u32, imm: u16) -> u32 {
        i_type(0x0b, rs, rt, imm)
    }

    fn homebrew_header(magic: [u8; 2], savetype_byte: u8) -> [u8; 0x40] {
        let mut hdr = [0u8; 0x40];
        hdr[0..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
        hdr[0x3b] = b'N';
        hdr[0x3c..0x3e].copy_from_slice(&magic);
        hdr[0x3f] = savetype_byte;
        hdr
    }

    #[test]
    fn advanced_homebrew_rom_header_decodes_all_supported_save_types() {
        let empty_boot = vec![NOP; 32];
        for (byte_3f, expected_chip) in [
            (0x00, InferredCartridgeSave::None),
            (0x02, InferredCartridgeSave::None), // region-free bit set, save=0
            (0x0e, InferredCartridgeSave::None), // region-free + exp-pak required, save=0
            (0x10, InferredCartridgeSave::Eeprom4k),
            (0x12, InferredCartridgeSave::Eeprom4k), // region-free + EEPROM 4K
            (0x16, InferredCartridgeSave::Eeprom4k), // flags + EEPROM 4K
            (0x20, InferredCartridgeSave::Eeprom16k),
            (0x23, InferredCartridgeSave::Eeprom16k), // RTC + region-free + EEPROM 16K
            (0x30, InferredCartridgeSave::SramBanked),
            (0x32, InferredCartridgeSave::SramBanked),
            (0x50, InferredCartridgeSave::FlashRam),
            (0x52, InferredCartridgeSave::FlashRam),
        ] {
            let hdr = homebrew_header(*b"ED", byte_3f);
            let result = infer_cartridge_save_chip_with_header(&hdr, &empty_boot, VA_START, &[]);
            assert_eq!(result.chip, expected_chip, "byte_3f={byte_3f:#04x}");
            assert_eq!(
                result.provenance,
                SaveChipInferenceProvenance::HomebrewRomHeader,
                "byte_3f={byte_3f:#04x}"
            );
        }
    }

    #[test]
    fn advanced_homebrew_rom_header_ignores_non_ed_and_unsupported_nibbles() {
        let empty_boot = vec![NOP; 32];
        // Commercial header with non-zero revision byte must never match "ED".
        for (magic, byte_3f) in [
            (*b"TS", 0x10),
            (*b"SM", 0x20),
            (*b"ZL", 0x30),
            (*b"E ", 0x50),
            ([0, 0], 0x10),
        ] {
            let hdr = homebrew_header(magic, byte_3f);
            assert_eq!(infer_homebrew_rom_header_save_chip(&hdr), None);
            let result = infer_cartridge_save_chip_with_header(&hdr, &empty_boot, VA_START, &[]);
            assert_eq!(result.chip, InferredCartridgeSave::None);
            assert_eq!(
                result.provenance,
                SaveChipInferenceProvenance::NoBootBankSaveDriver
            );
        }
        // Short header returns None cleanly.
        assert_eq!(infer_homebrew_rom_header_save_chip(&[0u8; 0x3f]), None);

        // Unsupported SRAM sizes (4 = 768K, 6 = 1M) and reserved nibbles (7..=15)
        // do not silently mis-size into 32 KiB SramBanked; they fall through.
        for nibble in [4u8, 6, 7, 15] {
            let hdr = homebrew_header(*b"ED", nibble << 4);
            assert_eq!(
                infer_homebrew_rom_header_save_chip(&hdr),
                None,
                "nibble={nibble}"
            );
        }
    }

    #[test]
    fn libdragon_modern_and_legacy_eeprom_probe_fallback_and_header_precedence() {
        let helper = VA_START;
        let modern_probe = vec![
            addiu(29, 29, -168),
            addiu(2, 0, 0x0103),
            sh(2, 100, 29),
            addiu(2, 0, -2),
            sb(2, 106, 29),
            addiu(2, 0, 1),
            sb(2, 159, 29),
            jal(helper),
            NOP,
            lbu(3, 39, 29),
            lbu(2, 40, 29),
            addiu(3, 0, 0x0080),
            beq(2, 3, 4),
            NOP,
            xori(2, 2, 0x00c0),
            sltiu(2, 2, 1),
            JR_RA,
            addiu(29, 29, 168),
        ];

        let legacy_probe = vec![
            addiu(29, 29, -168),
            lui(3, 0xfe00),
            ori(2, 2, 0xfefe),
            sd(3, 96, 29),
            sd(3, 104, 29),
            sd(2, 32, 29),
            sd(2, 40, 29),
            sd(2, 48, 29),
            sd(2, 56, 29),
            jal(helper),
            NOP,
            lbu(2, 41, 29),
            lbu(3, 40, 29),
            ori(3, 0, 0x8000),
            beq(2, 3, 4),
            NOP,
            xori(2, 2, 0xc000),
            sltiu(2, 2, 1),
            JR_RA,
            addiu(29, 29, 168),
        ];

        for (label, words) in [("modern", &modern_probe), ("legacy", &legacy_probe)] {
            // Without an "ED" header, libdragon's 4K/16K-capable `eeprom_present()`
            // infers 16K EEPROM via `LibdragonEepromProbe`.
            let no_ed = homebrew_header(*b"\0\0", 0x00);
            let fallback = infer_cartridge_save_chip_with_header(&no_ed, words, VA_START, &[]);
            assert_eq!(fallback.chip, InferredCartridgeSave::Eeprom16k, "{label}");
            assert_eq!(
                fallback.provenance,
                SaveChipInferenceProvenance::LibdragonEepromProbe,
                "{label}"
            );

            // With an explicit "ED" 4K header (0x10), the header takes precedence
            // and narrows to exact 4K EEPROM.
            let ed_4k = homebrew_header(*b"ED", 0x10);
            let from_header = infer_cartridge_save_chip_with_header(&ed_4k, words, VA_START, &[]);
            assert_eq!(from_header.chip, InferredCartridgeSave::Eeprom4k, "{label}");
            assert_eq!(
                from_header.provenance,
                SaveChipInferenceProvenance::HomebrewRomHeader,
                "{label}"
            );

            // Explicit "ED" None header (0x02) also takes precedence.
            let ed_none = homebrew_header(*b"ED", 0x02);
            let explicit_none =
                infer_cartridge_save_chip_with_header(&ed_none, words, VA_START, &[]);
            assert_eq!(explicit_none.chip, InferredCartridgeSave::None, "{label}");
            assert_eq!(
                explicit_none.provenance,
                SaveChipInferenceProvenance::HomebrewRomHeader,
                "{label}"
            );
        }
    }
}

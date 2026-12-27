//! Clean-room static inference of cartridge save hardware from boot-bank MIPS
//! code, using only public libultra API semantics and public N64 hardware
//! constants (Joybus channel-4 EEPROM commands, PI Domain 2 Address 2 SRAM
//! handles/DMA, and FlashRAM host bindings).
//!
//! No per-ROM digest, game code, or title lookup table is used anywhere here.
//! When the boot bank carries no recognizable save driver (for example, a
//! Controller-Pak-only title, a save-free cartridge, or a compressed loader
//! stub), inference returns [`InferredCartridgeSave::None`] rather than
//! assuming writable banked SRAM.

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

/// Which static boot-bank evidence established an [`InferredCartridgeSave`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveChipInferenceProvenance {
    /// `osFlash*` bindings discovered in the boot bank.
    FlashBindings,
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

    if let Some(eeprom) = detect_eeprom_inference(boot_words, va_start) {
        return eeprom;
    }

    // An unreferenced `osFlashInit` with no EEPROM drivers still indicates a
    // FlashRAM cartridge whose command wrappers live in an overlay or
    // compressed segment.
    if flash_init_vram.is_some() {
        return CartridgeSaveInference {
            chip: InferredCartridgeSave::FlashRam,
            provenance: SaveChipInferenceProvenance::FlashBindings,
        };
    }

    if has_sram_pi_handle(boot_words) {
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

fn detect_eeprom_inference(words: &[u32], va_start: u32) -> Option<CartridgeSaveInference> {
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
        if sb_count >= 5 && blen <= 65 {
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
        return Some(classify_16k_capable_eeprom(
            words,
            va_start,
            &probes_16,
            &eep_statuses,
        ));
    }

    if has_pack_read && has_pack_write {
        return Some(CartridgeSaveInference {
            chip: InferredCartridgeSave::Eeprom4k,
            provenance: SaveChipInferenceProvenance::Eeprom4kJoybusPack,
        });
    }

    None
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

fn classify_16k_capable_eeprom(
    words: &[u32],
    va_start: u32,
    probes_16: &[u32],
    eep_statuses: &BTreeSet<u32>,
) -> CartridgeSaveInference {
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
    let mut max_end_byte: u32 = 0;
    let mut max_block: u32 = 0;

    for (ci, &word) in words.iter().enumerate() {
        if long_jals.contains(&word) {
            if let Some(f0) = func_start_before(words, ci, 50) {
                save_funcs.insert(va_start + (f0 as u32) * 4);
            }
            let regs = eval_call_arg_regs(words, ci);
            let a1 = regs[5].filter(|&v| v < 0x1000);
            let a3 = regs[7].filter(|&v| v <= 0x1_0000);
            if let Some(block) = a1 {
                max_block = max_block.max(block);
            }
            if let Some(nbytes) = a3 {
                max_end_byte = max_end_byte.max(nbytes);
            }
            if let (Some(block), Some(nbytes)) = (a1, a3) {
                max_end_byte = max_end_byte.max(block.saturating_mul(8).saturating_add(nbytes));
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
        let win_end = words.len().min(ci + 32);
        let mut v_regs = [false; 32];
        v_regs[2] = true;
        let mut v_slots: BTreeSet<i16> = BTreeSet::new();
        let mut consts = [None::<i32>; 32];
        consts[0] = Some(0);

        for &w in &words[win_start..win_end] {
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

    if cmp_2 || max_end_byte > 512 || max_block >= 64 || saw_2048 {
        CartridgeSaveInference {
            chip: InferredCartridgeSave::Eeprom16k,
            provenance: SaveChipInferenceProvenance::Eeprom16kCallerBounds,
        }
    } else if cmp_1 || saw_512 {
        CartridgeSaveInference {
            chip: InferredCartridgeSave::Eeprom4k,
            provenance: SaveChipInferenceProvenance::Eeprom4kCallerBounds,
        }
    } else {
        CartridgeSaveInference {
            chip: InferredCartridgeSave::Eeprom16k,
            provenance: SaveChipInferenceProvenance::Eeprom16kSdkDefault,
        }
    }
}

/// Public libultra SRAM `OSPiHandle` initializer (N64 Programming Manual,
/// `sram.c`): sets `baseAddress = 0xA800_0000` (or physical `0x0800_0000`) and
/// byte-width handle fields `latency=5`, `pulse=0x0C`, `pageSize=0x0D`,
/// `relDuration=2`, `domain=1` without FlashRAM command immediates.
fn has_sram_pi_handle(words: &[u32]) -> bool {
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
            return true;
        }
    }
    false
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
}

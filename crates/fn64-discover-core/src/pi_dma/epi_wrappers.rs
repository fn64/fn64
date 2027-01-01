//! Bounded, fail-closed Cartridge-ROM handle proof and `osEPiStartDma`
//! 1-level / 2-level wrapper verification for `boot_pi_dma`.
//!
//! Provenance:
//! - Public libultra `osEPiStartDma(OSPiHandle *, OSIoMesg *, s32 direction)`
//!   and `osCartRomInit()` manual entries (`OS_READ = 0`, `OS_WRITE = 1`,
//!   `OSIoMesg` offsets `+0x08 dramAddr`, `+0x0c devAddr`, `+0x10 size`).
//! - Public N64 o32 calling convention (`$a0..$a3` = regs `4..=7`, 5th arg at
//!   `$sp + 0x10`, callee-saved `$s0..$s7`, `$gp`, `$sp`, `$fp`).

use super::direct_jal_target;
use crate::cfg::{classify_control, ControlOp};
use crate::hardware_address::direct_mapped_physical_address;
use crate::host_bindings::CartRomInitBinding;
use crate::loaders::VirtualAddress;
use std::collections::{BTreeMap, BTreeSet};

const MAX_LEVEL1_WORDS: usize = 128;
const MAX_LEVEL2_WORDS: usize = 64;
const MAX_WRAPPER_CANDIDATES: usize = 1024;
const MAX_CACHE_LEAF_WORDS: usize = 64;
const MAX_BACKWARD_HANDLE_WORDS: usize = 64;

#[inline]
fn op(word: u32) -> u32 {
    word >> 26
}
#[inline]
fn rs(word: u32) -> u8 {
    ((word >> 21) & 0x1f) as u8
}
#[inline]
fn rt(word: u32) -> u8 {
    ((word >> 16) & 0x1f) as u8
}
#[inline]
fn rd(word: u32) -> u8 {
    ((word >> 11) & 0x1f) as u8
}
#[inline]
fn imm(word: u32) -> i16 {
    (word & 0xffff) as i16
}
#[inline]
fn is_jr_ra(word: u32) -> bool {
    word == 0x03e0_0008
}
#[inline]
fn is_temporary_or_at(reg: u8) -> bool {
    matches!(reg, 1 | 2 | 3 | 8..=15 | 24 | 25)
}
#[inline]
fn is_callee_saved(reg: u8) -> bool {
    matches!(reg, 16..=23 | 28 | 29 | 30)
}

/// Cartridge-ROM `OSPiHandle *` authorities proven from `osCartRomInit()` in `boot`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProvenCartHandles {
    /// Direct constant `OSPiHandle *` VAs returned by a uniquely recognized `osCartRomInit()`.
    pub direct_handles: BTreeSet<u32>,
    /// Direct-mapped RDRAM global word VAs whose sole static store across `boot`
    /// records `$v0` immediately after an authoritative `jal osCartRomInit`, with
    /// no address escape (`addiu`/`ori`) anywhere in `boot`.
    pub global_slots: BTreeSet<u32>,
    /// Entry VA of the uniquely recognized `osCartRomInit()` in `boot`, when available.
    pub cart_rom_init_va: Option<u32>,
}

impl ProvenCartHandles {
    pub fn contains_direct_handle(&self, va: u32) -> bool {
        let Some(pa) = direct_mapped_physical_address(va) else {
            return false;
        };
        self.direct_handles
            .iter()
            .any(|&h| direct_mapped_physical_address(h) == Some(pa))
    }

    pub fn contains_global_slot(&self, va: u32) -> bool {
        let Some(pa) = direct_mapped_physical_address(va) else {
            return false;
        };
        self.global_slots
            .iter()
            .any(|&s| direct_mapped_physical_address(s) == Some(pa))
    }
}

/// Prove direct Cartridge-ROM handles and single-writer `gCartHandle` global
/// slots initialized from an authoritative `jal osCartRomInit` in `boot`.
///
/// Scope boundary of the single-writer global-slot check:
/// - Tracks direct `lui`/`addiu`/`ori`/move-derived constant addresses across
///   the entire `boot` image (including branch/jump delay slots, conditional
///   branch fallthroughs, and callee-saved registers across `jal`) and rejects
///   any slot receiving a competing store or `addiu`/`daddiu`/`ori` address
///   materialization (pointer escape) in `boot`.
/// - Does **not** prove absence of writes via `$gp`-relative addressing,
///   arbitrarily computed dynamic pointers, or code outside `boot` (loaded
///   overlays); recovered loads remain candidate-strength until they clear all
///   downstream `boot_pi_dma` disjointness, executable-corroboration, and
///   clean-decode gates.
pub fn discover_proven_cart_handles(
    boot_words: &[u32],
    boot_va_start: u32,
    cart_init_call_pcs: &[u32],
    cart_init: &CartRomInitBinding,
) -> ProvenCartHandles {
    let mut proven = ProvenCartHandles::default();
    proven.direct_handles.insert(cart_init.handle_vram);
    proven.cart_rom_init_va = Some(cart_init.vram);

    // Map physical slot address -> (canonical VA, set of allowed store word indices).
    let mut candidate_slots: BTreeMap<u32, (u32, BTreeSet<usize>)> = BTreeMap::new();
    for &call_pc in cart_init_call_pcs {
        let Some(delta) = call_pc.checked_sub(boot_va_start) else {
            continue;
        };
        if !delta.is_multiple_of(4) {
            continue;
        }
        let call_idx = (delta / 4) as usize;
        if call_idx + 2 >= boot_words.len() {
            continue;
        }
        let mut consts: [Option<u32>; 32] = [None; 32];
        consts[0] = Some(0);
        let limit = (call_idx + 10).min(boot_words.len());
        let mut record_v0_store = |idx: usize, word: u32, consts: &[Option<u32>; 32]| {
            if op(word) == 0x2b && rt(word) == 2 {
                if let Some(base) = consts[rs(word) as usize] {
                    let slot_va = base.wrapping_add(i32::from(imm(word)) as u32);
                    if let Some(pa) = direct_mapped_physical_address(slot_va) {
                        if pa.is_multiple_of(4)
                            && pa
                                .checked_add(4)
                                .is_some_and(|e| e <= fn64_cpu_runtime::RDRAM_LEN as u32)
                        {
                            candidate_slots
                                .entry(pa)
                                .or_insert_with(|| (slot_va, BTreeSet::new()))
                                .1
                                .insert(idx);
                        }
                    }
                }
            }
        };
        for (idx, &word) in boot_words.iter().enumerate().take(limit).skip(call_idx + 2) {
            match classify_control(word) {
                ControlOp::Plain => {}
                ControlOp::Jal { .. } | ControlOp::Jalr { .. } => {
                    // MIPS executes a subsequent call's delay slot before entering
                    // the callee, so `sw $v0, lo($base)` in that delay slot still
                    // stores `osCartRomInit()`'s return value.
                    if let Some(&delay) = boot_words.get(idx + 1) {
                        if matches!(classify_control(delay), ControlOp::Plain) {
                            record_v0_store(idx + 1, delay, &consts);
                        }
                    }
                    break;
                }
                _ => break,
            }
            if op(word) == 0x2b && rt(word) == 2 {
                record_v0_store(idx, word, &consts);
                continue;
            }
            // Stop if `$v0` is overwritten before being stored.
            if written_gpr(word) == Some(2) {
                break;
            }
            step_const_regs(&mut consts, word);
        }
    }

    if candidate_slots.is_empty() {
        return proven;
    }

    // Reject any candidate slot that receives ANY other store across `boot` or
    // whose address is materialized via `addiu`/`daddiu`/`ori` (preventing
    // pointer escapes). Evaluate delay slots BEFORE resetting control-transfer
    // state so `lui at, hi; jr ra / b L / jal f; sw rX, lo(at)` and
    // `lui a0, hi; jal f; addiu a0, a0, lo` are always caught, and preserve
    // callee-saved `$s0..$s7`/`$gp`/`$sp`/`$fp` across `jal`/`jalr`.
    let mut rejected_phys = BTreeSet::<u32>::new();
    let inspect_word = |consts: &mut [Option<u32>; 32],
                        idx: usize,
                        word: u32,
                        rejected_phys: &mut BTreeSet<u32>| {
        let opcode = op(word);
        if matches!(
            opcode,
            0x28 | 0x29
                | 0x2a
                | 0x2b
                | 0x2c
                | 0x2d
                | 0x2e
                | 0x38
                | 0x39
                | 0x3a
                | 0x3c
                | 0x3d
                | 0x3e
                | 0x3f
        ) {
            if let Some(base) = consts[rs(word) as usize] {
                let addr = base.wrapping_add(i32::from(imm(word)) as u32);
                if let Some(pa) = direct_mapped_physical_address(addr) {
                    let (store_start, store_end) = match opcode {
                        0x28 => (pa, pa.saturating_add(1)),
                        0x29 => (pa, pa.saturating_add(2)),
                        0x2b | 0x38 | 0x39 | 0x3a => (pa, pa.saturating_add(4)),
                        0x2a | 0x2e => (pa & !3, (pa & !3).saturating_add(4)),
                        0x2c | 0x2d => (pa & !7, (pa & !7).saturating_add(8)),
                        _ => (pa, pa.saturating_add(8)),
                    };
                    for (&slot_pa, (_, allowed_indices)) in &candidate_slots {
                        let slot_end = slot_pa + 4;
                        if store_start < slot_end
                            && slot_pa < store_end
                            && !allowed_indices.contains(&idx)
                        {
                            rejected_phys.insert(slot_pa);
                        }
                    }
                }
            }
        }
        step_const_regs(consts, word);
        if matches!(opcode, 0x09 | 0x0d | 0x19) {
            let dst = rt(word);
            if let Some(addr) = consts[dst as usize] {
                if let Some(pa) = direct_mapped_physical_address(addr) {
                    for &slot_pa in candidate_slots.keys() {
                        if pa >= slot_pa
                            && pa < slot_pa + 4
                            && !is_hoisted_readonly_slot_pointer(boot_words, boot_va_start, idx, dst)
                        {
                            rejected_phys.insert(slot_pa);
                        }
                    }
                }
            }
        }
    };

    let mut consts: [Option<u32>; 32] = [None; 32];
    consts[0] = Some(0);
    let mut idx = 0usize;
    while idx < boot_words.len() {
        let word = boot_words[idx];
        let ctrl = classify_control(word);
        inspect_word(&mut consts, idx, word, &mut rejected_phys);
        match ctrl {
            ControlOp::Plain => {
                idx += 1;
            }
            ControlOp::Jal { .. } | ControlOp::Jalr { .. } => {
                if idx + 1 < boot_words.len() {
                    inspect_word(
                        &mut consts,
                        idx + 1,
                        boot_words[idx + 1],
                        &mut rejected_phys,
                    );
                }
                for r in 1..32u8 {
                    if !is_callee_saved(r) {
                        consts[r as usize] = None;
                    }
                }
                consts[0] = Some(0);
                idx += 2;
            }
            ControlOp::Branch { .. } | ControlOp::UntakenBranch { likely: false, .. } => {
                if idx + 1 < boot_words.len() {
                    inspect_word(
                        &mut consts,
                        idx + 1,
                        boot_words[idx + 1],
                        &mut rejected_phys,
                    );
                }
                idx += 2;
            }
            ControlOp::BranchLikely { .. } | ControlOp::UntakenBranch { likely: true, .. } => {
                // Delay slot executes on the taken edge only; inspect it on a
                // copy so the not-taken fallthrough retains pre-slot constants.
                if idx + 1 < boot_words.len() {
                    let mut taken_consts = consts;
                    inspect_word(
                        &mut taken_consts,
                        idx + 1,
                        boot_words[idx + 1],
                        &mut rejected_phys,
                    );
                }
                idx += 2;
            }
            ControlOp::J { .. } | ControlOp::Jr { .. } | ControlOp::UnconditionalBranch { .. } => {
                if idx + 1 < boot_words.len() {
                    inspect_word(
                        &mut consts,
                        idx + 1,
                        boot_words[idx + 1],
                        &mut rejected_phys,
                    );
                }
                consts = [None; 32];
                consts[0] = Some(0);
                idx += 2;
            }
            ControlOp::Trap | ControlOp::Eret | ControlOp::Invalid { .. } => {
                consts = [None; 32];
                consts[0] = Some(0);
                idx += 1;
            }
        }
    }

    for (pa, (va, _)) in candidate_slots {
        if !rejected_phys.contains(&pa) {
            proven.global_slots.insert(va);
        }
    }
    proven
}

fn reads_gpr(word: u32, reg: u8) -> bool {
    if reg == 0 {
        return false;
    }
    match op(word) {
        0x00 => match word & 0x3f {
            0x00 | 0x02 | 0x03 | 0x38 | 0x3a | 0x3b | 0x3c | 0x3e | 0x3f => rt(word) == reg,
            0x0c | 0x0d | 0x0f | 0x10 | 0x12 => false,
            0x08 | 0x09 | 0x11 | 0x13 => rs(word) == reg,
            _ => rs(word) == reg || rt(word) == reg,
        },
        0x01 => rs(word) == reg,
        0x02 | 0x03 | 0x0f => false,
        0x04 | 0x05 | 0x14 | 0x15 => rs(word) == reg || rt(word) == reg,
        0x06 | 0x07 | 0x16 | 0x17 => rs(word) == reg,
        0x08..=0x0e | 0x18..=0x1b => rs(word) == reg,
        0x10..=0x12 => match rs(word) {
            0 | 1 | 2 => false,
            4 | 5 | 6 => rt(word) == reg,
            _ => rs(word) == reg || rt(word) == reg,
        },
        0x20 | 0x21 | 0x23 | 0x24 | 0x25 | 0x27 | 0x2f | 0x30 | 0x31 | 0x34 | 0x35 | 0x37 => {
            rs(word) == reg
        }
        0x22 | 0x26 | 0x28..=0x2e | 0x38..=0x3f => rs(word) == reg || rt(word) == reg,
        _ => true,
    }
}

/// Prove that a hoisted register (callee-saved `$s0..$s7` or non-argument
/// temporary `$at/$v0/$v1/$t0..$t9`) initialized to a candidate `gCartHandle`
/// slot address is used strictly as the base of plain load instructions until
/// unconditionally killed/restored (or clobbered by a direct `jal` for
/// non-argument temporaries) on every reachable path inside a bounded local
/// function window (zero stores, zero copies, zero escapes across `jr $ra` or
/// indirect jumps).
fn is_hoisted_readonly_slot_pointer(
    boot_words: &[u32],
    boot_va_start: u32,
    def_idx: usize,
    reg: u8,
) -> bool {
    const MAX_HOIST_WINDOW: usize = 160;
    let is_temp = is_temporary_or_at(reg);
    if !((16..=23).contains(&reg) || is_temp) {
        return false;
    }
    if def_idx > 0 && !matches!(classify_control(boot_words[def_idx - 1]), ControlOp::Plain) {
        return false;
    }
    let min_idx = def_idx + 1;
    let max_idx = (def_idx + MAX_HOIST_WINDOW).min(boot_words.len());
    if min_idx >= max_idx {
        return false;
    }

    let check_word = |word: u32| -> Result<bool, ()> {
        if matches!(op(word), 0x20 | 0x21 | 0x23 | 0x24 | 0x25 | 0x27) {
            return Ok(rt(word) == reg);
        }
        if reads_gpr(word, reg) {
            return Err(());
        }
        Ok(written_gpr(word) == Some(reg))
    };

    let branch_target_idx = |pc_idx: usize, offset_words: i32| -> Option<usize> {
        let target = (pc_idx as isize + 1).checked_add(offset_words as isize)?;
        let idx = usize::try_from(target).ok()?;
        (min_idx..max_idx).contains(&idx).then_some(idx)
    };

    let mut visited = BTreeSet::new();
    let mut worklist = vec![min_idx];
    while let Some(pc_idx) = worklist.pop() {
        if !(min_idx..max_idx).contains(&pc_idx) {
            return false;
        }
        if !visited.insert(pc_idx) {
            continue;
        }
        let word = boot_words[pc_idx];
        match classify_control(word) {
            ControlOp::Plain => {
                let Ok(killed) = check_word(word) else {
                    return false;
                };
                if !killed {
                    worklist.push(pc_idx + 1);
                }
            }
            ControlOp::Jal { .. } => {
                let Some(&delay) = boot_words.get(pc_idx + 1) else {
                    return false;
                };
                if !matches!(classify_control(delay), ControlOp::Plain) {
                    return false;
                }
                let Ok(killed) = check_word(delay) else {
                    return false;
                };
                // Non-argument temporary registers (`$at/$v0/$v1/$t0..$t9`) are
                // not o32 call arguments and cannot survive across a `jal`.
                if !killed && !is_temp {
                    worklist.push(pc_idx + 2);
                }
            }
            ControlOp::Branch { .. } | ControlOp::BranchLikely { .. } => {
                if reads_gpr(word, reg) {
                    return false;
                }
                let Some(&delay) = boot_words.get(pc_idx + 1) else {
                    return false;
                };
                if !matches!(classify_control(delay), ControlOp::Plain) {
                    return false;
                }
                let Some(target) = branch_target_idx(pc_idx, i32::from(imm(word))) else {
                    return false;
                };
                let Ok(killed_in_delay) = check_word(delay) else {
                    return false;
                };
                if matches!(classify_control(word), ControlOp::BranchLikely { .. }) {
                    if !killed_in_delay {
                        worklist.push(target);
                    }
                    worklist.push(pc_idx + 2);
                } else if !killed_in_delay {
                    worklist.push(target);
                    worklist.push(pc_idx + 2);
                }
            }
            ControlOp::UntakenBranch { likely, .. } => {
                if reads_gpr(word, reg) {
                    return false;
                }
                let Some(&delay) = boot_words.get(pc_idx + 1) else {
                    return false;
                };
                if !matches!(classify_control(delay), ControlOp::Plain) {
                    return false;
                }
                if likely {
                    worklist.push(pc_idx + 2);
                } else {
                    let Ok(killed_in_delay) = check_word(delay) else {
                        return false;
                    };
                    if !killed_in_delay {
                        worklist.push(pc_idx + 2);
                    }
                }
            }
            ControlOp::UnconditionalBranch { .. } => {
                let Some(&delay) = boot_words.get(pc_idx + 1) else {
                    return false;
                };
                if !matches!(classify_control(delay), ControlOp::Plain) {
                    return false;
                }
                let Ok(killed_in_delay) = check_word(delay) else {
                    return false;
                };
                if !killed_in_delay {
                    let Some(target) = branch_target_idx(pc_idx, i32::from(imm(word))) else {
                        return false;
                    };
                    worklist.push(target);
                }
            }
            ControlOp::J { target } => {
                let Some(&delay) = boot_words.get(pc_idx + 1) else {
                    return false;
                };
                if !matches!(classify_control(delay), ControlOp::Plain) {
                    return false;
                }
                let Ok(killed_in_delay) = check_word(delay) else {
                    return false;
                };
                if !killed_in_delay {
                    let pc = boot_va_start.wrapping_add((pc_idx as u32).wrapping_mul(4));
                    let target_va = crate::cfg::region_target(pc, target);
                    let Some(delta) = target_va.checked_sub(boot_va_start) else {
                        return false;
                    };
                    if !delta.is_multiple_of(4) {
                        return false;
                    }
                    let target_idx = (delta / 4) as usize;
                    if !(min_idx..max_idx).contains(&target_idx) {
                        return false;
                    }
                    worklist.push(target_idx);
                }
            }
            ControlOp::Jr { rs: 31 } => {
                let Some(&delay) = boot_words.get(pc_idx + 1) else {
                    return false;
                };
                if !matches!(classify_control(delay), ControlOp::Plain) {
                    return false;
                }
                let Ok(killed_in_delay) = check_word(delay) else {
                    return false;
                };
                if !killed_in_delay {
                    return false;
                }
            }
            ControlOp::Jr { .. }
            | ControlOp::Jalr { .. }
            | ControlOp::Trap
            | ControlOp::Eret
            | ControlOp::Invalid { .. } => return false,
        }
    }
    true
}

fn step_const_regs(consts: &mut [Option<u32>; 32], word: u32) {
    let opcode = op(word);
    match opcode {
        0x0f => {
            let dst = rt(word) as usize;
            if dst != 0 {
                consts[dst] = Some(u32::from(word as u16) << 16);
            }
        }
        0x09 | 0x19 => {
            let dst = rt(word) as usize;
            if dst != 0 {
                consts[dst] =
                    consts[rs(word) as usize].map(|v| v.wrapping_add(i32::from(imm(word)) as u32));
            }
        }
        0x0d => {
            let dst = rt(word) as usize;
            if dst != 0 {
                consts[dst] = consts[rs(word) as usize].map(|v| v | u32::from(word as u16));
            }
        }
        0x00 if matches!(word & 0x7ff, 0x21 | 0x25 | 0x2d) => {
            let dst = rd(word) as usize;
            if dst != 0 {
                consts[dst] = if rt(word) == 0 {
                    consts[rs(word) as usize]
                } else if rs(word) == 0 {
                    consts[rt(word) as usize]
                } else {
                    None
                };
            }
        }
        _ => {
            if let Some(dst) = written_gpr(word) {
                if dst != 0 {
                    consts[dst as usize] = None;
                }
            }
        }
    }
    consts[0] = Some(0);
}

pub(crate) fn written_gpr_pub(word: u32) -> Option<u8> {
    written_gpr(word)
}

fn written_gpr(word: u32) -> Option<u8> {
    let opcode = op(word);
    match opcode {
        0x00 => {
            let funct = word & 0x3f;
            match funct {
                0x08 | 0x0c | 0x0d | 0x0f | 0x11 | 0x13 | 0x18..=0x1f | 0x30..=0x37 => None,
                _ => {
                    let d = rd(word);
                    (d != 0).then_some(d)
                }
            }
        }
        0x01 if matches!(rt(word), 0x10 | 0x11 | 0x12 | 0x13) => Some(31),
        // COP0/COP1/COP2 moves to GPR: mfc*/dmfc*/cfc* (`rs` in `0..=2`).
        0x10 | 0x11 | 0x12 if matches!(rs(word), 0 | 1 | 2) => {
            let d = rt(word);
            (d != 0).then_some(d)
        }
        // ALU immediates, loads (including `ldl`/`ldr`), and `sc`/`scd` (write status to `rt`).
        0x08..=0x0f | 0x18..=0x1b | 0x20..=0x27 | 0x30 | 0x34 | 0x37 | 0x38 | 0x3c => {
            let d = rt(word);
            (d != 0).then_some(d)
        }
        0x03 => Some(31),
        _ => None,
    }
}

/// Check whether register `reg` at direct call `call_index` (including delay
/// slot) holds a proven Cartridge-ROM `OSPiHandle *` (either direct constant
/// handle VA or a load from a proven single-writer `gCartHandle` global slot).
pub fn is_proven_cart_handle_at_call(
    subslice: &[u32],
    call_index: usize,
    reg: u8,
    proven: &ProvenCartHandles,
) -> bool {
    if call_index + 1 >= subslice.len()
        || (proven.direct_handles.is_empty() && proven.global_slots.is_empty())
    {
        return false;
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Val {
        Unknown,
        Const(u32),
        CartHandle,
    }
    let start = call_index.saturating_sub(MAX_BACKWARD_HANDLE_WORDS);
    let mut regs = [Val::Unknown; 32];
    regs[0] = Val::Const(0);

    let step = |regs: &mut [Val; 32], word: u32| {
        let opcode = op(word);
        match opcode {
            0x0f => {
                let d = rt(word) as usize;
                if d != 0 {
                    regs[d] = Val::Const(u32::from(word as u16) << 16);
                }
            }
            0x09 => {
                let d = rt(word) as usize;
                if d != 0 {
                    regs[d] = match regs[rs(word) as usize] {
                        Val::Const(v) => Val::Const(v.wrapping_add(i32::from(imm(word)) as u32)),
                        _ => Val::Unknown,
                    };
                }
            }
            0x0d => {
                let d = rt(word) as usize;
                if d != 0 {
                    regs[d] = match regs[rs(word) as usize] {
                        Val::Const(v) => Val::Const(v | u32::from(word as u16)),
                        _ => Val::Unknown,
                    };
                }
            }
            0x00 if matches!(word & 0x7ff, 0x21 | 0x25 | 0x2d) => {
                let d = rd(word) as usize;
                if d != 0 {
                    regs[d] = if rt(word) == 0 {
                        regs[rs(word) as usize]
                    } else if rs(word) == 0 {
                        regs[rt(word) as usize]
                    } else {
                        Val::Unknown
                    };
                }
            }
            0x23 => {
                let d = rt(word) as usize;
                if d != 0 {
                    regs[d] = match regs[rs(word) as usize] {
                        Val::Const(base) => {
                            let addr = base.wrapping_add(i32::from(imm(word)) as u32);
                            if proven.contains_global_slot(addr) {
                                Val::CartHandle
                            } else {
                                Val::Unknown
                            }
                        }
                        _ => Val::Unknown,
                    };
                }
            }
            _ => {
                if let Some(d) = written_gpr(word) {
                    regs[d as usize] = Val::Unknown;
                }
            }
        }
        regs[0] = Val::Const(0);
    };

    let mut idx = start;
    while idx < call_index {
        let word = subslice[idx];
        match classify_control(word) {
            ControlOp::Plain => {
                step(&mut regs, word);
                idx += 1;
            }
            ControlOp::Jal { .. } => {
                if idx + 1 >= call_index {
                    return false;
                }
                step(&mut regs, subslice[idx + 1]);
                for r in 1..32u8 {
                    if !is_callee_saved(r) {
                        regs[r as usize] = Val::Unknown;
                    }
                }
                idx += 2;
            }
            _ => {
                regs = [Val::Unknown; 32];
                regs[0] = Val::Const(0);
                idx += 2;
            }
        }
    }
    let delay = subslice[call_index + 1];
    if !matches!(classify_control(delay), ControlOp::Plain) {
        return false;
    }
    step(&mut regs, delay);
    match regs[reg as usize] {
        Val::CartHandle => true,
        Val::Const(va) => proven.contains_direct_handle(va),
        Val::Unknown => false,
    }
}

/// Pure VR4300 cache-maintenance leaf verifier (`osInvalDCache`, `osInvalICache`,
/// `osWritebackDCache`): writes only temporaries (`$at, $v0..$v1, $t0..$t9`),
/// performs no memory stores or calls, uses only valid I/D cache ops, and returns.
pub(crate) fn is_cache_maintenance_leaf(words: &[u32]) -> bool {
    let mut pending = vec![0usize];
    let mut seen = [false; MAX_CACHE_LEAF_WORDS];
    let mut returned = false;
    let mut saw_cache = false;

    let leaf_arith = |word: u32| -> bool {
        if word == 0 {
            return true;
        }
        let dest = match op(word) {
            0 if matches!(word & 0x7ff, 0x21 | 0x23 | 0x25 | 0x2b | 0x2d) => rd(word),
            9 | 12 | 13 | 15 => rt(word),
            _ => return false,
        };
        is_temporary_or_at(dest)
    };

    while let Some(i) = pending.pop() {
        let Some(&word) = words.get(i) else {
            return false;
        };
        if i >= MAX_CACHE_LEAF_WORDS {
            return false;
        }
        if std::mem::replace(&mut seen[i], true) {
            continue;
        }
        if is_jr_ra(word) {
            if !words.get(i + 1).is_some_and(|&slot| leaf_arith(slot)) {
                return false;
            }
            returned = true;
        } else if matches!(op(word), 4..=6) {
            let Some(target) = (i + 1).checked_add_signed(isize::from(imm(word))) else {
                return false;
            };
            if !words.get(i + 1).is_some_and(|&slot| leaf_arith(slot)) {
                return false;
            }
            pending.push(target);
            pending.push(i + 2);
        } else {
            if op(word) == 0x2f && matches!(rt(word), 0 | 1 | 16 | 17 | 21 | 25) {
                saw_cache = true;
            } else if !leaf_arith(word) {
                return false;
            }
            pending.push(i + 1);
        }
    }
    saw_cache && returned
}

/// Argument slot in o32 calling convention.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EpiParamSlot {
    Reg(u8),
    StackArg(i32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpiHandleSource {
    ProvenCart,
    Param(EpiParamSlot),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpiDirectionSource {
    FixedRead,
    Param(EpiParamSlot),
}

/// Verified 1-level wrapper directly calling `osEPiStartDma`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpiLevel1Wrapper {
    pub entry_va: u32,
    pub nested_dma_call_pc: u32,
    pub handle: EpiHandleSource,
    pub direction: EpiDirectionSource,
    pub dram: EpiParamSlot,
    pub device: EpiParamSlot,
    pub size: EpiParamSlot,
    /// `true` when the wrapper passes `dram` through a pure `| 0x8000_0000`
    /// KSEG0-normalization leaf before storing `mb.dramAddr`.
    pub dram_or_kseg0: bool,
}

/// Pure leaf KSEG0-normalizer (`$v0 = $a0 | 0x8000_0000`): performs zero
/// memory accesses, zero calls, zero branches, and writes only temporaries.
fn is_kseg0_or_leaf(words: &[u32]) -> bool {
    let is_or_v0_a0 = |w: u32, tmp: u8| -> bool {
        op(w) == 0x00
            && (w & 0x7ff) == 0x25
            && rd(w) == 2
            && ((rs(w) == 4 && rt(w) == tmp) || (rs(w) == tmp && rt(w) == 4))
    };
    let Some(&w0) = words.first() else {
        return false;
    };
    if op(w0) != 0x0f || rs(w0) != 0 || (w0 & 0xffff) != 0x8000 {
        return false;
    }
    let tmp = rt(w0);
    if !is_temporary_or_at(tmp) {
        return false;
    }
    // 3-instruction form: `lui $tmp, 0x8000; jr $ra; or $v0, $a0, $tmp`
    if words.len() >= 3 && is_jr_ra(words[1]) && is_or_v0_a0(words[2], tmp) {
        return true;
    }
    // 4-instruction form: `lui $tmp, 0x8000; or $v0, $a0, $tmp; jr $ra; nop`
    words.len() >= 4 && is_or_v0_a0(words[1], tmp) && is_jr_ra(words[2]) && words[3] == 0
}

/// Pure leaf message-queue initializer (`osCreateMesgQueue(mq, msg, count)`):
/// writes only struct fields of `$a0` (`$a0 + 0..+24`), modifies only
/// temporaries, performs zero calls or indirect jumps, and returns via `jr $ra`.
fn is_create_mesg_queue_leaf(words: &[u32]) -> bool {
    const MAX_MQ_LEAF_WORDS: usize = 20;
    let mut saw_a0_store = false;
    for (i, &word) in words.iter().take(MAX_MQ_LEAF_WORDS).enumerate() {
        let ok_plain = |w: u32, saw_store: &mut bool| -> bool {
            if w == 0 {
                return true;
            }
            match op(w) {
                0x0f | 0x09 | 0x0d => is_temporary_or_at(rt(w)),
                0x00 if matches!(w & 0x7ff, 0x21 | 0x25 | 0x2d) => is_temporary_or_at(rd(w)),
                0x2b if rs(w) == 4 => {
                    let off = imm(w);
                    if (0..=20).contains(&off) && off % 4 == 0 {
                        *saw_store = true;
                        true
                    } else {
                        false
                    }
                }
                _ => false,
            }
        };
        if is_jr_ra(word) {
            return words
                .get(i + 1)
                .is_some_and(|&delay| ok_plain(delay, &mut saw_a0_store))
                && saw_a0_store;
        }
        if !matches!(classify_control(word), ControlOp::Plain)
            || !ok_plain(word, &mut saw_a0_store)
        {
            return false;
        }
    }
    false
}

/// Verified Cartridge-ROM read wrapper (either 1-level over `osEPiStartDma`
/// or 2-level over a verified [`EpiLevel1Wrapper`]) with `dram`, `device`,
/// and `size` in distinct o32 argument registers `$a0..$a3`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpiCartReadWrapper {
    pub entry_va: u32,
    pub nested_call_pc: u32,
    pub dram_register: u8,
    pub device_register: u8,
    pub size_register: u8,
    pub two_level_target: Option<u32>,
    /// Minimum transfer byte length required for the verified fast path (0 when
    /// unconditional; > 0 when a small-length bounce guard handles `len < min_size`).
    pub min_size: u32,
    /// `true` when `dram_register` is ORed with `0x8000_0000` by a pure leaf
    /// inside the wrapper before DMA submission.
    pub dram_or_kseg0: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EpiVal {
    Unknown,
    Const(u32),
    Stack(i32),
    Arg(EpiParamSlot),
    Kseg0Arg(EpiParamSlot),
    CartHandle,
}

impl EpiVal {
    fn join(self, other: Self) -> Self {
        if self == other {
            self
        } else {
            Self::Unknown
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EpiObservedCall {
    call_pc: u32,
    handle: EpiHandleSource,
    direction: EpiDirectionSource,
    dram: EpiParamSlot,
    dram_or_kseg0: bool,
    device: EpiParamSlot,
    size: EpiParamSlot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EpiState {
    regs: [EpiVal; 32],
    stack: BTreeMap<i32, EpiVal>,
    mem: BTreeMap<u32, EpiVal>,
    saw_dma: Option<EpiObservedCall>,
    /// Set on any store that writes PI MMIO or mutates routing fields
    /// (`next`/`domain`/`baseAddress`) of a proven `OSPiHandle`.
    unsafe_store: bool,
}

impl EpiState {
    fn entry() -> Self {
        let mut regs = [EpiVal::Unknown; 32];
        regs[0] = EpiVal::Const(0);
        for r in 4..=7u8 {
            regs[r as usize] = EpiVal::Arg(EpiParamSlot::Reg(r));
        }
        regs[29] = EpiVal::Stack(0);
        Self {
            regs,
            stack: BTreeMap::new(),
            mem: BTreeMap::new(),
            saw_dma: None,
            unsafe_store: false,
        }
    }

    fn join(&self, other: &Self) -> Option<Self> {
        if self.unsafe_store || other.unsafe_store {
            return None;
        }
        let saw_dma = match (&self.saw_dma, &other.saw_dma) {
            (None, None) => None,
            (Some(a), Some(b)) if a == b => Some(a.clone()),
            _ => return None,
        };
        let mut regs = [EpiVal::Unknown; 32];
        for r in 0..32 {
            regs[r] = self.regs[r].join(other.regs[r]);
        }
        let mut stack = BTreeMap::new();
        for (&k, &v) in &self.stack {
            if let Some(&v2) = other.stack.get(&k) {
                let joined = v.join(v2);
                if joined != EpiVal::Unknown {
                    stack.insert(k, joined);
                }
            }
        }
        let mut mem = BTreeMap::new();
        for (&k, &v) in &self.mem {
            if let Some(&v2) = other.mem.get(&k) {
                let joined = v.join(v2);
                if joined != EpiVal::Unknown {
                    mem.insert(k, joined);
                }
            }
        }
        Some(Self {
            regs,
            stack,
            mem,
            saw_dma,
            unsafe_store: false,
        })
    }

    fn step_plain(&mut self, word: u32, proven: &ProvenCartHandles) {
        let opcode = op(word);
        match opcode {
            0x0f => {
                let d = rt(word) as usize;
                if d != 0 {
                    self.regs[d] = EpiVal::Const(u32::from(word as u16) << 16);
                }
            }
            0x09 => {
                let d = rt(word) as usize;
                if d != 0 {
                    let delta = i32::from(imm(word));
                    self.regs[d] = match self.regs[rs(word) as usize] {
                        EpiVal::Const(v) => EpiVal::Const(v.wrapping_add(delta as u32)),
                        EpiVal::Stack(off) => off
                            .checked_add(delta)
                            .map_or(EpiVal::Unknown, EpiVal::Stack),
                        other if delta == 0 => other,
                        _ => EpiVal::Unknown,
                    };
                }
            }
            0x0d => {
                let d = rt(word) as usize;
                if d != 0 {
                    let mask = u32::from(word as u16);
                    self.regs[d] = match self.regs[rs(word) as usize] {
                        EpiVal::Const(v) => EpiVal::Const(v | mask),
                        other if mask == 0 => other,
                        _ => EpiVal::Unknown,
                    };
                }
            }
            0x00 if matches!(word & 0x7ff, 0x21 | 0x25 | 0x2d) => {
                let d = rd(word) as usize;
                if d != 0 {
                    self.regs[d] = if rt(word) == 0 {
                        self.regs[rs(word) as usize]
                    } else if rs(word) == 0 {
                        self.regs[rt(word) as usize]
                    } else {
                        EpiVal::Unknown
                    };
                }
            }
            0x23 => {
                let d = rt(word) as usize;
                if d != 0 {
                    let delta = i32::from(imm(word));
                    self.regs[d] = match self.regs[rs(word) as usize] {
                        EpiVal::Stack(base) => match base.checked_add(delta) {
                            Some(slot) => self.stack.get(&slot).copied().unwrap_or(if slot == 16 {
                                EpiVal::Arg(EpiParamSlot::StackArg(16))
                            } else {
                                EpiVal::Unknown
                            }),
                            None => EpiVal::Unknown,
                        },
                        EpiVal::Const(base) => {
                            let addr = base.wrapping_add(delta as u32);
                            if proven.contains_global_slot(addr) {
                                EpiVal::CartHandle
                            } else {
                                self.mem.get(&addr).copied().unwrap_or(EpiVal::Unknown)
                            }
                        }
                        _ => EpiVal::Unknown,
                    };
                }
            }
            0x2b => {
                let delta = i32::from(imm(word));
                let val = self.regs[rt(word) as usize];
                match self.regs[rs(word) as usize] {
                    EpiVal::Stack(base) => {
                        if let Some(slot) = base.checked_add(delta) {
                            self.stack.insert(slot, val);
                        } else {
                            self.stack.clear();
                        }
                    }
                    EpiVal::Const(base) => {
                        let addr = base.wrapping_add(delta as u32);
                        if direct_mapped_physical_address(addr)
                            .is_some_and(|pa| (0x0460_0000..=0x0460_0038).contains(&pa))
                        {
                            self.unsafe_store = true;
                        }
                        self.mem.insert(addr, val);
                    }
                    EpiVal::CartHandle => {
                        // Permit benign non-routing `OSPiHandle` timing/cmdType
                        // word writes at offsets +0x10 / +0x14 (strictly past
                        // `domain` +0x09 and `baseAddress` +0x0c) only when
                        // disjoint from tracked `mem` addresses. Reject any
                        // store to routing fields (< 16) or out-of-range offsets.
                        if matches!(delta, 16 | 20) && !proven.direct_handles.is_empty() {
                            let overlaps_mem = proven.direct_handles.iter().any(|&h| {
                                let Some(h_pa) = direct_mapped_physical_address(h) else {
                                    return true;
                                };
                                self.mem.keys().any(|&a| {
                                    direct_mapped_physical_address(a).is_none_or(|a_pa| {
                                        a_pa >= h_pa && a_pa < h_pa.saturating_add(0x74)
                                    })
                                })
                            });
                            if overlaps_mem {
                                self.mem.clear();
                            }
                        } else {
                            self.unsafe_store = true;
                            self.mem.clear();
                            self.stack.clear();
                        }
                    }
                    _ => {
                        self.mem.clear();
                        self.stack.clear();
                    }
                }
            }
            0x28 | 0x29 => {
                // `sb`/`sh` into a known message header (e.g. `hdr.pri`, `hdr.status`)
                // leaves word-aligned `+0x08/+0x0c/+0x10` fields intact unless overlapping.
                let delta = i32::from(imm(word));
                match self.regs[rs(word) as usize] {
                    EpiVal::Stack(base) => {
                        if let Some(slot) = base.checked_add(delta) {
                            let aligned = slot & !3;
                            self.stack.remove(&aligned);
                        }
                    }
                    EpiVal::Const(base) => {
                        let addr = base.wrapping_add(delta as u32);
                        if direct_mapped_physical_address(addr)
                            .is_some_and(|pa| (0x0460_0000..=0x0460_0038).contains(&pa))
                        {
                            self.unsafe_store = true;
                        }
                        let aligned = addr & !3;
                        self.mem.remove(&aligned);
                    }
                    EpiVal::CartHandle => {
                        // Sub-word stores to `OSPiHandle` may alter `domain` (+0x09)
                        // or `baseAddress` (+0x0c); fail closed.
                        self.unsafe_store = true;
                        self.mem.clear();
                        self.stack.clear();
                    }
                    _ => {
                        self.mem.clear();
                        self.stack.clear();
                    }
                }
            }
            0x2a | 0x2c | 0x2d | 0x2e | 0x38 | 0x39 | 0x3a | 0x3c | 0x3d | 0x3e | 0x3f => {
                self.mem.clear();
                self.stack.clear();
                if let Some(d) = written_gpr(word) {
                    self.regs[d as usize] = EpiVal::Unknown;
                }
            }
            _ => {
                if let Some(d) = written_gpr(word) {
                    self.regs[d as usize] = EpiVal::Unknown;
                }
            }
        }
        self.regs[0] = EpiVal::Const(0);
    }

    fn clobber_call(&mut self, preserve_mem: bool) {
        for r in 1..32u8 {
            if !is_callee_saved(r) {
                self.regs[r as usize] = EpiVal::Unknown;
            }
        }
        if !preserve_mem {
            self.mem.clear();
        }
        self.regs[0] = EpiVal::Const(0);
    }

    fn read_msg_word(&self, mb: EpiVal, offset: i32) -> EpiVal {
        match mb {
            EpiVal::Stack(base) => base
                .checked_add(offset)
                .and_then(|s| self.stack.get(&s).copied())
                .unwrap_or(EpiVal::Unknown),
            EpiVal::Const(base) => self
                .mem
                .get(&base.wrapping_add(offset as u32))
                .copied()
                .unwrap_or(EpiVal::Unknown),
            _ => EpiVal::Unknown,
        }
    }

    fn read_param(&self, slot: EpiParamSlot) -> EpiVal {
        match slot {
            EpiParamSlot::Reg(r) => self.regs[r as usize],
            EpiParamSlot::StackArg(off) => match self.regs[29] {
                EpiVal::Stack(sp) => sp
                    .checked_add(off)
                    .and_then(|s| self.stack.get(&s).copied())
                    .unwrap_or(EpiVal::Unknown),
                _ => EpiVal::Unknown,
            },
        }
    }
}

/// Fallback structural recognizer for SDK 2.0H+ `osCartRomInit()` routines
/// that read cartridge domain-1 timing via `osPiRawReadIo(0, &local)` rather
/// than direct `0xa460_0010..0xa460_0020` MMIO loads. Proves the exact
/// `OSPiHandle` field stores (`type = 0` at `+4`, timing bytes at `+5..+8`,
/// `domain = 0` at `+9`, `baseAddress = 0xb000_0000 | 0x1000_0000` at `+12`,
/// `speed = 0` at `+16`), frame restoration, and unique match across `boot`.
pub fn discover_sdk20h_cart_rom_init_binding(
    boot_words: &[u32],
    boot_va_start: u32,
) -> Option<CartRomInitBinding> {
    const WINDOW: usize = 72;
    let mut jal_targets = BTreeSet::<usize>::new();
    for (idx, &word) in boot_words.iter().enumerate() {
        let pc = boot_va_start.wrapping_add((idx as u32).wrapping_mul(4));
        if let Some(target) = direct_jal_target(word, VirtualAddress::new(pc)) {
            let delta = target.wrapping_sub(boot_va_start);
            if delta.is_multiple_of(4) && (delta as usize) / 4 < boot_words.len() {
                jal_targets.insert((delta as usize) / 4);
            }
        }
    }

    let mut matches: Vec<CartRomInitBinding> = Vec::new();
    for index in 0..boot_words.len() {
        let w0 = boot_words[index];
        // Prologue must open a negative 8-byte-aligned stack frame.
        if op(w0) != 0x09 || rs(w0) != 29 || rt(w0) != 29 {
            continue;
        }
        let frame = imm(w0);
        if frame >= 0 || (-frame) < 16 || (-frame) % 8 != 0 {
            continue;
        }
        let restore = -frame;
        let entry_idx = if jal_targets.contains(&index) {
            index
        } else {
            let mut found = index;
            for back in 1..=3usize {
                if let Some(cand) = index.checked_sub(back) {
                    if jal_targets.contains(&cand)
                        && boot_words[cand..index].iter().all(|&w| {
                            matches!(classify_control(w), ControlOp::Plain)
                                && !(op(w) == 0x09 && rs(w) == 29 && rt(w) == 29)
                        })
                    {
                        found = cand;
                        break;
                    }
                }
            }
            found
        };
        let slice = &boot_words[index..(index + WINDOW).min(boot_words.len())];
        if slice.len() < 24 {
            continue;
        }
        let mut regs: [Option<u32>; 32] = [None; 32];
        regs[0] = Some(0);
        let mut zero_byte_stores = BTreeSet::<u32>::new();
        let mut any_byte_stores = BTreeSet::<u32>::new();
        let mut zero_word_stores = BTreeSet::<u32>::new();
        let mut cart_base_stores = BTreeSet::<u32>::new();
        let mut frame_restored = false;
        let mut returned_handle = None;

        let mut step = |word: u32, regs: &mut [Option<u32>; 32], restored: &mut bool| {
            if op(word) == 0x09 && rs(word) == 29 && rt(word) == 29 && imm(word) == restore {
                *restored = true;
                return;
            }
            match op(word) {
                0x0f => {
                    let d = rt(word) as usize;
                    if d != 0 {
                        regs[d] = Some(u32::from(word as u16) << 16);
                    }
                }
                0x09 => {
                    let d = rt(word) as usize;
                    if d != 0 {
                        regs[d] = regs[rs(word) as usize]
                            .map(|v| v.wrapping_add(i32::from(imm(word)) as u32));
                    }
                }
                0x0d => {
                    let d = rt(word) as usize;
                    if d != 0 {
                        regs[d] = regs[rs(word) as usize].map(|v| v | u32::from(word as u16));
                    }
                }
                0x00 if matches!(word & 0x7ff, 0x21 | 0x25 | 0x2d) => {
                    let d = rd(word) as usize;
                    if d != 0 {
                        regs[d] = if rt(word) == 0 {
                            regs[rs(word) as usize]
                        } else if rs(word) == 0 {
                            regs[rt(word) as usize]
                        } else {
                            None
                        };
                    }
                }
                0x28 => {
                    if let Some(base) = regs[rs(word) as usize] {
                        let addr = base.wrapping_add(i32::from(imm(word)) as u32);
                        any_byte_stores.insert(addr);
                        if regs[rt(word) as usize] == Some(0) {
                            zero_byte_stores.insert(addr);
                        }
                    }
                }
                0x2b => {
                    if let Some(base) = regs[rs(word) as usize] {
                        let addr = base.wrapping_add(i32::from(imm(word)) as u32);
                        match regs[rt(word) as usize] {
                            Some(0) => {
                                zero_word_stores.insert(addr);
                            }
                            Some(0xb000_0000) | Some(0x1000_0000) => {
                                cart_base_stores.insert(addr);
                            }
                            _ => {}
                        }
                    }
                }
                0x01..=0x07 | 0x14..=0x17 => {}
                _ => {
                    if let Some(d) = written_gpr(word) {
                        regs[d as usize] = None;
                    }
                }
            }
            regs[0] = Some(0);
        };

        let mut i = 1usize;
        while i < slice.len() {
            let w = slice[i];
            if is_jr_ra(w) {
                if let Some(&d) = slice.get(i + 1) {
                    step(d, &mut regs, &mut frame_restored);
                }
                if frame_restored {
                    returned_handle = regs[2];
                }
                break;
            }
            if matches!(classify_control(w), ControlOp::Jal { .. }) {
                if let Some(&d) = slice.get(i + 1) {
                    step(d, &mut regs, &mut frame_restored);
                }
                for r in 1..32u8 {
                    if !is_callee_saved(r) {
                        regs[r as usize] = None;
                    }
                }
                i += 2;
                continue;
            }
            step(w, &mut regs, &mut frame_restored);
            i += 1;
        }

        let Some(handle_va) = returned_handle else {
            continue;
        };
        if !handle_va.is_multiple_of(4) {
            continue;
        }
        let Some(phys) = direct_mapped_physical_address(handle_va) else {
            continue;
        };
        if phys.checked_add(0x74).is_none_or(|e| e > fn64_cpu_runtime::RDRAM_LEN as u32) {
            continue;
        }
        let ok = zero_byte_stores.contains(&handle_va.wrapping_add(4))
            && any_byte_stores.contains(&handle_va.wrapping_add(5))
            && any_byte_stores.contains(&handle_va.wrapping_add(6))
            && any_byte_stores.contains(&handle_va.wrapping_add(7))
            && any_byte_stores.contains(&handle_va.wrapping_add(8))
            && zero_byte_stores.contains(&handle_va.wrapping_add(9))
            && cart_base_stores.contains(&handle_va.wrapping_add(12))
            && zero_word_stores.contains(&handle_va.wrapping_add(16));
        if ok {
            let vram = boot_va_start.wrapping_add((entry_idx as u32).wrapping_mul(4));
            matches.push(CartRomInitBinding {
                vram,
                handle_vram: handle_va,
            });
            if matches.len() > 1 {
                return None;
            }
        }
    }
    (matches.len() == 1).then(|| matches[0])
}

/// Infer verified 1-level `osEPiStartDma` wrappers and 1-/2-level Cartridge-ROM
/// read wrappers inside `words`.
pub fn infer_epi_start_dma_wrappers(
    words: &[u32],
    image_va_start: u32,
    os_epi_start_dma: VirtualAddress,
    os_recv_mesg: Option<VirtualAddress>,
    proven_handles: &ProvenCartHandles,
) -> (Vec<EpiLevel1Wrapper>, Vec<EpiCartReadWrapper>) {
    let mut callers = BTreeMap::<u32, Vec<u32>>::new();
    let mut epi_call_indices = Vec::<usize>::new();

    for (index, &word) in words.iter().enumerate() {
        let pc = image_va_start.wrapping_add((index as u32).wrapping_mul(4));
        if let Some(target) = direct_jal_target(word, VirtualAddress::new(pc)) {
            if target == os_epi_start_dma.get() {
                epi_call_indices.push(index);
                continue;
            }
            let offset = target.wrapping_sub(image_va_start);
            if offset.is_multiple_of(4) && (offset as usize) / 4 < words.len() {
                callers.entry(target).or_default().push(pc);
            }
        }
    }
    if epi_call_indices.is_empty() {
        return (Vec::new(), Vec::new());
    }

    let mut level1 = Vec::new();
    let mut examined = 0usize;
    for &entry_va in callers.keys() {
        let entry_idx = (entry_va.wrapping_sub(image_va_start) / 4) as usize;
        let window_end = (entry_idx + MAX_LEVEL1_WORDS).min(words.len());
        let has_epi_in_window = epi_call_indices
            .binary_search(&entry_idx)
            .map_or_else(|pos| epi_call_indices.get(pos).copied(), Some)
            .is_some_and(|idx| idx < window_end);
        if !has_epi_in_window {
            continue;
        }
        if examined >= MAX_WRAPPER_CANDIDATES {
            break;
        }
        examined += 1;
        if let Some(wrapper) = verify_epi_level1_wrapper(
            words,
            image_va_start,
            entry_idx,
            window_end,
            os_epi_start_dma.get(),
            os_recv_mesg.map(|v| v.get()),
            proven_handles,
        )
        .or_else(|| {
            verify_chunked_epi_level1_wrapper(
                words,
                image_va_start,
                entry_idx,
                window_end,
                os_epi_start_dma.get(),
                os_recv_mesg.map(|v| v.get()),
                proven_handles,
            )
        }) {
            level1.push(wrapper);
        }
    }

    let mut cart_read_wrappers = Vec::new();
    for l1 in &level1 {
        if l1.handle == EpiHandleSource::ProvenCart && l1.direction == EpiDirectionSource::FixedRead
        {
            if let (
                EpiParamSlot::Reg(dram_register),
                EpiParamSlot::Reg(device_register),
                EpiParamSlot::Reg(size_register),
            ) = (l1.dram, l1.device, l1.size)
            {
                cart_read_wrappers.push(EpiCartReadWrapper {
                    entry_va: l1.entry_va,
                    nested_call_pc: l1.nested_dma_call_pc,
                    dram_register,
                    device_register,
                    size_register,
                    two_level_target: None,
                    min_size: 0,
                    dram_or_kseg0: l1.dram_or_kseg0,
                });
            }
        }

        // Level-2 wrappers calling this Level-1 wrapper with a proven
        // Cartridge-ROM handle and fixed `OS_READ (0)` direction (including
        // small-size bounce-guard / even-rounding fast-path wrappers).
        let l1_call_indices: Vec<usize> = words
            .iter()
            .enumerate()
            .filter_map(|(idx, &word)| {
                let pc = image_va_start.wrapping_add((idx as u32).wrapping_mul(4));
                (direct_jal_target(word, VirtualAddress::new(pc)) == Some(l1.entry_va))
                    .then_some(idx)
            })
            .collect();
        if l1_call_indices.is_empty() {
            continue;
        }
        let mut l2_examined = 0usize;
        for &entry_va in callers.keys() {
            if entry_va == l1.entry_va {
                continue;
            }
            let entry_idx = (entry_va.wrapping_sub(image_va_start) / 4) as usize;
            let window_end = (entry_idx + MAX_LEVEL2_WORDS).min(words.len());
            let has_l1_in_window = l1_call_indices
                .binary_search(&entry_idx)
                .map_or_else(|pos| l1_call_indices.get(pos).copied(), Some)
                .is_some_and(|idx| idx < window_end);
            if !has_l1_in_window {
                continue;
            }
            if l2_examined >= MAX_WRAPPER_CANDIDATES {
                break;
            }
            l2_examined += 1;
            if let Some(wrapper) = verify_epi_level2_wrapper(
                words,
                image_va_start,
                entry_idx,
                window_end,
                l1,
                proven_handles,
            ) {
                cart_read_wrappers.push(wrapper);
            }
        }
    }

    (level1, cart_read_wrappers)
}

fn verify_epi_level1_wrapper(
    words: &[u32],
    image_va_start: u32,
    entry_idx: usize,
    window_end: usize,
    os_epi_start_dma: u32,
    os_recv_mesg: Option<u32>,
    proven: &ProvenCartHandles,
) -> Option<EpiLevel1Wrapper> {
    let window = &words[entry_idx..window_end];
    let entry_va = image_va_start.wrapping_add((entry_idx as u32).wrapping_mul(4));

    // Forward acyclic propagation over indices `0..window.len()`.
    let mut states: BTreeMap<usize, EpiState> = BTreeMap::new();
    states.insert(0, EpiState::entry());
    let mut returned_obs: Option<EpiObservedCall> = None;
    let mut saw_return = false;

    for i in 0..window.len() {
        let Some(mut state) = states.remove(&i) else {
            continue;
        };
        let word = window[i];
        let pc = entry_va.wrapping_add((i as u32).wrapping_mul(4));

        if is_jr_ra(word) {
            let delay = *window.get(i + 1)?;
            if !matches!(classify_control(delay), ControlOp::Plain) {
                return None;
            }
            state.step_plain(delay, proven);
            if state.unsafe_store || state.regs[29] != EpiVal::Stack(0) {
                return None;
            }
            let obs = state.saw_dma?;
            match &returned_obs {
                None => returned_obs = Some(obs),
                Some(prev) if *prev == obs => {}
                Some(_) => return None,
            }
            saw_return = true;
            continue;
        }

        match classify_control(word) {
            ControlOp::Plain => {
                state.step_plain(word, proven);
                if state.unsafe_store {
                    return None;
                }
                merge_state(&mut states, i + 1, state)?;
            }
            ControlOp::Jal { .. } => {
                let delay = *window.get(i + 1)?;
                if !matches!(classify_control(delay), ControlOp::Plain) {
                    return None;
                }
                let target = direct_jal_target(word, VirtualAddress::new(pc))?;
                state.step_plain(delay, proven);
                if state.unsafe_store {
                    return None;
                }

                if target == os_epi_start_dma {
                    if state.saw_dma.is_some() {
                        return None;
                    }
                    let mb = state.regs[5];
                    let (dram, dram_or_kseg0) = match state.read_msg_word(mb, 8) {
                        EpiVal::Arg(dram) => (dram, false),
                        EpiVal::Kseg0Arg(dram) => (dram, true),
                        _ => return None,
                    };
                    let EpiVal::Arg(device) = state.read_msg_word(mb, 12) else {
                        return None;
                    };
                    let EpiVal::Arg(size) = state.read_msg_word(mb, 16) else {
                        return None;
                    };
                    if dram == device || dram == size || device == size {
                        return None;
                    }
                    let handle = match state.regs[4] {
                        EpiVal::CartHandle => EpiHandleSource::ProvenCart,
                        EpiVal::Const(va) if proven.contains_direct_handle(va) => {
                            EpiHandleSource::ProvenCart
                        }
                        EpiVal::Arg(slot) if slot != dram && slot != device && slot != size => {
                            EpiHandleSource::Param(slot)
                        }
                        _ => return None,
                    };
                    let direction = match state.regs[6] {
                        EpiVal::Const(0) => EpiDirectionSource::FixedRead,
                        EpiVal::Arg(slot)
                            if slot != dram
                                && slot != device
                                && slot != size
                                && handle != EpiHandleSource::Param(slot) =>
                        {
                            EpiDirectionSource::Param(slot)
                        }
                        _ => return None,
                    };
                    state.saw_dma = Some(EpiObservedCall {
                        call_pc: pc,
                        handle,
                        direction,
                        dram,
                        dram_or_kseg0,
                        device,
                        size,
                    });
                    state.clobber_call(false);
                    merge_state(&mut states, i + 2, state)?;
                } else if Some(target) == os_recv_mesg && state.saw_dma.is_some() {
                    state.clobber_call(false);
                    merge_state(&mut states, i + 2, state)?;
                } else if Some(target) == proven.cart_rom_init_va {
                    state.clobber_call(false);
                    state.regs[2] = EpiVal::CartHandle;
                    merge_state(&mut states, i + 2, state)?;
                } else {
                    let helper_delta = target.checked_sub(image_va_start)?;
                    if !helper_delta.is_multiple_of(4) {
                        return None;
                    }
                    let helper_idx = (helper_delta / 4) as usize;
                    let helper_slice = words.get(helper_idx..)?;
                    if is_cache_maintenance_leaf(helper_slice) {
                        state.clobber_call(true);
                        merge_state(&mut states, i + 2, state)?;
                    } else if is_create_mesg_queue_leaf(helper_slice) {
                        match state.regs[4] {
                            EpiVal::Stack(base) => {
                                let end = base.checked_add(24)?;
                                state.stack.retain(|&slot, _| slot + 4 <= base || slot >= end);
                            }
                            EpiVal::Const(addr) => {
                                let end = addr.checked_add(24)?;
                                state.mem.retain(|&a, _| a.saturating_add(4) <= addr || a >= end);
                            }
                            _ => return None,
                        }
                        state.clobber_call(true);
                        merge_state(&mut states, i + 2, state)?;
                    } else if is_kseg0_or_leaf(helper_slice) {
                        let arg0 = state.regs[4];
                        state.clobber_call(true);
                        state.regs[2] = match arg0 {
                            EpiVal::Arg(slot) | EpiVal::Kseg0Arg(slot) => EpiVal::Kseg0Arg(slot),
                            EpiVal::Const(v) => EpiVal::Const(v | 0x8000_0000),
                            _ => EpiVal::Unknown,
                        };
                        merge_state(&mut states, i + 2, state)?;
                    } else {
                        return None;
                    }
                }
            }
            ControlOp::J { .. } => {
                let delay = *window.get(i + 1)?;
                if !matches!(classify_control(delay), ControlOp::Plain) {
                    return None;
                }
                let target = ((pc.wrapping_add(4)) & 0xf000_0000) | ((word & 0x03ff_ffff) << 2);
                let rel = target.checked_sub(entry_va)?;
                if !rel.is_multiple_of(4) {
                    return None;
                }
                let target_idx = (rel / 4) as usize;
                // Strict forward acyclicity: reject backward loops and out-of-window jumps.
                if target_idx <= i + 1 || target_idx >= window.len() {
                    return None;
                }
                state.step_plain(delay, proven);
                merge_state(&mut states, target_idx, state)?;
            }
            ControlOp::UnconditionalBranch { .. } => {
                let delay = *window.get(i + 1)?;
                if !matches!(classify_control(delay), ControlOp::Plain) {
                    return None;
                }
                let target_idx = (i + 1).checked_add_signed(isize::from(imm(word)))?;
                if target_idx <= i + 1 || target_idx >= window.len() {
                    return None;
                }
                state.step_plain(delay, proven);
                merge_state(&mut states, target_idx, state)?;
            }
            ControlOp::Branch { link: false, .. } => {
                let delay = *window.get(i + 1)?;
                if !matches!(classify_control(delay), ControlOp::Plain) {
                    return None;
                }
                let target_idx = (i + 1).checked_add_signed(isize::from(imm(word)))?;
                if target_idx <= i + 1 || target_idx >= window.len() {
                    return None;
                }
                state.step_plain(delay, proven);
                merge_state(&mut states, target_idx, state.clone())?;
                merge_state(&mut states, i + 2, state)?;
            }
            _ => return None,
        }
    }

    if !saw_return || !states.is_empty() {
        return None;
    }
    let obs = returned_obs?;
    Some(EpiLevel1Wrapper {
        entry_va,
        nested_dma_call_pc: obs.call_pc,
        handle: obs.handle,
        direction: obs.direction,
        dram: obs.dram,
        device: obs.device,
        size: obs.size,
        dram_or_kseg0: obs.dram_or_kseg0,
    })
}

/// Verify a single-loop chunked `osEPiStartDma(..., OS_READ)` Cartridge-ROM
/// wrapper that:
/// 1. Accepts `(dev, dram, size)` in distinct o32 argument registers `$a0..$a3`,
/// 2. Optionally initializes a local message queue (`is_create_mesg_queue_leaf`)
///    and invalidates caches (`is_cache_maintenance_leaf`),
/// 3. Exits cleanly when `size == 0`,
/// 4. Loops with `chunk = min(rem, cap)` (`0 < cap <= 0x0010_0000`, `cap % 4 == 0`),
///    stores `(dram_cursor, dev_cursor, chunk)` into a local `OSIoMesg`, calls
///    `osEPiStartDma(ProvenCart, &mb, OS_READ)` + `osRecvMesg`, advances both
///    `dev_cursor` and `dram_cursor` by `chunk`, reduces `rem` by `chunk`, and
///    loops back strictly while `rem != 0`, restoring `$sp == 0` at `jr $ra`.
fn verify_chunked_epi_level1_wrapper(
    words: &[u32],
    image_va_start: u32,
    entry_idx: usize,
    window_end: usize,
    os_epi_start_dma: u32,
    os_recv_mesg: Option<u32>,
    proven: &ProvenCartHandles,
) -> Option<EpiLevel1Wrapper> {
    const MAX_CHUNK_CAP: u32 = 0x0010_0000;
    let os_recv_mesg = os_recv_mesg?;
    let window = &words[entry_idx..window_end];
    let entry_va = image_va_start.wrapping_add((entry_idx as u32).wrapping_mul(4));

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum CVal {
        Unknown,
        Const(u32),
        Stack(i32),
        Arg(u8),
        CartHandle,
        /// `rem < cap + 1` boolean from `sltiu`.
        LtCapPlusOne { size_reg: u8, cap: u32 },
        /// Verified `min(rem, cap)` chunk size.
        Chunk { size_reg: u8, cap: u32 },
        /// Cursor (`dev` or `dram`) advanced once by `chunk` in current iter.
        AdvancedCursor { base_reg: u8, cap: u32 },
        /// Remainder reduced once by `chunk` in current iter.
        ReducedRem { size_reg: u8, cap: u32 },
    }

    let mut regs = [CVal::Unknown; 32];
    regs[0] = CVal::Const(0);
    for r in 4..=7u8 {
        regs[r as usize] = CVal::Arg(r);
    }
    regs[29] = CVal::Stack(0);
    let mut stack = BTreeMap::<i32, CVal>::new();

    let step_c = |word: u32, regs: &mut [CVal; 32], stack: &mut BTreeMap<i32, CVal>| {
        let opcode = op(word);
        match opcode {
            0x0f => {
                let d = rt(word) as usize;
                if d != 0 {
                    regs[d] = CVal::Const(u32::from(word as u16) << 16);
                }
            }
            0x09 => {
                let d = rt(word) as usize;
                if d != 0 {
                    let delta = i32::from(imm(word));
                    regs[d] = match regs[rs(word) as usize] {
                        CVal::Const(v) => CVal::Const(v.wrapping_add(delta as u32)),
                        CVal::Stack(off) => {
                            off.checked_add(delta).map_or(CVal::Unknown, CVal::Stack)
                        }
                        other if delta == 0 => other,
                        _ => CVal::Unknown,
                    };
                }
            }
            0x0d => {
                let d = rt(word) as usize;
                if d != 0 {
                    let mask = u32::from(word as u16);
                    regs[d] = match regs[rs(word) as usize] {
                        CVal::Const(v) => CVal::Const(v | mask),
                        other if mask == 0 => other,
                        _ => CVal::Unknown,
                    };
                }
            }
            0x0b => {
                // `sltiu $rt, $rs, imm`
                let d = rt(word) as usize;
                if d != 0 {
                    let bound = i32::from(imm(word)) as u32;
                    regs[d] = match regs[rs(word) as usize] {
                        CVal::Arg(size_reg) | CVal::ReducedRem { size_reg, .. }
                            if bound > 1
                                && bound - 1 <= MAX_CHUNK_CAP
                                && (bound - 1) % 4 == 0 =>
                        {
                            CVal::LtCapPlusOne {
                                size_reg,
                                cap: bound - 1,
                            }
                        }
                        _ => CVal::Unknown,
                    };
                }
            }
            0x00 if matches!(word & 0x7ff, 0x21 | 0x25 | 0x2d) => {
                let d = rd(word) as usize;
                if d != 0 {
                    let a = regs[rs(word) as usize];
                    let b = regs[rt(word) as usize];
                    regs[d] = if rt(word) == 0 {
                        a
                    } else if rs(word) == 0 {
                        b
                    } else if (word & 0x3f) == 0x21 {
                        match (a, b) {
                            (CVal::Arg(base_reg), CVal::Chunk { cap, .. })
                            | (CVal::Chunk { cap, .. }, CVal::Arg(base_reg)) => {
                                CVal::AdvancedCursor { base_reg, cap }
                            }
                            _ => CVal::Unknown,
                        }
                    } else {
                        CVal::Unknown
                    };
                }
            }
            0x00 if (word & 0x7ff) == 0x23 => {
                // `subu`
                let d = rd(word) as usize;
                if d != 0 {
                    regs[d] = match (regs[rs(word) as usize], regs[rt(word) as usize]) {
                        (CVal::Arg(size_reg), CVal::Chunk { size_reg: c_sz, cap })
                            if size_reg == c_sz =>
                        {
                            CVal::ReducedRem { size_reg, cap }
                        }
                        _ => CVal::Unknown,
                    };
                }
            }
            0x23 => {
                let d = rt(word) as usize;
                if d != 0 {
                    let delta = i32::from(imm(word));
                    regs[d] = match regs[rs(word) as usize] {
                        CVal::Const(base) => {
                            let addr = base.wrapping_add(delta as u32);
                            if proven.contains_global_slot(addr) {
                                CVal::CartHandle
                            } else {
                                CVal::Unknown
                            }
                        }
                        CVal::Stack(sp) => sp
                            .checked_add(delta)
                            .and_then(|slot| stack.get(&slot).copied())
                            .unwrap_or(CVal::Unknown),
                        _ => CVal::Unknown,
                    };
                }
            }
            0x2b => {
                let delta = i32::from(imm(word));
                if let CVal::Stack(sp) = regs[rs(word) as usize] {
                    if let Some(slot) = sp.checked_add(delta) {
                        stack.insert(slot, regs[rt(word) as usize]);
                    }
                }
            }
            0x28 | 0x29 => {
                let delta = i32::from(imm(word));
                if let CVal::Stack(sp) = regs[rs(word) as usize] {
                    if let Some(slot) = sp.checked_add(delta) {
                        stack.remove(&(slot & !3));
                    }
                }
            }
            _ => {
                if let Some(d) = written_gpr(word) {
                    regs[d as usize] = CVal::Unknown;
                }
            }
        }
        regs[0] = CVal::Const(0);
    };

    // Phase 1: walk straight-line prologue until the zero-length entry guard
    // `beq $rem, $zero, exit_idx` (with delay slot setting up the first `sltiu`
    // or plain instruction).
    let mut i = 0usize;
    let mut loop_head: Option<usize> = None;
    let mut exit_idx: Option<usize> = None;
    let mut rem_gpr: Option<u8> = None;
    let mut size_arg_reg: Option<u8> = None;
    let mut entry_sltiu_reg: Option<u8> = None;
    let mut entry_delay_word: u32 = 0;
    while i < window.len() {
        let word = window[i];
        let pc = entry_va.wrapping_add((i as u32).wrapping_mul(4));
        match classify_control(word) {
            ControlOp::Plain => {
                step_c(word, &mut regs, &mut stack);
                i += 1;
            }
            ControlOp::Jal { .. } => {
                let delay = *window.get(i + 1)?;
                if !matches!(classify_control(delay), ControlOp::Plain) {
                    return None;
                }
                let target = direct_jal_target(word, VirtualAddress::new(pc))?;
                step_c(delay, &mut regs, &mut stack);
                let helper_delta = target.checked_sub(image_va_start)?;
                if !helper_delta.is_multiple_of(4) {
                    return None;
                }
                let helper_slice = words.get((helper_delta / 4) as usize..)?;
                if !(is_cache_maintenance_leaf(helper_slice)
                    || is_create_mesg_queue_leaf(helper_slice))
                {
                    return None;
                }
                for r in 1..32u8 {
                    if !is_callee_saved(r) {
                        regs[r as usize] = CVal::Unknown;
                    }
                }
                i += 2;
            }
            ControlOp::Branch { link: false, .. } if op(word) == 0x04 => {
                // `beq $rem, $zero, exit_idx`
                let r_a = rs(word);
                let r_b = rt(word);
                let tested = if r_b == 0 && r_a != 0 {
                    r_a
                } else if r_a == 0 && r_b != 0 {
                    r_b
                } else {
                    return None;
                };
                if !is_callee_saved(tested) {
                    return None;
                }
                let CVal::Arg(sz_arg) = regs[tested as usize] else {
                    return None;
                };
                let target = (i + 1).checked_add_signed(isize::from(imm(word)))?;
                if target <= i + 1 || target >= window.len() {
                    return None;
                }
                let delay = *window.get(i + 1)?;
                if !matches!(classify_control(delay), ControlOp::Plain) {
                    return None;
                }
                // Clear tracked stack slots and caller-saved registers at the
                // loop head so pre-loop temporaries or stack slots cannot feed
                // `OSIoMesg` or survive across iterations. Only a live `sltiu`
                // result computed by `delay` itself is preserved into Phase 2.
                stack.clear();
                for r in 1..32u8 {
                    if !is_callee_saved(r) {
                        regs[r as usize] = CVal::Unknown;
                    }
                }
                step_c(delay, &mut regs, &mut stack);
                stack.clear();
                if op(delay) == 0x0b {
                    let dst = rt(delay);
                    if dst != 0
                        && matches!(regs[dst as usize], CVal::LtCapPlusOne { size_reg, .. } if size_reg == sz_arg)
                    {
                        entry_sltiu_reg = Some(dst);
                    }
                }
                for r in 1..32u8 {
                    if !is_callee_saved(r) && entry_sltiu_reg != Some(r) {
                        regs[r as usize] = CVal::Unknown;
                    }
                }
                entry_delay_word = delay;
                rem_gpr = Some(tested);
                size_arg_reg = Some(sz_arg);
                loop_head = Some(i + 2);
                exit_idx = Some(target);
                i += 2;
                break;
            }
            _ => return None,
        }
    }
    let (loop_head, exit_idx, rem_gpr, size_arg_reg) =
        (loop_head?, exit_idx?, rem_gpr?, size_arg_reg?);

    // Refuse duplicate callee-saved copies of the same argument at `loop_head`
    // so an `OSIoMesg` field cannot be populated from a non-advancing alias.
    let mut arg_holder: [Option<u8>; 8] = [None; 8];
    for r in 1..32u8 {
        if !is_callee_saved(r) {
            continue;
        }
        if let CVal::Arg(arg) = regs[r as usize] {
            let slot = arg_holder.get_mut(arg as usize)?;
            if slot.is_some() {
                return None;
            }
            *slot = Some(r);
        }
    }
    if arg_holder[size_arg_reg as usize] != Some(rem_gpr) {
        return None;
    }
    let loop_sp = regs[29];
    let loop_regs = regs;

    // Phase 2: clamp `chunk = min(rem, cap)` at `loop_head`:
    // Expect `sltiu $cmp, $rem, cap+1` either inside `loop_head` itself (writing
    // `cmp_reg`) OR in BOTH the entry delay slot AND the backedge delay slot,
    // followed by `bne $cmp, $zero, after_cap; move $chunk, $rem; addiu $chunk, $zero, cap`.
    let header_sltiu_dst = if i < exit_idx
        && matches!(classify_control(window[i]), ControlOp::Plain)
        && op(window[i]) == 0x0b
    {
        let dst = rt(window[i]);
        step_c(window[i], &mut regs, &mut stack);
        i += 1;
        (dst != 0
            && matches!(regs[dst as usize], CVal::LtCapPlusOne { size_reg, .. } if size_reg == size_arg_reg))
        .then_some(dst)
    } else {
        None
    };
    let branch_word = *window.get(i)?;
    if op(branch_word) != 0x05 {
        return None;
    }
    let cmp_reg = if rt(branch_word) == 0 && rs(branch_word) != 0 {
        rs(branch_word)
    } else if rs(branch_word) == 0 && rt(branch_word) != 0 {
        rt(branch_word)
    } else {
        return None;
    };
    let sltiu_in_loop_header = header_sltiu_dst == Some(cmp_reg);
    if !sltiu_in_loop_header && entry_sltiu_reg != Some(cmp_reg) {
        return None;
    }
    let CVal::LtCapPlusOne {
        size_reg: cmp_sz,
        cap,
    } = regs[cmp_reg as usize]
    else {
        return None;
    };
    if cmp_sz != size_arg_reg {
        return None;
    }
    let merge_idx = (i + 1).checked_add_signed(isize::from(imm(branch_word)))?;
    if merge_idx != i + 3 || merge_idx >= exit_idx {
        return None;
    }
    let delay_move = window[i + 1];
    let fallthrough_cap = window[i + 2];
    if !matches!(classify_control(delay_move), ControlOp::Plain)
        || !matches!(classify_control(fallthrough_cap), ControlOp::Plain)
    {
        return None;
    }
    // Check taken arm (`move $chunk, $rem`) and not-taken arm (`addiu $chunk, $zero, cap`).
    let mut taken_regs = regs;
    let mut taken_stack = stack.clone();
    step_c(delay_move, &mut taken_regs, &mut taken_stack);
    let mut fall_regs = taken_regs;
    let mut fall_stack = taken_stack.clone();
    step_c(fallthrough_cap, &mut fall_regs, &mut fall_stack);
    let mut chunk_gpr = None;
    for r in 1..32u8 {
        if taken_regs[r as usize] == CVal::Arg(size_arg_reg)
            && fall_regs[r as usize] == CVal::Const(cap)
        {
            if chunk_gpr.is_some() {
                return None;
            }
            chunk_gpr = Some(r);
        }
    }
    let chunk_gpr = chunk_gpr?;
    if chunk_gpr == cmp_reg || chunk_gpr == rem_gpr || chunk_gpr == 29 {
        return None;
    }
    regs = fall_regs;
    stack = fall_stack;
    regs[chunk_gpr as usize] = CVal::Chunk {
        size_reg: size_arg_reg,
        cap,
    };
    i = merge_idx;

    // Phase 3: straight-line loop body through `jal osEPiStartDma`, `jal osRecvMesg`,
    // and backedge `bne $rem, $zero, loop_head`.
    let mut dma_obs: Option<(u32, u8, u8)> = None;
    let mut saw_recv = false;
    let mut dev_gpr: Option<u8> = None;
    let mut dram_gpr: Option<u8> = None;
    while i < exit_idx {
        let word = window[i];
        let pc = entry_va.wrapping_add((i as u32).wrapping_mul(4));
        match classify_control(word) {
            ControlOp::Plain => {
                step_c(word, &mut regs, &mut stack);
                i += 1;
            }
            ControlOp::Jal { .. } => {
                let delay = *window.get(i + 1)?;
                if !matches!(classify_control(delay), ControlOp::Plain) {
                    return None;
                }
                let target = direct_jal_target(word, VirtualAddress::new(pc))?;
                step_c(delay, &mut regs, &mut stack);
                if target == os_epi_start_dma {
                    if dma_obs.is_some() {
                        return None;
                    }
                    let is_cart = match regs[4] {
                        CVal::CartHandle => true,
                        CVal::Const(va) => proven.contains_direct_handle(va),
                        _ => false,
                    };
                    if !is_cart || regs[6] != CVal::Const(0) {
                        return None;
                    }
                    let CVal::Stack(mb_off) = regs[5] else {
                        return None;
                    };
                    let CVal::Arg(dram_arg) =
                        stack.get(&mb_off.checked_add(8)?).copied()?
                    else {
                        return None;
                    };
                    let CVal::Arg(dev_arg) =
                        stack.get(&mb_off.checked_add(12)?).copied()?
                    else {
                        return None;
                    };
                    let CVal::Chunk {
                        size_reg: mb_sz,
                        cap: mb_cap,
                    } = stack.get(&mb_off.checked_add(16)?).copied()?
                    else {
                        return None;
                    };
                    if mb_sz != size_arg_reg
                        || mb_cap != cap
                        || dram_arg == dev_arg
                        || dram_arg == size_arg_reg
                        || dev_arg == size_arg_reg
                    {
                        return None;
                    }
                    // Verify the unique callee-saved holders of `dev_arg` and
                    // `dram_arg` were advanced by `chunk` and `rem_gpr` reduced
                    // by `chunk`.
                    let expected_dev = arg_holder[dev_arg as usize]?;
                    let expected_dram = arg_holder[dram_arg as usize]?;
                    if expected_dev == expected_dram
                        || expected_dev == rem_gpr
                        || expected_dram == rem_gpr
                    {
                        return None;
                    }
                    if regs[expected_dev as usize]
                        != (CVal::AdvancedCursor {
                            base_reg: dev_arg,
                            cap,
                        })
                        || regs[expected_dram as usize]
                            != (CVal::AdvancedCursor {
                                base_reg: dram_arg,
                                cap,
                            })
                        || regs[rem_gpr as usize]
                            != (CVal::ReducedRem {
                                size_reg: size_arg_reg,
                                cap,
                            })
                    {
                        return None;
                    }
                    dev_gpr = Some(expected_dev);
                    dram_gpr = Some(expected_dram);
                    dma_obs = Some((pc, dram_arg, dev_arg));
                } else if target == os_recv_mesg && dma_obs.is_some() && !saw_recv {
                    saw_recv = true;
                } else {
                    return None;
                }
                for r in 1..32u8 {
                    if !is_callee_saved(r) {
                        regs[r as usize] = CVal::Unknown;
                    }
                }
                i += 2;
            }
            ControlOp::Branch { link: false, .. } if op(word) == 0x05 => {
                // `bne $rem, $zero, loop_head`
                let tested = if rt(word) == 0 && rs(word) != 0 {
                    rs(word)
                } else if rs(word) == 0 && rt(word) != 0 {
                    rt(word)
                } else {
                    return None;
                };
                if tested != rem_gpr {
                    return None;
                }
                let target = (i + 1).checked_add_signed(isize::from(imm(word)))?;
                if target != loop_head || i + 2 != exit_idx {
                    return None;
                }
                let delay = *window.get(i + 1)?;
                if !matches!(classify_control(delay), ControlOp::Plain) {
                    return None;
                }
                let (_, dram_arg, dev_arg) = dma_obs?;
                let dev_r = dev_gpr?;
                let dram_r = dram_gpr?;
                if !is_callee_saved(rem_gpr)
                    || !is_callee_saved(dev_r)
                    || !is_callee_saved(dram_r)
                {
                    return None;
                }
                // Apply the backedge delay slot before verifying inductive
                // preservation of `dev_r`, `dram_r`, `rem_gpr`, and `$sp`, so
                // any post-`osRecvMesg` or delay-slot mutation fails closed.
                step_c(delay, &mut regs, &mut stack);
                if regs[29] != loop_sp
                    || regs[dev_r as usize]
                        != (CVal::AdvancedCursor {
                            base_reg: dev_arg,
                            cap,
                        })
                    || regs[dram_r as usize]
                        != (CVal::AdvancedCursor {
                            base_reg: dram_arg,
                            cap,
                        })
                    || regs[rem_gpr as usize]
                        != (CVal::ReducedRem {
                            size_reg: size_arg_reg,
                            cap,
                        })
                {
                    return None;
                }
                // Any other loop-carried callee-saved register carrying a
                // known abstract value at `loop_head` (e.g. cached cart handle,
                // direction constant, `&mb` pointer, or clamp cap) must remain
                // invariant across the iteration. `chunk_gpr` is excluded
                // because Phase 2 unconditionally redefines it on every
                // iteration before any body instruction reads it (and we proved
                // `chunk_gpr != cmp_reg && chunk_gpr != rem_gpr && chunk_gpr != 29`).
                if (1..32u8).any(|r| {
                    is_callee_saved(r)
                        && ![dev_r, dram_r, rem_gpr, chunk_gpr].contains(&r)
                        && loop_regs[r as usize] != CVal::Unknown
                        && regs[r as usize] != loop_regs[r as usize]
                }) {
                    return None;
                }
                // When `sltiu` is not inside `loop_head`, the backedge delay
                // slot MUST recompute the exact same `sltiu` into `cmp_reg` on
                // every iteration (never `NOP` or a stale clamp flag).
                if !sltiu_in_loop_header
                    && (delay != entry_delay_word
                        || op(delay) != 0x0b
                        || regs[cmp_reg as usize]
                            != (CVal::LtCapPlusOne {
                                size_reg: size_arg_reg,
                                cap,
                            }))
                {
                    return None;
                }
                i += 2;
                break;
            }
            _ => return None,
        }
    }

    let (nested_dma_call_pc, dram_arg, dev_arg) = dma_obs?;
    if !saw_recv || i != exit_idx {
        return None;
    }

    // Phase 4: epilogue at `exit_idx` restores `$sp == 0` and returns via `jr $ra`.
    while i < window.len() {
        let word = window[i];
        if is_jr_ra(word) {
            let delay = *window.get(i + 1)?;
            if !matches!(classify_control(delay), ControlOp::Plain) {
                return None;
            }
            step_c(delay, &mut regs, &mut stack);
            if regs[29] != CVal::Stack(0) {
                return None;
            }
            return Some(EpiLevel1Wrapper {
                entry_va,
                nested_dma_call_pc,
                handle: EpiHandleSource::ProvenCart,
                direction: EpiDirectionSource::FixedRead,
                dram: EpiParamSlot::Reg(dram_arg),
                device: EpiParamSlot::Reg(dev_arg),
                size: EpiParamSlot::Reg(size_arg_reg),
                dram_or_kseg0: false,
            });
        }
        if !matches!(classify_control(word), ControlOp::Plain) {
            return None;
        }
        step_c(word, &mut regs, &mut stack);
        i += 1;
    }
    None
}

fn verify_epi_level2_wrapper(
    words: &[u32],
    image_va_start: u32,
    entry_idx: usize,
    window_end: usize,
    l1: &EpiLevel1Wrapper,
    proven: &ProvenCartHandles,
) -> Option<EpiCartReadWrapper> {
    if let Some(straight) = verify_epi_level2_straight(
        words,
        image_va_start,
        entry_idx,
        window_end,
        l1,
        proven,
    ) {
        return Some(straight);
    }
    verify_epi_level2_small_guard_fast_path(words, image_va_start, entry_idx, window_end, l1)
}

fn verify_epi_level2_straight(
    words: &[u32],
    image_va_start: u32,
    entry_idx: usize,
    window_end: usize,
    l1: &EpiLevel1Wrapper,
    proven: &ProvenCartHandles,
) -> Option<EpiCartReadWrapper> {
    let window = &words[entry_idx..window_end];
    let entry_va = image_va_start.wrapping_add((entry_idx as u32).wrapping_mul(4));
    let mut state = EpiState::entry();
    let mut matched: Option<(u32, u8, u8, u8)> = None;
    let mut i = 0usize;

    while i < window.len() {
        let word = window[i];
        let pc = entry_va.wrapping_add((i as u32).wrapping_mul(4));
        if is_jr_ra(word) {
            let delay = *window.get(i + 1)?;
            if !matches!(classify_control(delay), ControlOp::Plain) {
                return None;
            }
            state.step_plain(delay, proven);
            if state.regs[29] != EpiVal::Stack(0) {
                return None;
            }
            let (nested_call_pc, dram_register, device_register, size_register) = matched?;
            return Some(EpiCartReadWrapper {
                entry_va,
                nested_call_pc,
                dram_register,
                device_register,
                size_register,
                two_level_target: Some(l1.entry_va),
                min_size: 0,
                dram_or_kseg0: l1.dram_or_kseg0,
            });
        }
        match classify_control(word) {
            ControlOp::Plain => {
                state.step_plain(word, proven);
                i += 1;
            }
            ControlOp::Jal { .. } => {
                let delay = *window.get(i + 1)?;
                if !matches!(classify_control(delay), ControlOp::Plain) {
                    return None;
                }
                let target = direct_jal_target(word, VirtualAddress::new(pc))?;
                if target != l1.entry_va || matched.is_some() {
                    return None;
                }
                state.step_plain(delay, proven);
                if let EpiHandleSource::Param(slot) = l1.handle {
                    let is_cart = match state.read_param(slot) {
                        EpiVal::CartHandle => true,
                        EpiVal::Const(va) => proven.contains_direct_handle(va),
                        _ => false,
                    };
                    if !is_cart {
                        return None;
                    }
                }
                if let EpiDirectionSource::Param(slot) = l1.direction {
                    if state.read_param(slot) != EpiVal::Const(0) {
                        return None;
                    }
                }
                let EpiVal::Arg(EpiParamSlot::Reg(dram_reg)) = state.read_param(l1.dram) else {
                    return None;
                };
                let EpiVal::Arg(EpiParamSlot::Reg(dev_reg)) = state.read_param(l1.device) else {
                    return None;
                };
                let EpiVal::Arg(EpiParamSlot::Reg(size_reg)) = state.read_param(l1.size) else {
                    return None;
                };
                if dram_reg == dev_reg || dram_reg == size_reg || dev_reg == size_reg {
                    return None;
                }
                matched = Some((pc, dram_reg, dev_reg, size_reg));
                state.clobber_call(false);
                i += 2;
            }
            _ => return None,
        }
    }
    None
}

/// Verify a Level-2 Cartridge-ROM wrapper whose prologue tests `size < N`
/// (`sltiu $cmp, $size, N`, `N <= 32`) for a small-copy bounce buffer and
/// branches (`beq $cmp, $zero, fast_path`) to a straight-line fast path that
/// calls `l1(dev, dram, size_or_even_rounded)` and returns with `$sp == 0`.
/// For any 4-byte-aligned transfer with `size >= N`, `(size + 1) & !1 == size`
/// is an exact identity.
fn verify_epi_level2_small_guard_fast_path(
    words: &[u32],
    image_va_start: u32,
    entry_idx: usize,
    window_end: usize,
    l1: &EpiLevel1Wrapper,
) -> Option<EpiCartReadWrapper> {
    if l1.handle != EpiHandleSource::ProvenCart || l1.direction != EpiDirectionSource::FixedRead {
        return None;
    }
    let window = &words[entry_idx..window_end];
    let entry_va = image_va_start.wrapping_add((entry_idx as u32).wrapping_mul(4));

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum FVal {
        Unknown,
        Const(u32),
        Stack(i32),
        Arg(u8),
        LtMinSize { size_reg: u8, min_size: u32 },
        ArgPlusOne(u8),
        ArgEvenRounded(u8),
    }

    let mut regs = [FVal::Unknown; 32];
    regs[0] = FVal::Const(0);
    for r in 4..=7u8 {
        regs[r as usize] = FVal::Arg(r);
    }
    regs[29] = FVal::Stack(0);

    let step_f = |word: u32, regs: &mut [FVal; 32]| {
        match op(word) {
            0x09 => {
                let d = rt(word) as usize;
                if d != 0 {
                    let delta = i32::from(imm(word));
                    regs[d] = match regs[rs(word) as usize] {
                        FVal::Const(v) => FVal::Const(v.wrapping_add(delta as u32)),
                        FVal::Stack(off) => {
                            off.checked_add(delta).map_or(FVal::Unknown, FVal::Stack)
                        }
                        FVal::Arg(arg) if delta == 1 => FVal::ArgPlusOne(arg),
                        other if delta == 0 => other,
                        _ => FVal::Unknown,
                    };
                }
            }
            0x0b => {
                let d = rt(word) as usize;
                if d != 0 {
                    let bound = i32::from(imm(word)) as u32;
                    regs[d] = match regs[rs(word) as usize] {
                        FVal::Arg(size_reg) if (2..=32).contains(&bound) => FVal::LtMinSize {
                            size_reg,
                            min_size: bound,
                        },
                        _ => FVal::Unknown,
                    };
                }
            }
            0x00 if matches!(word & 0x7ff, 0x21 | 0x25 | 0x2d) => {
                let d = rd(word) as usize;
                if d != 0 {
                    regs[d] = if rt(word) == 0 {
                        regs[rs(word) as usize]
                    } else if rs(word) == 0 {
                        regs[rt(word) as usize]
                    } else {
                        FVal::Unknown
                    };
                }
            }
            0x00 if (word & 0x7ff) == 0x24 => {
                // `and rd, rs, rt`: `(arg + 1) & 0xffff_fffe`
                let d = rd(word) as usize;
                if d != 0 {
                    regs[d] = match (regs[rs(word) as usize], regs[rt(word) as usize]) {
                        (FVal::ArgPlusOne(arg), FVal::Const(0xffff_fffe))
                        | (FVal::Const(0xffff_fffe), FVal::ArgPlusOne(arg)) => {
                            FVal::ArgEvenRounded(arg)
                        }
                        _ => FVal::Unknown,
                    };
                }
            }
            _ => {
                if let Some(d) = written_gpr(word) {
                    regs[d as usize] = FVal::Unknown;
                }
            }
        }
        regs[0] = FVal::Const(0);
    };

    let mut i = 0usize;
    let mut fast_path_idx: Option<usize> = None;
    let mut min_size = 0u32;
    let mut guarded_size_reg = 0u8;
    while i < window.len() {
        let word = window[i];
        match classify_control(word) {
            ControlOp::Plain => {
                step_f(word, &mut regs);
                i += 1;
            }
            ControlOp::Branch { link: false, .. } if op(word) == 0x04 => {
                let cmp_reg = if rt(word) == 0 && rs(word) != 0 {
                    rs(word)
                } else if rs(word) == 0 && rt(word) != 0 {
                    rt(word)
                } else {
                    return None;
                };
                let FVal::LtMinSize {
                    size_reg,
                    min_size: ms,
                } = regs[cmp_reg as usize]
                else {
                    return None;
                };
                let target = (i + 1).checked_add_signed(isize::from(imm(word)))?;
                if target <= i + 1 || target >= window.len() {
                    return None;
                }
                let delay = *window.get(i + 1)?;
                if !matches!(classify_control(delay), ControlOp::Plain) {
                    return None;
                }
                step_f(delay, &mut regs);
                fast_path_idx = Some(target);
                min_size = ms;
                guarded_size_reg = size_reg;
                break;
            }
            _ => return None,
        }
    }
    let mut i = fast_path_idx?;
    let mut matched: Option<(u32, u8, u8, u8)> = None;
    while i < window.len() {
        let word = window[i];
        let pc = entry_va.wrapping_add((i as u32).wrapping_mul(4));
        if is_jr_ra(word) {
            let delay = *window.get(i + 1)?;
            if !matches!(classify_control(delay), ControlOp::Plain) {
                return None;
            }
            step_f(delay, &mut regs);
            if regs[29] != FVal::Stack(0) {
                return None;
            }
            let (nested_call_pc, dram_register, device_register, size_register) = matched?;
            return Some(EpiCartReadWrapper {
                entry_va,
                nested_call_pc,
                dram_register,
                device_register,
                size_register,
                two_level_target: Some(l1.entry_va),
                min_size,
                dram_or_kseg0: l1.dram_or_kseg0,
            });
        }
        match classify_control(word) {
            ControlOp::Plain => {
                step_f(word, &mut regs);
                i += 1;
            }
            ControlOp::Jal { .. } => {
                let delay = *window.get(i + 1)?;
                if !matches!(classify_control(delay), ControlOp::Plain) {
                    return None;
                }
                let target = direct_jal_target(word, VirtualAddress::new(pc))?;
                if target != l1.entry_va || matched.is_some() {
                    return None;
                }
                step_f(delay, &mut regs);
                let (EpiParamSlot::Reg(l1_dram), EpiParamSlot::Reg(l1_dev), EpiParamSlot::Reg(l1_sz)) =
                    (l1.dram, l1.device, l1.size)
                else {
                    return None;
                };
                let FVal::Arg(dram_reg) = regs[l1_dram as usize] else {
                    return None;
                };
                let FVal::Arg(dev_reg) = regs[l1_dev as usize] else {
                    return None;
                };
                let size_reg = match regs[l1_sz as usize] {
                    FVal::Arg(r) | FVal::ArgEvenRounded(r) if r == guarded_size_reg => r,
                    _ => return None,
                };
                if dram_reg == dev_reg || dram_reg == size_reg || dev_reg == size_reg {
                    return None;
                }
                matched = Some((pc, dram_reg, dev_reg, size_reg));
                for r in 1..32u8 {
                    if !is_callee_saved(r) {
                        regs[r as usize] = FVal::Unknown;
                    }
                }
                i += 2;
            }
            _ => return None,
        }
    }
    None
}

fn merge_state(
    states: &mut BTreeMap<usize, EpiState>,
    target: usize,
    incoming: EpiState,
) -> Option<()> {
    match states.get(&target) {
        None => {
            states.insert(target, incoming);
            Some(())
        }
        Some(existing) => {
            let joined = existing.join(&incoming)?;
            states.insert(target, joined);
            Some(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOP: u32 = 0;
    const JR_RA: u32 = 0x03e0_0008;

    fn i_type(op: u32, rs: u32, rt: u32, imm: i16) -> u32 {
        (op << 26) | (rs << 21) | (rt << 16) | (imm as u16 as u32)
    }

    fn u_type(op: u32, rs: u32, rt: u32, imm: u16) -> u32 {
        (op << 26) | (rs << 21) | (rt << 16) | u32::from(imm)
    }

    fn r_type(rs: u32, rt: u32, rd: u32, funct: u32) -> u32 {
        (rs << 21) | (rt << 16) | (rd << 11) | funct
    }

    fn jal(target: u32) -> u32 {
        (3 << 26) | ((target >> 2) & 0x03ff_ffff)
    }

    #[test]
    fn chunked_epi_level1_and_small_guard_level2_admit_and_reject_violations() {
        let base = 0x8000_0400u32;
        let mut words = vec![NOP; 0x300];
        let epi_idx = 0x200usize;
        let epi_va = base + (epi_idx as u32) * 4;
        let recv_idx = 0x220usize;
        let recv_va = base + (recv_idx as u32) * 4;
        let mq_idx = 0x240usize;
        let mq_va = base + (mq_idx as u32) * 4;
        let l1_idx = 0x40usize;
        let l1_va = base + (l1_idx as u32) * 4;
        let l2_idx = 0xc0usize;
        let l2_va = base + (l2_idx as u32) * 4;

        // Global cart handle slot at 0x800f_1000.
        let cart_slot = 0x800f_1000u32;
        let mut proven = ProvenCartHandles::default();
        proven.global_slots.insert(cart_slot);

        // Minimal osCreateMesgQueue leaf (writes fields 0..0x14 on $a0).
        let mq_body = [
            i_type(0x2b, 4, 0, 0x00),
            i_type(0x2b, 4, 0, 0x04),
            i_type(0x2b, 4, 0, 0x08),
            i_type(0x2b, 4, 0, 0x0c),
            i_type(0x2b, 4, 6, 0x10),
            i_type(0x2b, 4, 5, 0x14),
            JR_RA,
            NOP,
        ];
        words[mq_idx..mq_idx + mq_body.len()].copy_from_slice(&mq_body);
        words[epi_idx] = JR_RA;
        words[recv_idx] = JR_RA;

        // Chunked L1 wrapper(dev=$a0, dram=$a1, size=$a2):
        // loops with cap = 0x200, osCreateMesgQueue, osEPiStartDma(gCartHandle, &mb, 0), osRecvMesg.
        let mut l1 = Vec::new();
        l1.push(i_type(0x09, 29, 29, -0x50));
        l1.push(i_type(0x2b, 29, 31, 0x4c));
        l1.push(r_type(4, 0, 16, 0x21)); // $s0 = dev
        l1.push(r_type(5, 0, 17, 0x21)); // $s1 = dram
        l1.push(r_type(6, 0, 18, 0x21)); // $s2 = rem
        l1.push(i_type(0x09, 29, 4, 0x28)); // $a0 = &mq
        l1.push(jal(mq_va));
        l1.push(NOP);
        // Zero-exit branch: `beq $s2, $zero, epilogue` (patched below)
        let zero_br_idx = l1.len();
        l1.push(NOP);
        l1.push(NOP);
        // Loop header
        let loop_idx = l1.len();
        l1.push(i_type(0x0b, 18, 8, 0x201)); // sltiu $t0, $s2, 0x201 (rem <= 0x200)
        l1.push(i_type(0x05, 8, 0, 2)); // bne $t0, $zero, +2 (skip cap clamp)
        l1.push(r_type(18, 0, 19, 0x21)); // delay: $s3 = $s2 (chunk = rem)
        l1.push(i_type(0x09, 0, 19, 0x200)); // clamped: $s3 = 0x200
        // Fill OSIoMesg at $sp + 0x10: dram (+0x08), dev (+0x0c), size (+0x10)
        l1.push(i_type(0x2b, 29, 17, 0x18)); // sw $s1, 0x18($sp)
        l1.push(i_type(0x2b, 29, 16, 0x1c)); // sw $s0, 0x1c($sp)
        l1.push(i_type(0x2b, 29, 19, 0x20)); // sw $s3, 0x20($sp)
        // Advance cursors & reduce rem before calling osEPiStartDma (IDO schedule)
        let dev_advance_offset = l1.len();
        l1.push(r_type(16, 19, 16, 0x21)); // $s0 += $s3
        l1.push(r_type(17, 19, 17, 0x21)); // $s1 += $s3
        l1.push(r_type(18, 19, 18, 0x23)); // $s2 -= $s3
        // Load gCartHandle -> $a0, &mb -> $a1, OS_READ (0) -> $a2
        l1.push(u_type(0x0f, 0, 4, 0x800f));
        l1.push(i_type(0x23, 4, 4, 0x1000));
        l1.push(i_type(0x09, 29, 5, 0x10));
        l1.push(jal(epi_va));
        l1.push(r_type(0, 0, 6, 0x21)); // $a2 = 0 (OS_READ)
        l1.push(i_type(0x09, 29, 4, 0x28));
        l1.push(jal(recv_va));
        l1.push(NOP);
        let back_idx = l1.len();
        let back_disp = (loop_idx as isize - (back_idx as isize + 1)) as i16;
        l1.push(i_type(0x05, 18, 0, back_disp)); // bne $s2, $zero, loop_idx
        l1.push(NOP);
        let epi_label = l1.len();
        l1[zero_br_idx] = i_type(0x04, 18, 0, (epi_label as isize - (zero_br_idx as isize + 1)) as i16);
        l1.push(i_type(0x23, 29, 31, 0x4c));
        l1.push(JR_RA);
        l1.push(i_type(0x09, 29, 29, 0x50));
        words[l1_idx..l1_idx + l1.len()].copy_from_slice(&l1);

        // Level-2 wrapper(dev=$a0, dram=$a1, size=$a2) with `< 16` guard and
        // `(size + 1) & !1` fast path calling L1.
        let l2 = [
            i_type(0x09, 29, 29, -0x20),
            i_type(0x2b, 29, 31, 0x1c),
            i_type(0x0b, 6, 8, 16),  // idx 2: sltiu $t0, $a2, 16
            i_type(0x04, 8, 0, 4),   // idx 3: beq $t0, $zero, +4 -> idx 8
            NOP,                     // idx 4
            i_type(0x23, 29, 31, 0x1c), // idx 5
            JR_RA,                   // idx 6
            i_type(0x09, 29, 29, 0x20), // idx 7
            i_type(0x09, 6, 6, 1),   // idx 8: addiu $a2, $a2, 1
            i_type(0x09, 0, 9, -2),  // idx 9: addiu $t1, $zero, -2
            r_type(6, 9, 6, 0x24),   // idx 10: and $a2, $a2, $t1
            jal(l1_va),              // idx 11: jal L1
            NOP,                     // idx 12
            i_type(0x23, 29, 31, 0x1c), // idx 13
            JR_RA,                   // idx 14
            i_type(0x09, 29, 29, 0x20), // idx 15
        ];
        words[l2_idx..l2_idx + l2.len()].copy_from_slice(&l2);
        // Callers so both L1 and L2 enter the candidate caller index.
        words[0] = jal(l2_va);
        words[1] = NOP;
        words[2] = JR_RA;

        // Positive: both chunked L1 and small-size-guard L2 (`min_size == 16`) verify.
        let (level1, cart_wrappers) = infer_epi_start_dma_wrappers(
            &words,
            base,
            VirtualAddress::new(epi_va),
            Some(VirtualAddress::new(recv_va)),
            &proven,
        );
        assert!(
            level1.iter().any(|w| w.entry_va == l1_va),
            "chunked osEPiStartDma L1 wrapper must verify"
        );
        let found_l2 = cart_wrappers
            .iter()
            .find(|w| w.entry_va == l2_va)
            .expect("small-size-guard L2 wrapper must verify");
        assert_eq!(found_l2.two_level_target, Some(l1_va));
        assert_eq!(found_l2.min_size, 16);
        assert_eq!(found_l2.device_register, 4);
        assert_eq!(found_l2.dram_register, 5);
        assert_eq!(found_l2.size_register, 6);

        // Negative 1: unproven cart handle rejects chunked L1 (and therefore L2).
        let (no_handle_l1, no_handle_cart) = infer_epi_start_dma_wrappers(
            &words,
            base,
            VirtualAddress::new(epi_va),
            Some(VirtualAddress::new(recv_va)),
            &ProvenCartHandles::default(),
        );
        assert!(no_handle_l1.is_empty());
        assert!(no_handle_cart.is_empty());

        // Negative 2: missing cursor advance in chunked L1 rejects.
        let mut no_advance = words.clone();
        no_advance[l1_idx + dev_advance_offset] = NOP; // remove `$s0 += $s3`
        let (na_l1, na_cart) = infer_epi_start_dma_wrappers(
            &no_advance,
            base,
            VirtualAddress::new(epi_va),
            Some(VirtualAddress::new(recv_va)),
            &proven,
        );
        assert!(!na_l1.iter().any(|w| w.entry_va == l1_va));
        assert!(!na_cart.iter().any(|w| w.entry_va == l2_va));

        // Negative 3: wrong rounding mask (`-4` instead of `-2`) in L2 rejects L2.
        let mut bad_mask = words.clone();
        bad_mask[l2_idx + 9] = i_type(0x09, 0, 9, -4);
        let (_, bm_cart) = infer_epi_start_dma_wrappers(
            &bad_mask,
            base,
            VirtualAddress::new(epi_va),
            Some(VirtualAddress::new(recv_va)),
            &proven,
        );
        assert!(!bm_cart.iter().any(|w| w.entry_va == l2_va));
    }

    #[test]
    fn chunked_epi_loop_backedge_inductiveness_rejects_post_recv_mutations_and_stale_sltiu() {
        let base = 0x8000_0400u32;
        let epi_idx = 0x200usize;
        let epi_va = base + (epi_idx as u32) * 4;
        let recv_idx = 0x220usize;
        let recv_va = base + (recv_idx as u32) * 4;
        let mq_idx = 0x240usize;
        let mq_va = base + (mq_idx as u32) * 4;
        let l1_idx = 0x40usize;
        let l1_va = base + (l1_idx as u32) * 4;

        let cart_slot = 0x800f_1000u32;
        let mut proven = ProvenCartHandles::default();
        proven.global_slots.insert(cart_slot);

        let mq_body = [
            i_type(0x2b, 4, 0, 0x00),
            i_type(0x2b, 4, 0, 0x04),
            i_type(0x2b, 4, 0, 0x08),
            i_type(0x2b, 4, 0, 0x0c),
            i_type(0x2b, 4, 6, 0x10),
            i_type(0x2b, 4, 5, 0x14),
            JR_RA,
            NOP,
        ];

        // Parameterized chunked EPI L1 builder for testing inductive backedge invariants.
        let build_variant = |sltiu_in_entry_delay: bool,
                             backedge_delay: u32,
                             post_recv_insn: Option<u32>,
                             duplicate_dev_copy: bool| {
            let mut words = vec![NOP; 0x300];
            words[mq_idx..mq_idx + mq_body.len()].copy_from_slice(&mq_body);
            words[epi_idx] = JR_RA;
            words[recv_idx] = JR_RA;

            let sltiu_word = i_type(0x0b, 18, 8, 0x201); // sltiu $t0, $s2, 0x201
            let mut l1 = Vec::new();
            l1.push(i_type(0x09, 29, 29, -0x50));
            l1.push(i_type(0x2b, 29, 31, 0x4c));
            l1.push(r_type(4, 0, 16, 0x21)); // $s0 = dev
            if duplicate_dev_copy {
                l1.push(r_type(4, 0, 20, 0x21)); // $s4 = duplicate dev copy!
            }
            l1.push(r_type(5, 0, 17, 0x21)); // $s1 = dram
            l1.push(r_type(6, 0, 18, 0x21)); // $s2 = rem
            l1.push(i_type(0x09, 29, 4, 0x28));
            l1.push(jal(mq_va));
            l1.push(NOP);
            let zero_br_idx = l1.len();
            l1.push(NOP); // patched beq $s2, $zero, epilogue
            l1.push(if sltiu_in_entry_delay { sltiu_word } else { NOP });
            let loop_idx = l1.len();
            if !sltiu_in_entry_delay {
                l1.push(sltiu_word);
            }
            l1.push(i_type(0x05, 8, 0, 2)); // bne $t0, $zero, +2
            l1.push(r_type(18, 0, 19, 0x21)); // delay: $s3 = $s2
            l1.push(i_type(0x09, 0, 19, 0x200)); // clamped: $s3 = 0x200
            l1.push(i_type(0x2b, 29, 17, 0x18)); // mb.dramAddr = $s1
            // When testing duplicate copy, populate mb.devAddr from the non-advancing $s4.
            l1.push(i_type(0x2b, 29, if duplicate_dev_copy { 20 } else { 16 }, 0x1c));
            l1.push(i_type(0x2b, 29, 19, 0x20)); // mb.size = $s3
            l1.push(r_type(16, 19, 16, 0x21)); // $s0 += $s3
            l1.push(r_type(17, 19, 17, 0x21)); // $s1 += $s3
            l1.push(r_type(18, 19, 18, 0x23)); // $s2 -= $s3
            l1.push(u_type(0x0f, 0, 4, 0x800f));
            l1.push(i_type(0x23, 4, 4, 0x1000));
            l1.push(i_type(0x09, 29, 5, 0x10));
            l1.push(jal(epi_va));
            l1.push(r_type(0, 0, 6, 0x21));
            l1.push(i_type(0x09, 29, 4, 0x28));
            l1.push(jal(recv_va));
            l1.push(NOP);
            if let Some(extra) = post_recv_insn {
                l1.push(extra);
            }
            let back_idx = l1.len();
            let back_disp = (loop_idx as isize - (back_idx as isize + 1)) as i16;
            l1.push(i_type(0x05, 18, 0, back_disp)); // bne $s2, $zero, loop_idx
            l1.push(backedge_delay);
            let epi_label = l1.len();
            l1[zero_br_idx] =
                i_type(0x04, 18, 0, (epi_label as isize - (zero_br_idx as isize + 1)) as i16);
            l1.push(i_type(0x23, 29, 31, 0x4c));
            l1.push(JR_RA);
            l1.push(i_type(0x09, 29, 29, 0x50));
            words[l1_idx..l1_idx + l1.len()].copy_from_slice(&l1);
            words[0] = jal(l1_va);
            words[1] = NOP;
            words[2] = JR_RA;

            let (level1, _) = infer_epi_start_dma_wrappers(
                &words,
                base,
                VirtualAddress::new(epi_va),
                Some(VirtualAddress::new(recv_va)),
                &proven,
            );
            level1.iter().any(|w| w.entry_va == l1_va)
        };

        let sltiu_word = i_type(0x0b, 18, 8, 0x201);

        // Positive 1: contiguous control with `sltiu` inside loop header.
        assert!(
            build_variant(false, NOP, None, false),
            "contiguous chunked EPI loop with sltiu in header must admit"
        );
        // Positive 2: legal IDO loop with `sltiu` in BOTH entry and backedge delay slots.
        assert!(
            build_variant(true, sltiu_word, None, false),
            "legal chunked EPI loop with sltiu in both delay slots must admit"
        );

        // Negative 1 (B1.1): ROM gap `addiu $s0, $s0, 0x100` after `osRecvMesg`.
        assert!(
            !build_variant(false, NOP, Some(i_type(0x09, 16, 16, 0x100)), false),
            "post-osRecvMesg ROM cursor gap mutation must fail closed"
        );
        // Negative 2 (B1.2): RDRAM gap `addiu $s1, $s1, 0x100` after `osRecvMesg`.
        assert!(
            !build_variant(false, NOP, Some(i_type(0x09, 17, 17, 0x100)), false),
            "post-osRecvMesg RDRAM cursor gap mutation must fail closed"
        );
        // Negative 3 (B1.3): skipped half `addiu $s2, $s2, -0x200` after `osRecvMesg`.
        assert!(
            !build_variant(false, NOP, Some(i_type(0x09, 18, 18, -0x200)), false),
            "post-osRecvMesg remainder mutation must fail closed"
        );
        // Negative 4 (B1.4): stale clamp test (`sltiu` only in entry delay slot, `NOP` in backedge delay slot).
        assert!(
            !build_variant(true, NOP, None, false),
            "sltiu only in entry delay slot with NOP in backedge delay slot must fail closed"
        );
        // Negative 5: mutation hidden inside backedge delay slot itself.
        assert!(
            !build_variant(false, i_type(0x09, 16, 16, 0x100), None, false),
            "backedge delay-slot ROM cursor mutation must fail closed"
        );
        // Negative 6: duplicate callee-saved copy of `dev` feeding non-advancing mb.devAddr.
        assert!(
            !build_variant(false, NOP, None, true),
            "duplicate callee-saved argument copy must fail closed"
        );
    }

    #[test]
    fn chunked_epi_loop_rejects_mismatched_header_sltiu_and_mutated_loop_carried_callee_saved_regs()
    {
        let base = 0x8000_0400u32;
        let epi_idx = 0x200usize;
        let epi_va = base + (epi_idx as u32) * 4;
        let recv_idx = 0x220usize;
        let recv_va = base + (recv_idx as u32) * 4;
        let mq_idx = 0x240usize;
        let mq_va = base + (mq_idx as u32) * 4;
        let l1_idx = 0x40usize;
        let l1_va = base + (l1_idx as u32) * 4;

        let cart_slot = 0x800f_1000u32;
        let mut proven = ProvenCartHandles::default();
        proven.global_slots.insert(cart_slot);

        let mq_body = [
            i_type(0x2b, 4, 0, 0x00),
            i_type(0x2b, 4, 0, 0x04),
            i_type(0x2b, 4, 0, 0x08),
            i_type(0x2b, 4, 0, 0x0c),
            i_type(0x2b, 4, 6, 0x10),
            i_type(0x2b, 4, 5, 0x14),
            JR_RA,
            NOP,
        ];

        enum Case {
            // B1-a: header writes `$t1` (`sltiu $t1, $s2, 0x201`) while `bne` tests `$t0`
            // from entry delay slot and backedge delay slot is `NOP`.
            MismatchedHeaderSltiu,
            // B1-b positive: `$s5 = gCartHandle` cached before loop, unmutated.
            CachedCartHandleValid,
            // B1-b positive 2: `$s3` (`chunk_gpr`) holds pre-loop `&mq` before loop,
            // then is unconditionally redefined as `min(rem, cap)` on every iteration.
            PreLoopDeadChunkGprReused,
            // B1-b negative 1: `$s5 = gCartHandle`, mutated `move $s5, $zero` after `osRecvMesg`.
            CachedCartHandleMutated,
            // B1-b negative 2: `$s6 = 0` (`OS_READ`), mutated `addiu $s6, $zero, 1` after `osRecvMesg`.
            CachedDirectionMutated,
            // B1-b negative 3: `$s7 = &mb`, mutated `addiu $s7, $s7, 0x10` after `osRecvMesg`.
            CachedMbPtrMutated,
            // B1-b negative 4: `$s6 = 0x200` clamp cap, mutated `addiu $s6, $zero, 0x400` after `osRecvMesg`.
            CachedClampCapMutated,
        }

        let run_case = |case: Case| -> bool {
            let mut words = vec![NOP; 0x300];
            words[mq_idx..mq_idx + mq_body.len()].copy_from_slice(&mq_body);
            words[epi_idx] = JR_RA;
            words[recv_idx] = JR_RA;

            let sltiu_t0 = i_type(0x0b, 18, 8, 0x201); // sltiu $t0, $s2, 0x201
            let sltiu_t1 = i_type(0x0b, 18, 9, 0x201); // sltiu $t1, $s2, 0x201
            let mut l1 = Vec::new();
            l1.push(i_type(0x09, 29, 29, -0x50));
            l1.push(i_type(0x2b, 29, 31, 0x4c));
            l1.push(r_type(4, 0, 16, 0x21)); // $s0 = dev
            l1.push(r_type(5, 0, 17, 0x21)); // $s1 = dram
            l1.push(r_type(6, 0, 18, 0x21)); // $s2 = rem
            // Pre-loop setup for loop-carried callee-saved registers.
            match case {
                Case::CachedCartHandleValid | Case::CachedCartHandleMutated => {
                    l1.push(u_type(0x0f, 0, 21, 0x800f));
                    l1.push(i_type(0x23, 21, 21, 0x1000)); // $s5 = gCartHandle
                }
                Case::CachedDirectionMutated => {
                    l1.push(r_type(0, 0, 22, 0x21)); // $s6 = 0 (OS_READ)
                }
                Case::CachedMbPtrMutated => {
                    l1.push(i_type(0x09, 29, 23, 0x10)); // $s7 = &mb ($sp + 0x10)
                }
                Case::CachedClampCapMutated => {
                    l1.push(i_type(0x09, 0, 22, 0x200)); // $s6 = 0x200
                }
                Case::PreLoopDeadChunkGprReused => {
                    l1.push(i_type(0x09, 29, 19, 0x28)); // $s3 = &mq (pre-loop value dead at loop_head)
                }
                Case::MismatchedHeaderSltiu => {}
            }
            l1.push(i_type(0x09, 29, 4, 0x28));
            l1.push(jal(mq_va));
            l1.push(NOP);
            let zero_br_idx = l1.len();
            l1.push(NOP); // patched beq $s2, $zero, epilogue
            l1.push(match case {
                Case::MismatchedHeaderSltiu => sltiu_t0,
                _ => NOP,
            });
            let loop_idx = l1.len();
            l1.push(match case {
                Case::MismatchedHeaderSltiu => sltiu_t1, // writes $t1, NOT $t0!
                _ => sltiu_t0,
            });
            l1.push(i_type(0x05, 8, 0, 2)); // bne $t0, $zero, +2
            l1.push(r_type(18, 0, 19, 0x21)); // delay: $s3 = $s2
            l1.push(match case {
                Case::CachedClampCapMutated => r_type(22, 0, 19, 0x21), // move $s3, $s6 (0x200)
                _ => i_type(0x09, 0, 19, 0x200),
            });
            l1.push(i_type(0x2b, 29, 17, 0x18)); // mb.dramAddr = $s1
            l1.push(i_type(0x2b, 29, 16, 0x1c)); // mb.devAddr = $s0
            l1.push(i_type(0x2b, 29, 19, 0x20)); // mb.size = $s3
            l1.push(r_type(16, 19, 16, 0x21)); // $s0 += $s3
            l1.push(r_type(17, 19, 17, 0x21)); // $s1 += $s3
            l1.push(r_type(18, 19, 18, 0x23)); // $s2 -= $s3
            // Set up osEPiStartDma($a0=handle, $a1=&mb, $a2=direction).
            match case {
                Case::CachedCartHandleValid | Case::CachedCartHandleMutated => {
                    l1.push(r_type(21, 0, 4, 0x21)); // $a0 = $s5
                }
                _ => {
                    l1.push(u_type(0x0f, 0, 4, 0x800f));
                    l1.push(i_type(0x23, 4, 4, 0x1000));
                }
            }
            match case {
                Case::CachedMbPtrMutated => {
                    l1.push(r_type(23, 0, 5, 0x21)); // $a1 = $s7
                }
                _ => {
                    l1.push(i_type(0x09, 29, 5, 0x10));
                }
            }
            l1.push(jal(epi_va));
            l1.push(match case {
                Case::CachedDirectionMutated => r_type(22, 0, 6, 0x21), // $a2 = $s6
                _ => r_type(0, 0, 6, 0x21),
            });
            l1.push(i_type(0x09, 29, 4, 0x28));
            l1.push(jal(recv_va));
            l1.push(NOP);
            match case {
                Case::CachedCartHandleMutated => {
                    l1.push(r_type(0, 0, 21, 0x21)); // move $s5, $zero
                }
                Case::CachedDirectionMutated => {
                    l1.push(i_type(0x09, 0, 22, 1)); // addiu $s6, $zero, 1 (OS_WRITE!)
                }
                Case::CachedMbPtrMutated => {
                    l1.push(i_type(0x09, 23, 23, 0x10)); // addiu $s7, $s7, 0x10
                }
                Case::CachedClampCapMutated => {
                    l1.push(i_type(0x09, 0, 22, 0x400)); // addiu $s6, $zero, 0x400
                }
                Case::MismatchedHeaderSltiu
                | Case::CachedCartHandleValid
                | Case::PreLoopDeadChunkGprReused => {}
            }
            let back_idx = l1.len();
            let back_disp = (loop_idx as isize - (back_idx as isize + 1)) as i16;
            l1.push(i_type(0x05, 18, 0, back_disp));
            l1.push(NOP);
            let epi_label = l1.len();
            l1[zero_br_idx] =
                i_type(0x04, 18, 0, (epi_label as isize - (zero_br_idx as isize + 1)) as i16);
            l1.push(i_type(0x23, 29, 31, 0x4c));
            l1.push(JR_RA);
            l1.push(i_type(0x09, 29, 29, 0x50));
            words[l1_idx..l1_idx + l1.len()].copy_from_slice(&l1);
            words[0] = jal(l1_va);
            words[1] = NOP;
            words[2] = JR_RA;

            let (level1, _) = infer_epi_start_dma_wrappers(
                &words,
                base,
                VirtualAddress::new(epi_va),
                Some(VirtualAddress::new(recv_va)),
                &proven,
            );
            level1.iter().any(|w| w.entry_va == l1_va)
        };

        assert!(
            run_case(Case::CachedCartHandleValid),
            "unmutated loop-carried $s5 cart handle must admit"
        );
        assert!(
            run_case(Case::PreLoopDeadChunkGprReused),
            "pre-loop dead value in chunk_gpr unconditionally redefined at loop_head must admit"
        );
        assert!(
            !run_case(Case::MismatchedHeaderSltiu),
            "header sltiu writing $t1 while branch tests $t0 from entry delay + NOP backedge must fail closed"
        );
        assert!(
            !run_case(Case::CachedCartHandleMutated),
            "mutating loop-carried $s5 cart handle after osRecvMesg must fail closed"
        );
        assert!(
            !run_case(Case::CachedDirectionMutated),
            "mutating loop-carried $s6 OS_READ constant after osRecvMesg must fail closed"
        );
        assert!(
            !run_case(Case::CachedMbPtrMutated),
            "mutating loop-carried $s7 &mb pointer after osRecvMesg must fail closed"
        );
        assert!(
            !run_case(Case::CachedClampCapMutated),
            "mutating loop-carried $s6 clamp cap after osRecvMesg must fail closed"
        );
    }

    #[test]
    fn wave4a_straight_line_epi_admits_cart_init_mq_kseg0_leaf_and_timing_store() {
        let base = 0x8002_0000u32;
        let epi_va = base + 0x040;
        let recv_va = base + 0x060;
        let cart_init_va = base + 0x080;
        let mq_va = base + 0x0a0;
        let cache_va = base + 0x0e0;
        let kseg0_va = base + 0x120;
        let w1_va = base + 0x160;
        let w2_va = base + 0x260;

        let mut words = vec![NOP; 0x120];
        let mut proven = ProvenCartHandles::default();
        proven.direct_handles.insert(0x800f_0800);
        proven.global_slots.insert(0x800f_1000);
        proven.cart_rom_init_va = Some(cart_init_va);

        // Stubs
        words[(epi_va - base) as usize / 4] = JR_RA;
        words[(recv_va - base) as usize / 4] = JR_RA;
        words[(cart_init_va - base) as usize / 4] = JR_RA;

        // osCreateMesgQueue leaf
        let mq_i = (mq_va - base) as usize / 4;
        words[mq_i] = i_type(0x2b, 4, 0, 8);
        words[mq_i + 1] = i_type(0x2b, 4, 6, 16);
        words[mq_i + 2] = JR_RA;
        words[mq_i + 3] = i_type(0x2b, 4, 5, 20);

        // osInvalDCache leaf
        let c_i = (cache_va - base) as usize / 4;
        words[c_i] = (0x2f << 26) | (4 << 21) | (17 << 16); // cache 17, 0($a0)
        words[c_i + 1] = JR_RA;

        // 3-insn KSEG0-normalize leaf: lui $at, 0x8000; jr $ra; or $v0, $a0, $at
        let k_i = (kseg0_va - base) as usize / 4;
        words[k_i] = u_type(0x0f, 0, 1, 0x8000);
        words[k_i + 1] = JR_RA;
        words[k_i + 2] = r_type(4, 1, 2, 0x25);

        // Wrapper 1: osCartRomInit() + osCreateMesgQueue(&local_mq) + osInvalDCache + osEPiStartDma + osRecvMesg
        let w1 = [
            i_type(0x09, 29, 29, -0x50),
            i_type(0x2b, 29, 31, 0x4c),
            r_type(4, 0, 16, 0x21), // $s0 = dev
            r_type(5, 0, 17, 0x21), // $s1 = dram
            r_type(6, 0, 18, 0x21), // $s2 = size
            jal(cart_init_va),
            NOP,
            i_type(0x09, 29, 4, 0x28), // &local_mq
            jal(mq_va),
            r_type(2, 0, 19, 0x21), // delay: $s3 = $v0 (CartHandle!)
            r_type(17, 0, 4, 0x21),
            jal(cache_va),
            r_type(18, 0, 5, 0x21),
            r_type(19, 0, 4, 0x21), // $a0 = CartHandle
            i_type(0x09, 29, 5, 0x10), // $a1 = &mb
            r_type(0, 0, 6, 0x21), // $a2 = OS_READ
            i_type(0x2b, 29, 17, 0x18), // mb.dramAddr
            i_type(0x2b, 29, 16, 0x1c), // mb.devAddr
            jal(epi_va),
            i_type(0x2b, 29, 18, 0x20), // mb.size
            i_type(0x09, 29, 4, 0x28),
            jal(recv_va),
            NOP,
            i_type(0x23, 29, 31, 0x4c),
            JR_RA,
            i_type(0x09, 29, 29, 0x50),
        ];
        let w1_i = (w1_va - base) as usize / 4;
        words[w1_i..w1_i + w1.len()].copy_from_slice(&w1);

        // Wrapper 2: kseg0_or_leaf(dram) + sw const, 20(handle) + osEPiStartDma + osRecvMesg
        let build_w2 = |handle_store_word: u32| -> Vec<u32> {
            vec![
                i_type(0x09, 29, 29, -0x20),
                i_type(0x2b, 29, 31, 0x14),
                i_type(0x2b, 29, 4, 0x20), // dev
                i_type(0x2b, 29, 5, 0x24), // dram
                i_type(0x2b, 29, 6, 0x28), // size
                jal(kseg0_va),
                i_type(0x23, 29, 4, 0x24), // $a0 = dram
                u_type(0x0f, 0, 5, 0x800e),
                i_type(0x09, 5, 5, 0x2000), // $a1 = &global_mb (0x800e_2000)
                u_type(0x0f, 0, 3, 0x800f),
                i_type(0x09, 3, 3, 0x1000), // $v1 = &gCartHandle (0x800f_1000)
                i_type(0x23, 3, 8, 0), // $t0 = *gCartHandle (CartHandle)
                i_type(0x23, 29, 9, 0x20), // $t1 = dev
                i_type(0x23, 29, 10, 0x28), // $t2 = size
                i_type(0x2b, 5, 2, 8), // mb.dramAddr = dram | 0x8000_0000
                i_type(0x2b, 5, 9, 12), // mb.devAddr = dev
                i_type(0x2b, 5, 10, 16), // mb.size = size
                i_type(0x09, 0, 11, 2), // $t3 = 2
                handle_store_word,
                i_type(0x23, 3, 4, 0), // $a0 = *gCartHandle
                jal(epi_va),
                r_type(0, 0, 6, 0x25), // $a2 = OS_READ
                jal(recv_va),
                NOP,
                i_type(0x23, 29, 31, 0x14),
                JR_RA,
                i_type(0x09, 29, 29, 0x20),
            ]
        };

        let w2_ok = build_w2(i_type(0x2b, 8, 11, 20)); // sw $t3, 20($t0) -> benign timing/cmdType
        let w2_i = (w2_va - base) as usize / 4;
        words[w2_i..w2_i + w2_ok.len()].copy_from_slice(&w2_ok);
        words[0] = jal(w1_va);
        words[2] = jal(w2_va);
        words[4] = JR_RA;

        let (_, cart) = infer_epi_start_dma_wrappers(
            &words,
            base,
            VirtualAddress::new(epi_va),
            Some(VirtualAddress::new(recv_va)),
            &proven,
        );
        let found1 = cart.iter().find(|w| w.entry_va == w1_va).expect("w1 admitted");
        assert_eq!((found1.device_register, found1.dram_register, found1.size_register, found1.dram_or_kseg0), (4, 5, 6, false));
        let found2 = cart.iter().find(|w| w.entry_va == w2_va).expect("w2 admitted");
        assert_eq!((found2.device_register, found2.dram_register, found2.size_register, found2.dram_or_kseg0), (4, 5, 6, true));

        // Adversarial negative 1: storing to handle+12 (`baseAddress`) MUST fail closed!
        let w2_bad_base = build_w2(i_type(0x2b, 8, 11, 12));
        words[w2_i..w2_i + w2_bad_base.len()].copy_from_slice(&w2_bad_base);
        let (_, cart_bad_base) = infer_epi_start_dma_wrappers(
            &words,
            base,
            VirtualAddress::new(epi_va),
            Some(VirtualAddress::new(recv_va)),
            &proven,
        );
        assert!(
            !cart_bad_base.iter().any(|w| w.entry_va == w2_va),
            "store to OSPiHandle+12 (baseAddress) must fail closed"
        );

        // Adversarial negative 2: byte store to handle+9 (`domain`) MUST fail closed!
        let w2_bad_dom = build_w2(i_type(0x28, 8, 11, 9));
        words[w2_i..w2_i + w2_bad_dom.len()].copy_from_slice(&w2_bad_dom);
        let (_, cart_bad_dom) = infer_epi_start_dma_wrappers(
            &words,
            base,
            VirtualAddress::new(epi_va),
            Some(VirtualAddress::new(recv_va)),
            &proven,
        );
        assert!(
            !cart_bad_dom.iter().any(|w| w.entry_va == w2_va),
            "store to OSPiHandle+9 (domain) must fail closed"
        );

        // Adversarial negative 3: kseg0 leaf writing callee-saved $s0 MUST fail closed!
        words[w2_i..w2_i + w2_ok.len()].copy_from_slice(&w2_ok);
        words[k_i] = u_type(0x0f, 0, 16, 0x8000); // lui $s0, 0x8000!
        words[k_i + 2] = r_type(4, 16, 2, 0x25);
        let (_, cart_bad_leaf) = infer_epi_start_dma_wrappers(
            &words,
            base,
            VirtualAddress::new(epi_va),
            Some(VirtualAddress::new(recv_va)),
            &proven,
        );
        assert!(
            !cart_bad_leaf.iter().any(|w| w.entry_va == w2_va),
            "kseg0 leaf writing callee-saved $s0 must fail closed"
        );
    }

    #[test]
    fn wave4a_sdk20h_cart_rom_init_delay_slot_handle_and_temp_slot_pointer() {
        let base = 0x8000_0000u32;
        let mut words = vec![NOP; 0x160];
        let idx = |va: u32| ((va - base) / 4) as usize;

        // Regression test: empty/unrelated buffer must return None (never panic).
        assert!(discover_sdk20h_cart_rom_init_binding(&words, base).is_none());

        let init_va = base + 0x200;
        let raw_read_va = base + 0x140;
        let helper_va = base + 0x160;
        let epi_va = base + 0x180;
        let handle_va = 0x800f_b450u32; // lui 0x8010 + (-19376)
        let slot_va = 0x800d_ccdcu32; // lui 0x800e + (-13092)

        words[idx(raw_read_va)] = JR_RA;
        words[idx(helper_va)] = JR_RA;
        words[idx(epi_va)] = JR_RA;

        // Caller calls osCartRomInit and stores returned $v0 into gCartHandle in
        // the delay slot of the immediately following jal.
        words[0] = jal(init_va);
        words[1] = NOP;
        words[2] = u_type(0x0f, 0, 1, 0x800e);
        words[3] = jal(helper_va);
        words[4] = i_type(0x2b, 1, 2, -13092); // sw $v0, gCartHandle($at)
        // Reader hoists &gCartHandle into temporary $v1 and only reads 0($v1).
        words[8] = u_type(0x0f, 0, 3, 0x800e);
        words[9] = i_type(0x09, 3, 3, -13092);
        words[10] = i_type(0x23, 3, 4, 0);
        words[11] = jal(epi_va);
        words[12] = NOP;
        words[13] = JR_RA;

        // SDK 2.0H osCartRomInit starting with 2-word fast-path check before
        // `addiu $sp, $sp, -32`.
        let build_init = |include_base_addr: bool| -> Vec<u32> {
            vec![
                u_type(0x0f, 0, 14, 0x8010),
                i_type(0x23, 14, 14, -19364),
                i_type(0x09, 29, 29, -32),
                i_type(0x2b, 29, 31, 20),
                u_type(0x0f, 0, 1, 0x8010),
                i_type(0x28, 1, 0, -19372), // +4 = 0 (type)
                u_type(0x0f, 0, 15, 0xb000),
                if include_base_addr {
                    i_type(0x2b, 1, 15, -19364) // +12 = 0xb000_0000
                } else {
                    NOP
                },
                jal(raw_read_va),
                i_type(0x09, 29, 5, 28),
                u_type(0x0f, 0, 1, 0x8010),
                i_type(0x28, 1, 8, -19371), // +5
                i_type(0x28, 1, 9, -19370), // +6
                i_type(0x28, 1, 10, -19369), // +7
                i_type(0x28, 1, 11, -19368), // +8
                i_type(0x28, 1, 0, -19367), // +9 = 0 (domain)
                i_type(0x2b, 1, 0, -19360), // +16 = 0 (speed)
                u_type(0x0f, 0, 2, 0x8010),
                i_type(0x09, 2, 2, -19376),
                i_type(0x23, 29, 31, 20),
                i_type(0x09, 29, 29, 32),
                JR_RA,
                NOP,
                NOP,
            ]
        };

        let init_ok = build_init(true);
        words[idx(init_va)..idx(init_va) + init_ok.len()].copy_from_slice(&init_ok);
        let binding = discover_sdk20h_cart_rom_init_binding(&words, base)
            .expect("SDK 2.0H osCartRomInit must be discovered at jal entry");
        assert_eq!(binding.vram, init_va);
        assert_eq!(binding.handle_vram, handle_va);

        let proven = discover_proven_cart_handles(&words, base, &[base], &binding);
        assert!(proven.contains_direct_handle(handle_va));
        assert!(
            proven.contains_global_slot(slot_va),
            "delay-slot gCartHandle store + readonly $v1 load must prove global slot"
        );

        // Adversarial negative 1: missing baseAddress store must fail closed.
        let init_bad = build_init(false);
        words[idx(init_va)..idx(init_va) + init_bad.len()].copy_from_slice(&init_bad);
        assert!(
            discover_sdk20h_cart_rom_init_binding(&words, base).is_none(),
            "missing baseAddress store must reject SDK 2.0H osCartRomInit"
        );

        // Adversarial negative 2: writing through hoisted $v1 invalidates single-writer slot.
        words[idx(init_va)..idx(init_va) + init_ok.len()].copy_from_slice(&init_ok);
        words[10] = i_type(0x2b, 3, 4, 0); // sw $a0, 0($v1)
        let proven_written = discover_proven_cart_handles(&words, base, &[base], &binding);
        assert!(
            !proven_written.contains_global_slot(slot_va),
            "store through hoisted $v1 pointer must reject global handle slot"
        );
    }
}

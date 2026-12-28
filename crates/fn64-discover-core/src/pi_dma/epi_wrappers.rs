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
        for (idx, &word) in boot_words.iter().enumerate().take(limit).skip(call_idx + 2) {
            if !matches!(classify_control(word), ControlOp::Plain) {
                break;
            }
            let opcode = op(word);
            if opcode == 0x2b && rt(word) == 2 {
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

/// Prove that a hoisted callee-saved register (`$s0..$s7`) initialized to a
/// candidate `gCartHandle` slot address is used strictly as the base of plain
/// load instructions until unconditionally killed/restored on every reachable
/// path inside a bounded local function window (zero stores, zero copies, zero
/// escapes across `jr $ra` or indirect jumps).
fn is_hoisted_readonly_slot_pointer(
    boot_words: &[u32],
    boot_va_start: u32,
    def_idx: usize,
    reg: u8,
) -> bool {
    const MAX_HOIST_WINDOW: usize = 160;
    if !(16..=23).contains(&reg) {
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
                if !killed {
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EpiVal {
    Unknown,
    Const(u32),
    Stack(i32),
    Arg(EpiParamSlot),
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
    device: EpiParamSlot,
    size: EpiParamSlot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EpiState {
    regs: [EpiVal; 32],
    stack: BTreeMap<i32, EpiVal>,
    mem: BTreeMap<u32, EpiVal>,
    saw_dma: Option<EpiObservedCall>,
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
        }
    }

    fn join(&self, other: &Self) -> Option<Self> {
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
                        self.mem.insert(addr, val);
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
                        let aligned = addr & !3;
                        self.mem.remove(&aligned);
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
        ) {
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
                });
            }
            continue;
        }

        // Level-2 wrappers calling this parameterized Level-1 wrapper with a
        // proven Cartridge-ROM handle and fixed `OS_READ (0)` direction.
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
            if state.regs[29] != EpiVal::Stack(0) {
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
                merge_state(&mut states, i + 1, state)?;
            }
            ControlOp::Jal { .. } => {
                let delay = *window.get(i + 1)?;
                if !matches!(classify_control(delay), ControlOp::Plain) {
                    return None;
                }
                let target = direct_jal_target(word, VirtualAddress::new(pc))?;
                state.step_plain(delay, proven);

                if target == os_epi_start_dma {
                    if state.saw_dma.is_some() {
                        return None;
                    }
                    let mb = state.regs[5];
                    let EpiVal::Arg(dram) = state.read_msg_word(mb, 8) else {
                        return None;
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
                        device,
                        size,
                    });
                    state.clobber_call(false);
                    merge_state(&mut states, i + 2, state)?;
                } else if Some(target) == os_recv_mesg && state.saw_dma.is_some() {
                    state.clobber_call(false);
                    merge_state(&mut states, i + 2, state)?;
                } else {
                    let helper_delta = target.checked_sub(image_va_start)?;
                    if !helper_delta.is_multiple_of(4) {
                        return None;
                    }
                    let helper_idx = (helper_delta / 4) as usize;
                    let helper_slice = words.get(helper_idx..)?;
                    if !is_cache_maintenance_leaf(helper_slice) {
                        return None;
                    }
                    state.clobber_call(true);
                    merge_state(&mut states, i + 2, state)?;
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
    })
}

fn verify_epi_level2_wrapper(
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

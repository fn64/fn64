//! Captured-caller constant PI-DMA overlay recovery (`EvaluatedOverlayV1`).
//!
//! When a captured code bank (materialized by deterministic boot capture) has
//! unresolved external direct `jal` targets outside `boot` and all captured
//! banks, this module checks whether that captured bank contains constant-arg
//! calls to a CFG-verified `boot` cartridge-ROM read wrapper (`osPiStartDma`,
//! `osEPiStartDma`, chunked `osEPiStartDma`, or a level-2 `size_is_end`
//! chunked/direct wrapper over a verified level-1 cart-read wrapper).
//!
//! Every admitted overlay clears strict soundness gates before entering the
//! guarded generation catalog (`GenerationTopologyV1` +
//! `BackedPrecompiledGenerationCatalogV1`):
//! 1. The `boot` loader wrapper is proven from `boot`'s machine code alone to
//!    perform `OS_READ` from a proven Cartridge-ROM handle into RDRAM with exact
//!    byte-span semantics (no arbitrary writes, no unverified callees, exact
//!    chunk advancement and exhaustion for chunked loops).
//! 2. Every call site in the captured bank supplies constant `(dev, len/end, dram)`
//!    arguments along its single-entry straight-line slice (allowing a single
//!    unconditionally-dominating predecessor branch delay slot).
//! 3. Destination RDRAM spans are 4-byte-aligned, within 8 MiB RDRAM, strictly
//!    physically disjoint from `boot` and every captured bank, and free of
//!    partial overlaps or physical aliases with any other constant load from
//!    the caller.
//! 4. Only slots covering at least one unresolved external direct `Call` target
//!    from the captured caller's CFG are admitted; every admitted stage has a
//!    valid `.text` extent, pairwise non-prefix-compatible `.text` bytes within
//!    its slot (so live SHA-256 activation uniquely identifies the generation),
//!    and clean CFG decode across every non-delay-slot unresolved target in its
//!    `.text` span.
//! 5. Backing bytes are recorded via `MaterializationEvaluatorV1::RawPhysicalRomCopyV1`
//!    (content-free, deterministically re-derivable receipts).

use super::{rnc1_loader::compute_single_blob_text_end, EvaluatedOverlayV1};
use crate::banks::boot_tail::cfg_decodes_cleanly;
use crate::boot_capture::BootCaptureBankV1;
use crate::cfg::{classify_control, BlockTerminator, ControlOp};
use crate::facts::{
    BankBackingV1, Fact, FactDb, MaterializationEvaluatorV1, MaterializedImageSourceV1, ProofState,
    RomAddressSpace,
};
use crate::hardware_address::direct_mapped_physical_span;
use crate::host_bindings::{
    discover_cart_rom_init_binding, discover_epi_start_dma_host_binding,
    discover_pi_start_dma_host_binding, discover_recv_mesg_host_binding,
    discover_start_thread_host_binding,
};
use crate::loaders::VirtualAddress;
use crate::materialized_image::{evaluate_materialized_image_v1, MaterializedImageLimitsV1};
use crate::pi_dma::epi_wrappers::is_cache_maintenance_leaf;
use crate::pi_dma::{
    direct_jal_target, discover_proven_cart_handles, infer_epi_start_dma_wrappers,
    infer_pi_start_dma_wrappers_with_context, normalize_cart_rom_device_address, DmaWrapperContext,
    ProvenCartHandles,
};
use crate::resolve::build_cfg_value_set_closed;
use crate::rom::NormalizedRom;
use fn64_cpu_runtime::decoder::decode;
use std::collections::{BTreeMap, BTreeSet};

const RDRAM_WINDOW_BYTES: u32 = 0x0080_0000;
const MAX_CHUNKED_L1_WORDS: usize = 128;
const MAX_CHUNKED_L2_WORDS: usize = 96;
const MAX_WRAPPER_CANDIDATES: usize = 1024;
const MAX_CALLER_SLICE_WORDS: usize = 24;
const MAX_EVALUATED_OVERLAY_BYTES: usize = 2 * 1024 * 1024;
const MAX_ADMITTED_STAGES: usize = 64;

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
fn is_callee_saved(reg: u8) -> bool {
    matches!(reg, 16..=23 | 28 | 29 | 30)
}

fn written_gpr(word: u32) -> Option<u8> {
    match op(word) {
        0x00 => match word & 0x3f {
            0x08 | 0x0c | 0x0d | 0x0f | 0x11 | 0x13 | 0x18..=0x1f | 0x30..=0x37 => None,
            _ => {
                let d = rd(word);
                (d != 0).then_some(d)
            }
        },
        0x01 if matches!(rt(word), 0x10..=0x13) => Some(31),
        0x10..=0x12 if matches!(rs(word), 0..=2) => {
            let d = rt(word);
            (d != 0).then_some(d)
        }
        0x08..=0x0f | 0x18..=0x1b | 0x20..=0x27 | 0x30 | 0x34 | 0x37 | 0x38 | 0x3c => {
            let d = rt(word);
            (d != 0).then_some(d)
        }
        0x03 => Some(31),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct VerifiedCartReadWrapper {
    entry_va: u32,
    dram_register: u8,
    device_register: u8,
    size_register: u8,
    size_is_end: bool,
}

/// Pure local-queue initializer leaf (`osCreateMesgQueue`-shaped): straight-line
/// function of <= 16 words with no calls or branches that writes only through
/// `$a0` at word-aligned offsets `0..=20` and returns via `jr $ra`.
fn is_local_mesg_queue_init_leaf(boot_words: &[u32], boot_start: u32, target_va: u32) -> bool {
    let Some(off) = target_va.checked_sub(boot_start) else {
        return false;
    };
    if !off.is_multiple_of(4) {
        return false;
    }
    let start_idx = (off / 4) as usize;
    let max_end = (start_idx + 16).min(boot_words.len());
    let mut saw_store = false;
    let mut idx = start_idx;
    while idx < max_end {
        let word = boot_words[idx];
        let check_plain = |w: u32, saw_store: &mut bool| -> bool {
            match op(w) {
                0x2b => {
                    // `sw rt, off($a0)` with `0 <= off <= 20` and 4-byte aligned.
                    let off = imm(w);
                    if rs(w) != 4 || off < 0 || off > 20 || off % 4 != 0 {
                        return false;
                    }
                    *saw_store = true;
                    true
                }
                0x00 => {
                    // Pure register move/arith not writing callee-saved regs.
                    written_gpr(w).is_none_or(|d| !is_callee_saved(d))
                }
                0x09 | 0x0c | 0x0d | 0x0f => {
                    written_gpr(w).is_none_or(|d| !is_callee_saved(d))
                }
                _ => false,
            }
        };
        if is_jr_ra(word) {
            let Some(&delay) = boot_words.get(idx + 1) else {
                return false;
            };
            if !matches!(classify_control(delay), ControlOp::Plain) {
                return false;
            }
            if !check_plain(delay, &mut saw_store) {
                return false;
            }
            return saw_store;
        }
        if !matches!(classify_control(word), ControlOp::Plain) {
            return false;
        }
        if !check_plain(word, &mut saw_store) {
            return false;
        }
        idx += 1;
    }
    false
}

/// Symbolic value lattice for verifying a level-1 chunked `osEPiStartDma`
/// Cartridge-ROM read loop wrapper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum L1Val {
    Unknown,
    Const(u32),
    Stack(i32),
    Arg(u8),
    CartHandle,
    Cursor { arg: u8, stepped: bool },
    Rem { arg: u8, stepped: bool },
    Chunk { arg: u8, cap: u32 },
    CmpRemLeCap { arg: u8, cap: u32 },
    CmpRemLtCap { arg: u8, cap: u32 },
    CmpCapLtRem { arg: u8, cap: u32 },
}

impl L1Val {
    fn join_clamp(self, other: Self) -> Self {
        if self == other {
            return self;
        }
        match (self, other) {
            (L1Val::Rem { arg, stepped: false }, L1Val::Const(cap))
            | (L1Val::Const(cap), L1Val::Rem { arg, stepped: false })
                if cap > 0 =>
            {
                L1Val::Chunk { arg, cap }
            }
            _ => L1Val::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct L1State {
    regs: [L1Val; 32],
    stack: BTreeMap<i32, L1Val>,
}

impl L1State {
    fn entry() -> Self {
        let mut regs = [L1Val::Unknown; 32];
        regs[0] = L1Val::Const(0);
        for r in 4..=7u8 {
            regs[r as usize] = L1Val::Arg(r);
        }
        regs[29] = L1Val::Stack(0);
        Self {
            regs,
            stack: BTreeMap::new(),
        }
    }

    fn clobber_call(&mut self) {
        for r in 1..32u8 {
            if !is_callee_saved(r) {
                self.regs[r as usize] = L1Val::Unknown;
            }
        }
        self.regs[0] = L1Val::Const(0);
    }

    /// Execute one plain instruction. Returns `false` on any store outside the
    /// local stack frame (fail closed).
    fn step_plain(&mut self, word: u32, proven: &ProvenCartHandles) -> bool {
        let opcode = op(word);
        match opcode {
            0x0f => {
                let d = rt(word) as usize;
                if d != 0 {
                    self.regs[d] = L1Val::Const(u32::from(word as u16) << 16);
                }
            }
            0x09 => {
                let d = rt(word) as usize;
                if d != 0 {
                    let delta = i32::from(imm(word));
                    self.regs[d] = match self.regs[rs(word) as usize] {
                        L1Val::Const(v) => L1Val::Const(v.wrapping_add(delta as u32)),
                        L1Val::Stack(off) => {
                            off.checked_add(delta).map_or(L1Val::Unknown, L1Val::Stack)
                        }
                        other if delta == 0 => other,
                        _ => L1Val::Unknown,
                    };
                }
            }
            0x0d => {
                let d = rt(word) as usize;
                if d != 0 {
                    let mask = u32::from(word as u16);
                    self.regs[d] = match self.regs[rs(word) as usize] {
                        L1Val::Const(v) => L1Val::Const(v | mask),
                        other if mask == 0 => other,
                        _ => L1Val::Unknown,
                    };
                }
            }
            0x0b => {
                // `sltiu rt, rs, imm`
                let d = rt(word) as usize;
                if d != 0 {
                    let rhs = i32::from(imm(word)) as u32;
                    self.regs[d] = match self.regs[rs(word) as usize] {
                        L1Val::Rem { arg, stepped: false } if rhs >= 2 => {
                            L1Val::CmpRemLeCap { arg, cap: rhs - 1 }
                        }
                        _ => L1Val::Unknown,
                    };
                }
            }
            0x00 => {
                let funct = word & 0x3f;
                let d = rd(word) as usize;
                let lhs = self.regs[rs(word) as usize];
                let rhs = self.regs[rt(word) as usize];
                match funct {
                    0x21 | 0x25 | 0x2d if (word >> 6) & 0x1f == 0 => {
                        if d != 0 {
                            self.regs[d] = if rt(word) == 0 {
                                lhs
                            } else if rs(word) == 0 {
                                rhs
                            } else if funct == 0x21 {
                                match (lhs, rhs) {
                                    (
                                        L1Val::Cursor {
                                            arg,
                                            stepped: false,
                                        },
                                        L1Val::Chunk { .. },
                                    )
                                    | (
                                        L1Val::Chunk { .. },
                                        L1Val::Cursor {
                                            arg,
                                            stepped: false,
                                        },
                                    ) => L1Val::Cursor { arg, stepped: true },
                                    _ => L1Val::Unknown,
                                }
                            } else {
                                L1Val::Unknown
                            };
                        }
                    }
                    0x23 if (word >> 6) & 0x1f == 0 => {
                        if d != 0 {
                            self.regs[d] = match (lhs, rhs) {
                                (
                                    L1Val::Rem {
                                        arg,
                                        stepped: false,
                                    },
                                    L1Val::Chunk { arg: chunk_arg, .. },
                                ) if arg == chunk_arg => L1Val::Rem { arg, stepped: true },
                                _ => L1Val::Unknown,
                            };
                        }
                    }
                    0x2b if (word >> 6) & 0x1f == 0 => {
                        // `sltu rd, rs, rt`
                        if d != 0 {
                            self.regs[d] = match (lhs, rhs) {
                                (
                                    L1Val::Rem {
                                        arg,
                                        stepped: false,
                                    },
                                    L1Val::Const(cap),
                                ) if cap > 0 => L1Val::CmpRemLtCap { arg, cap },
                                (
                                    L1Val::Const(cap),
                                    L1Val::Rem {
                                        arg,
                                        stepped: false,
                                    },
                                ) if cap > 0 => L1Val::CmpCapLtRem { arg, cap },
                                _ => L1Val::Unknown,
                            };
                        }
                    }
                    _ => {
                        if let Some(dest) = written_gpr(word) {
                            self.regs[dest as usize] = L1Val::Unknown;
                        }
                    }
                }
            }
            0x23 => {
                // `lw rt, imm(rs)`
                let d = rt(word) as usize;
                if d != 0 {
                    let delta = i32::from(imm(word));
                    self.regs[d] = match self.regs[rs(word) as usize] {
                        L1Val::Stack(base) => base
                            .checked_add(delta)
                            .and_then(|slot| self.stack.get(&slot).copied())
                            .unwrap_or(L1Val::Unknown),
                        L1Val::Const(base) => {
                            let addr = base.wrapping_add(delta as u32);
                            if proven.contains_global_slot(addr) {
                                L1Val::CartHandle
                            } else {
                                L1Val::Unknown
                            }
                        }
                        _ => L1Val::Unknown,
                    };
                }
            }
            0x2b => {
                // `sw rt, imm(rs)` — must target local stack frame only.
                let delta = i32::from(imm(word));
                let val = self.regs[rt(word) as usize];
                match self.regs[rs(word) as usize] {
                    L1Val::Stack(base) => {
                        let Some(slot) = base.checked_add(delta) else {
                            return false;
                        };
                        self.stack.insert(slot, val);
                    }
                    _ => return false,
                }
            }
            0x28 | 0x29 => {
                // `sb`/`sh` — must target local stack frame only (e.g. OSIoMesg header).
                let delta = i32::from(imm(word));
                match self.regs[rs(word) as usize] {
                    L1Val::Stack(base) => {
                        let Some(slot) = base.checked_add(delta) else {
                            return false;
                        };
                        self.stack.remove(&(slot & !3));
                    }
                    _ => return false,
                }
            }
            0x2a | 0x2c | 0x2d | 0x2e | 0x38 | 0x39 | 0x3a | 0x3c | 0x3d | 0x3e | 0x3f => {
                return false;
            }
            _ => {
                if let Some(d) = written_gpr(word) {
                    self.regs[d as usize] = L1Val::Unknown;
                }
            }
        }
        self.regs[0] = L1Val::Const(0);
        true
    }

    fn read_stack_word(&self, mb: L1Val, offset: i32) -> L1Val {
        match mb {
            L1Val::Stack(base) => base
                .checked_add(offset)
                .and_then(|slot| self.stack.get(&slot).copied())
                .unwrap_or(L1Val::Unknown),
            _ => L1Val::Unknown,
        }
    }
}

fn verify_clean_epilogue(window: &[u32], start_rel: usize) -> bool {
    let mut idx = start_rel;
    while idx < window.len() {
        let word = window[idx];
        if is_jr_ra(word) {
            let Some(&delay) = window.get(idx + 1) else {
                return false;
            };
            if !matches!(classify_control(delay), ControlOp::Plain) {
                return false;
            }
            // No stores in delay slot.
            return !matches!(
                op(delay),
                0x28..=0x2e | 0x38..=0x3f
            );
        }
        if !matches!(classify_control(word), ControlOp::Plain) {
            return false;
        }
        // Only register restores / stack adjustments / move return value; no stores.
        if matches!(op(word), 0x28..=0x2e | 0x38..=0x3f) {
            return false;
        }
        idx += 1;
    }
    false
}

/// Verify a level-1 chunked `osEPiStartDma` Cartridge-ROM read wrapper inside
/// `boot_words[entry_idx..window_end]`.
fn verify_chunked_epi_l1_wrapper(
    boot_words: &[u32],
    boot_start: u32,
    entry_idx: usize,
    window_end: usize,
    os_epi_start_dma: u32,
    os_recv_mesg: Option<u32>,
    proven: &ProvenCartHandles,
) -> Option<VerifiedCartReadWrapper> {
    let window = &boot_words[entry_idx..window_end];
    let entry_va = boot_start.wrapping_add((entry_idx as u32).wrapping_mul(4));

    // Find the single `jal osEPiStartDma` inside the function (before the first `jr $ra`).
    let mut fn_end = window.len();
    for (i, &w) in window.iter().enumerate() {
        if is_jr_ra(w) {
            fn_end = (i + 2).min(window.len());
            break;
        }
    }
    let window = &window[..fn_end];

    let mut epi_rel = None;
    for (i, &w) in window.iter().enumerate() {
        let pc = entry_va.wrapping_add((i as u32).wrapping_mul(4));
        if direct_jal_target(w, VirtualAddress::new(pc)) == Some(os_epi_start_dma) {
            if epi_rel.is_some() {
                return None;
            }
            epi_rel = Some(i);
        }
    }
    let epi_rel = epi_rel?;

    // Find the unique backward branch after `epi_rel` that defines the chunk loop.
    let mut back_edge = None;
    for (i, &w) in window.iter().enumerate().skip(epi_rel + 2) {
        if let ControlOp::Branch { .. } = classify_control(w) {
            let offset_words = i32::from(imm(w));
            if offset_words < 0 {
                let target = (i as isize + 1 + offset_words as isize) as usize;
                if target < epi_rel && back_edge.is_none() {
                    back_edge = Some((i, target));
                } else {
                    return None;
                }
            }
        }
    }
    let (back_rel, loop_head) = back_edge?;
    let exit_rel = back_rel + 2;
    if exit_rel >= window.len() || !verify_clean_epilogue(window, exit_rel) {
        return None;
    }

    // Check back-edge instruction is `bne rem_reg, $0, loop_head` or `bne $0, rem_reg, loop_head`.
    let back_word = window[back_rel];
    if op(back_word) != 0x05 {
        return None;
    }
    let rem_reg = if rt(back_word) == 0 && rs(back_word) != 0 {
        rs(back_word)
    } else if rs(back_word) == 0 && rt(back_word) != 0 {
        rt(back_word)
    } else {
        return None;
    };

    // Execute prologue straight-line from `0` to `loop_head`.
    let mut state = L1State::entry();
    let mut idx = 0usize;
    while idx < loop_head {
        let w = window[idx];
        let pc = entry_va.wrapping_add((idx as u32).wrapping_mul(4));
        match classify_control(w) {
            ControlOp::Plain => {
                if !state.step_plain(w, proven) {
                    return None;
                }
                idx += 1;
            }
            ControlOp::Jal { .. } => {
                let target = direct_jal_target(w, VirtualAddress::new(pc))?;
                let &delay = window.get(idx + 1)?;
                if !matches!(classify_control(delay), ControlOp::Plain)
                    || !state.step_plain(delay, proven)
                {
                    return None;
                }
                let allowed_call = if let Some(off) = target.checked_sub(boot_start) {
                    off.is_multiple_of(4)
                        && boot_words
                            .get((off / 4) as usize..)
                            .is_some_and(is_cache_maintenance_leaf)
                } else {
                    false
                } || (is_local_mesg_queue_init_leaf(boot_words, boot_start, target)
                    && matches!(state.regs[4], L1Val::Stack(_)));
                if !allowed_call {
                    return None;
                }
                state.clobber_call();
                idx += 2;
            }
            ControlOp::Branch { .. } => {
                // Allow a zero-length guard `beq rem_reg, $0, exit_rel` right before the loop.
                let offset_words = i32::from(imm(w));
                let target = (idx as isize + 1 + offset_words as isize) as usize;
                let is_zero_guard = op(w) == 0x04
                    && ((rs(w) == rem_reg && rt(w) == 0) || (rt(w) == rem_reg && rs(w) == 0))
                    && target == exit_rel;
                if !is_zero_guard {
                    return None;
                }
                let &delay = window.get(idx + 1)?;
                if !matches!(classify_control(delay), ControlOp::Plain)
                    || !state.step_plain(delay, proven)
                {
                    return None;
                }
                idx += 2;
            }
            _ => return None,
        }
    }

    // At `loop_head`, `rem_reg` must hold an original argument `Arg(size_arg)`.
    let L1Val::Arg(size_arg) = state.regs[rem_reg as usize] else {
        return None;
    };
    state.regs[rem_reg as usize] = L1Val::Rem {
        arg: size_arg,
        stepped: false,
    };
    // Promote any other callee-saved register holding a distinct `Arg(a)` into a `Cursor`.
    let mut cursor_regs = Vec::new();
    for r in 16..=23usize {
        if let L1Val::Arg(arg) = state.regs[r] {
            if arg != size_arg {
                state.regs[r] = L1Val::Cursor {
                    arg,
                    stepped: false,
                };
                cursor_regs.push((r, arg));
            }
        }
    }
    let loop_head_regs = state.regs;

    // Step loop body from `loop_head` through `back_rel`, handling the single
    // `chunk = min(rem, cap)` clamp diamond.
    let mut observed_dma: Option<(u8, u8, u8)> = None;
    let mut idx = loop_head;
    while idx < back_rel {
        let w = window[idx];
        let pc = entry_va.wrapping_add((idx as u32).wrapping_mul(4));
        match classify_control(w) {
            ControlOp::Plain => {
                if !state.step_plain(w, proven) {
                    return None;
                }
                idx += 1;
            }
            ControlOp::Branch { .. } => {
                // Verify forward clamp diamond `chunk = min(rem, cap)`.
                let offset_words = i32::from(imm(w));
                if offset_words <= 0 {
                    return None;
                }
                let merge_rel = (idx as isize + 1 + offset_words as isize) as usize;
                if merge_rel > epi_rel || merge_rel <= idx + 2 {
                    return None;
                }
                let (cmp_val, branch_on_nonzero) = match op(w) {
                    0x05 if rt(w) == 0 => (state.regs[rs(w) as usize], true),
                    0x05 if rs(w) == 0 => (state.regs[rt(w) as usize], true),
                    0x04 if rt(w) == 0 => (state.regs[rs(w) as usize], false),
                    0x04 if rs(w) == 0 => (state.regs[rt(w) as usize], false),
                    _ => return None,
                };
                let (taken_is_rem_small, cap) = match cmp_val {
                    L1Val::CmpRemLeCap { arg, cap } | L1Val::CmpRemLtCap { arg, cap }
                        if arg == size_arg =>
                    {
                        (branch_on_nonzero, cap)
                    }
                    L1Val::CmpCapLtRem { arg, cap } if arg == size_arg => {
                        (!branch_on_nonzero, cap)
                    }
                    _ => return None,
                };
                let &delay = window.get(idx + 1)?;
                if !matches!(classify_control(delay), ControlOp::Plain)
                    || !state.step_plain(delay, proven)
                {
                    return None;
                }
                let taken_state = state.clone();
                let mut fall_state = state;
                for &fw in &window[idx + 2..merge_rel] {
                    if !matches!(classify_control(fw), ControlOp::Plain)
                        || !fall_state.step_plain(fw, proven)
                    {
                        return None;
                    }
                }
                // Check which register holds the clamped chunk: the small-rem side
                // MUST hold `Rem(size_arg, false)` and the large-rem side MUST hold `Const(cap)`.
                let (small_s, large_s) = if taken_is_rem_small {
                    (&taken_state, &fall_state)
                } else {
                    (&fall_state, &taken_state)
                };
                let mut merged = L1State {
                    regs: [L1Val::Unknown; 32],
                    stack: BTreeMap::new(),
                };
                let mut saw_chunk = false;
                for r in 0..32 {
                    if small_s.regs[r] == large_s.regs[r] {
                        merged.regs[r] = small_s.regs[r];
                    } else if matches!(
                        (small_s.regs[r], large_s.regs[r]),
                        (
                            L1Val::Rem {
                                arg,
                                stepped: false
                            },
                            L1Val::Const(c)
                        ) if arg == size_arg && c == cap
                    ) {
                        merged.regs[r] = small_s.regs[r].join_clamp(large_s.regs[r]);
                        saw_chunk = true;
                    } else {
                        merged.regs[r] = L1Val::Unknown;
                    }
                }
                if !saw_chunk {
                    return None;
                }
                for (&k, &v) in &small_s.stack {
                    if large_s.stack.get(&k) == Some(&v) {
                        merged.stack.insert(k, v);
                    }
                }
                state = merged;
                idx = merge_rel;
            }
            ControlOp::Jal { .. } => {
                let target = direct_jal_target(w, VirtualAddress::new(pc))?;
                let &delay = window.get(idx + 1)?;
                if !matches!(classify_control(delay), ControlOp::Plain)
                    || !state.step_plain(delay, proven)
                {
                    return None;
                }
                if target == os_epi_start_dma {
                    if observed_dma.is_some() {
                        return None;
                    }
                    // Verify handle == CartHandle, direction == 0 (OS_READ), and OSIoMesg fields.
                    let handle_ok = match state.regs[4] {
                        L1Val::CartHandle => true,
                        L1Val::Const(va) => proven.contains_direct_handle(va),
                        _ => false,
                    };
                    if !handle_ok || state.regs[6] != L1Val::Const(0) {
                        return None;
                    }
                    let mb = state.regs[5];
                    let L1Val::Cursor {
                        arg: dram_arg,
                        stepped: false,
                    } = state.read_stack_word(mb, 0x08)
                    else {
                        return None;
                    };
                    let L1Val::Cursor {
                        arg: dev_arg,
                        stepped: false,
                    } = state.read_stack_word(mb, 0x0c)
                    else {
                        return None;
                    };
                    let L1Val::Chunk { arg: chunk_arg, .. } = state.read_stack_word(mb, 0x10)
                    else {
                        return None;
                    };
                    if chunk_arg != size_arg || dram_arg == dev_arg {
                        return None;
                    }
                    observed_dma = Some((dram_arg, dev_arg, size_arg));
                    state.clobber_call();
                } else if Some(target) == os_recv_mesg {
                    // Blocking receive (`$a2 == 1`).
                    if state.regs[6] != L1Val::Const(1) {
                        return None;
                    }
                    state.clobber_call();
                } else if let Some(off) = target.checked_sub(boot_start) {
                    if !off.is_multiple_of(4)
                        || !boot_words
                            .get((off / 4) as usize..)
                            .is_some_and(is_cache_maintenance_leaf)
                    {
                        return None;
                    }
                    state.clobber_call();
                } else {
                    return None;
                }
                idx += 2;
            }
            _ => return None,
        }
    }

    let (dram_arg, dev_arg, size_arg) = observed_dma?;
    // Step the back-edge delay slot.
    let &back_delay = window.get(back_rel + 1)?;
    if !matches!(classify_control(back_delay), ControlOp::Plain)
        || !state.step_plain(back_delay, proven)
    {
        return None;
    }

    // Verify exact loop-carried induction: `rem` decreased by `Chunk` once,
    // both `dram` and `dev` cursors increased by `Chunk` once, and `$sp` stayed fixed.
    if state.regs[rem_reg as usize]
        != (L1Val::Rem {
            arg: size_arg,
            stepped: true,
        })
    {
        return None;
    }
    if state.regs[29] != loop_head_regs[29] {
        return None;
    }
    let mut dram_stepped = false;
    let mut dev_stepped = false;
    for &(reg_idx, arg) in &cursor_regs {
        if arg == dram_arg {
            if state.regs[reg_idx]
                != (L1Val::Cursor {
                    arg: dram_arg,
                    stepped: true,
                })
            {
                return None;
            }
            dram_stepped = true;
        } else if arg == dev_arg {
            if state.regs[reg_idx]
                != (L1Val::Cursor {
                    arg: dev_arg,
                    stepped: true,
                })
            {
                return None;
            }
            dev_stepped = true;
        }
    }
    if !dram_stepped || !dev_stepped {
        return None;
    }

    Some(VerifiedCartReadWrapper {
        entry_va,
        dram_register: dram_arg,
        device_register: dev_arg,
        size_register: size_arg,
        size_is_end: false,
    })
}

/// Symbolic value lattice for verifying a level-2 `size_is_end` wrapper
/// (`total_len = end_arg - start_arg`) calling a verified level-1 cart-read
/// wrapper in fixed `STEP` chunks plus remainder tail (or directly once).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum L2Val {
    Unknown,
    Const(u32),
    Stack(i32),
    Arg(u8),
    TotalLen { start_arg: u8, end_arg: u8 },
    Offset { stepped: bool },
    OffsetPlusStep { step: u32 },
    ArgPlusOffset { arg: u8, stepped: bool },
    RemTail { start_arg: u8, end_arg: u8 },
    CmpStepLtTotal { step: u32, start_arg: u8, end_arg: u8 },
    CmpNextLtTotal { step: u32, start_arg: u8, end_arg: u8 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct L2State {
    regs: [L2Val; 32],
}

impl L2State {
    fn entry() -> Self {
        let mut regs = [L2Val::Unknown; 32];
        regs[0] = L2Val::Const(0);
        for r in 4..=7u8 {
            regs[r as usize] = L2Val::Arg(r);
        }
        regs[29] = L2Val::Stack(0);
        Self { regs }
    }

    fn clobber_call(&mut self) {
        for r in 1..32u8 {
            if !is_callee_saved(r) {
                self.regs[r as usize] = L2Val::Unknown;
            }
        }
        self.regs[0] = L2Val::Const(0);
    }

    fn step_plain(&mut self, word: u32) -> bool {
        let opcode = op(word);
        match opcode {
            0x09 => {
                let d = rt(word) as usize;
                let delta = i32::from(imm(word));
                if d != 0 {
                    let src = self.regs[rs(word) as usize];
                    self.regs[d] = match src {
                        L2Val::Const(v) => L2Val::Const(v.wrapping_add(delta as u32)),
                        L2Val::Stack(off) => {
                            off.checked_add(delta).map_or(L2Val::Unknown, L2Val::Stack)
                        }
                        L2Val::Offset { stepped: false } if delta > 0 => {
                            if rs(word) == rt(word) {
                                // `addiu offset, offset, STEP`
                                L2Val::Offset { stepped: true }
                            } else {
                                L2Val::OffsetPlusStep { step: delta as u32 }
                            }
                        }
                        L2Val::Offset { stepped: true } if delta > 0 && rs(word) != rt(word) => {
                            L2Val::OffsetPlusStep { step: delta as u32 }
                        }
                        other if delta == 0 => other,
                        _ => L2Val::Unknown,
                    };
                }
            }
            0x0f => {
                let d = rt(word) as usize;
                if d != 0 {
                    self.regs[d] = L2Val::Const(u32::from(word as u16) << 16);
                }
            }
            0x0d => {
                let d = rt(word) as usize;
                if d != 0 {
                    let mask = u32::from(word as u16);
                    self.regs[d] = match self.regs[rs(word) as usize] {
                        L2Val::Const(v) => L2Val::Const(v | mask),
                        other if mask == 0 => other,
                        _ => L2Val::Unknown,
                    };
                }
            }
            0x00 => {
                let funct = word & 0x3f;
                let d = rd(word) as usize;
                let lhs = self.regs[rs(word) as usize];
                let rhs = self.regs[rt(word) as usize];
                match funct {
                    0x21 | 0x25 | 0x2d if (word >> 6) & 0x1f == 0 => {
                        if d != 0 {
                            self.regs[d] = if rt(word) == 0 {
                                lhs
                            } else if rs(word) == 0 {
                                rhs
                            } else if funct == 0x21 {
                                match (lhs, rhs) {
                                    (L2Val::Arg(arg), L2Val::Offset { stepped })
                                    | (L2Val::Offset { stepped }, L2Val::Arg(arg)) => {
                                        L2Val::ArgPlusOffset { arg, stepped }
                                    }
                                    _ => L2Val::Unknown,
                                }
                            } else {
                                L2Val::Unknown
                            };
                        }
                    }
                    0x23 if (word >> 6) & 0x1f == 0 => {
                        if d != 0 {
                            self.regs[d] = match (lhs, rhs) {
                                (L2Val::Arg(end_arg), L2Val::Arg(start_arg))
                                    if end_arg != start_arg =>
                                {
                                    L2Val::TotalLen { start_arg, end_arg }
                                }
                                (
                                    L2Val::TotalLen { start_arg, end_arg },
                                    L2Val::Offset { .. },
                                ) => L2Val::RemTail { start_arg, end_arg },
                                _ => L2Val::Unknown,
                            };
                        }
                    }
                    0x2b if (word >> 6) & 0x1f == 0 => {
                        if d != 0 {
                            self.regs[d] = match (lhs, rhs) {
                                (
                                    L2Val::Const(step),
                                    L2Val::TotalLen { start_arg, end_arg },
                                ) if step > 0 => L2Val::CmpStepLtTotal {
                                    step,
                                    start_arg,
                                    end_arg,
                                },
                                (
                                    L2Val::OffsetPlusStep { step },
                                    L2Val::TotalLen { start_arg, end_arg },
                                ) if step > 0 => L2Val::CmpNextLtTotal {
                                    step,
                                    start_arg,
                                    end_arg,
                                },
                                _ => L2Val::Unknown,
                            };
                        }
                    }
                    _ => {
                        if let Some(dest) = written_gpr(word) {
                            self.regs[dest as usize] = L2Val::Unknown;
                        }
                    }
                }
            }
            0x2b => {
                // Only local stack frame saves allowed.
                if !matches!(self.regs[rs(word) as usize], L2Val::Stack(_)) {
                    return false;
                }
            }
            0x28 | 0x29 | 0x2a | 0x2c | 0x2d | 0x2e | 0x38..=0x3f => return false,
            _ => {
                if let Some(d) = written_gpr(word) {
                    self.regs[d as usize] = L2Val::Unknown;
                }
            }
        }
        self.regs[0] = L2Val::Const(0);
        true
    }
}

/// Verify a level-2 `size_is_end` chunked (or direct) wrapper over a verified
/// level-1 cart-read wrapper `l1`.
fn verify_l2_size_is_end_wrapper(
    boot_words: &[u32],
    boot_start: u32,
    entry_idx: usize,
    window_end: usize,
    l1: VerifiedCartReadWrapper,
) -> Option<VerifiedCartReadWrapper> {
    if l1.size_is_end {
        return None;
    }
    let window = &boot_words[entry_idx..window_end];
    let entry_va = boot_start.wrapping_add((entry_idx as u32).wrapping_mul(4));

    let mut fn_end = window.len();
    for (i, &w) in window.iter().enumerate() {
        if is_jr_ra(w) {
            fn_end = (i + 2).min(window.len());
            break;
        }
    }
    let window = &window[..fn_end];

    let mut l1_calls = Vec::new();
    for (i, &w) in window.iter().enumerate() {
        let pc = entry_va.wrapping_add((i as u32).wrapping_mul(4));
        if direct_jal_target(w, VirtualAddress::new(pc)) == Some(l1.entry_va) {
            l1_calls.push(i);
        }
    }

    // Pattern: fixed-step chunked loop (`l1_calls[0]`) + remainder tail (`l1_calls[1]`).
    if l1_calls.len() != 2 {
        return None;
    }
    let (loop_call, tail_call) = (l1_calls[0], l1_calls[1]);

    // Step prologue up to the loop-entry guard `beq cmp, $0, tail_guard`.
    let mut state = L2State::entry();
    let mut idx = 0usize;
    let mut loop_guard = None;
    while idx < loop_call {
        let w = window[idx];
        let pc = entry_va.wrapping_add((idx as u32).wrapping_mul(4));
        match classify_control(w) {
            ControlOp::Plain => {
                if !state.step_plain(w) {
                    return None;
                }
                idx += 1;
            }
            ControlOp::Jal { .. } => {
                let target = direct_jal_target(w, VirtualAddress::new(pc))?;
                let &delay = window.get(idx + 1)?;
                if !matches!(classify_control(delay), ControlOp::Plain) || !state.step_plain(delay) {
                    return None;
                }
                let off = target.checked_sub(boot_start)?;
                if !off.is_multiple_of(4)
                    || !boot_words
                        .get((off / 4) as usize..)
                        .is_some_and(is_cache_maintenance_leaf)
                {
                    return None;
                }
                state.clobber_call();
                idx += 2;
            }
            ControlOp::Branch { .. } => {
                // Must be `beq cmp_reg, $0, tail_guard` where `cmp_reg` is `CmpStepLtTotal`.
                let offset_words = i32::from(imm(w));
                if op(w) != 0x04 {
                    return None;
                }
                let cmp_reg = if rt(w) == 0 && rs(w) != 0 {
                    rs(w)
                } else if rs(w) == 0 && rt(w) != 0 {
                    rt(w)
                } else {
                    return None;
                };
                let L2Val::CmpStepLtTotal {
                    step,
                    start_arg,
                    end_arg,
                } = state.regs[cmp_reg as usize]
                else {
                    return None;
                };
                let tail_guard = usize::try_from(idx as isize + 1 + offset_words as isize).ok()?;
                if !(loop_call < tail_guard && tail_guard < tail_call) {
                    return None;
                }
                let &delay = window.get(idx + 1)?;
                if !matches!(classify_control(delay), ControlOp::Plain) || !state.step_plain(delay) {
                    return None;
                }
                loop_guard = Some((idx + 2, tail_guard, step, start_arg, end_arg));
                break;
            }
            _ => return None,
        }
    }
    let (loop_entry, tail_guard, step, start_arg, end_arg) = loop_guard?;

    // Find the single callee-saved register initialized to `Const(0)` (`offset`).
    let mut offset_reg = None;
    for r in 16..=23usize {
        if state.regs[r] == L2Val::Const(0) {
            if offset_reg.is_some() {
                return None;
            }
            offset_reg = Some(r as u8);
            state.regs[r] = L2Val::Offset { stepped: false };
        }
    }
    let offset_reg = offset_reg?;
    let pre_loop_state = state.clone();

    // Step loop body from `loop_entry` up to `tail_guard` (ending at back-edge `bne`).
    let mut loop_call_dram_arg = None;
    let mut back_edge_ok = false;
    let mut idx = loop_entry;
    while idx < tail_guard {
        let w = window[idx];
        let pc = entry_va.wrapping_add((idx as u32).wrapping_mul(4));
        match classify_control(w) {
            ControlOp::Plain => {
                // Verify `addiu offset_reg, offset_reg, STEP` uses exact `step`.
                if op(w) == 0x09
                    && rs(w) == offset_reg
                    && rt(w) == offset_reg
                    && i32::from(imm(w)) != step as i32
                {
                    return None;
                }
                if !state.step_plain(w) {
                    return None;
                }
                idx += 1;
            }
            ControlOp::Jal { .. } => {
                if idx != loop_call {
                    return None;
                }
                let target = direct_jal_target(w, VirtualAddress::new(pc))?;
                if target != l1.entry_va {
                    return None;
                }
                let &delay = window.get(idx + 1)?;
                if !matches!(classify_control(delay), ControlOp::Plain) || !state.step_plain(delay) {
                    return None;
                }
                let L2Val::ArgPlusOffset {
                    arg: dev_arg,
                    stepped: false,
                } = state.regs[l1.device_register as usize]
                else {
                    return None;
                };
                let L2Val::ArgPlusOffset {
                    arg: dram_arg,
                    stepped: false,
                } = state.regs[l1.dram_register as usize]
                else {
                    return None;
                };
                if dev_arg != start_arg
                    || dram_arg == start_arg
                    || dram_arg == end_arg
                    || state.regs[l1.size_register as usize] != L2Val::Const(step)
                {
                    return None;
                }
                loop_call_dram_arg = Some(dram_arg);
                state.clobber_call();
                idx += 2;
            }
            ControlOp::Branch { .. } => {
                // Must be the loop back-edge right before `tail_guard`.
                let offset_words = i32::from(imm(w));
                if idx + 2 != tail_guard || op(w) != 0x05 {
                    return None;
                }
                let cmp_reg = if rt(w) == 0 && rs(w) != 0 {
                    rs(w)
                } else if rs(w) == 0 && rt(w) != 0 {
                    rt(w)
                } else {
                    return None;
                };
                if state.regs[cmp_reg as usize]
                    != (L2Val::CmpNextLtTotal {
                        step,
                        start_arg,
                        end_arg,
                    })
                {
                    return None;
                }
                if state.regs[offset_reg as usize] != (L2Val::Offset { stepped: true }) {
                    return None;
                }
                let back_target = usize::try_from(idx as isize + 1 + offset_words as isize).ok()?;
                if !(loop_entry <= back_target && back_target <= loop_call) {
                    return None;
                }
                let &delay = window.get(idx + 1)?;
                if !matches!(classify_control(delay), ControlOp::Plain) || !state.step_plain(delay) {
                    return None;
                }
                // Check that any skipped instructions in `[loop_entry..back_target)`
                // were reproduced identically in the back-edge delay slot (compiler
                // loop rotation, e.g. `addu $a0, $s2, $s0`).
                if back_target > loop_entry {
                    if back_target != loop_entry + 1 || window[loop_entry] != delay {
                        return None;
                    }
                }
                back_edge_ok = true;
                idx += 2;
            }
            _ => return None,
        }
    }
    let dram_arg = loop_call_dram_arg?;
    if !back_edge_ok {
        return None;
    }

    // Verify tail section from `tail_guard` to epilogue: `beq offset_reg, total_reg, done`,
    // then `jal l1(start + offset, dram + offset, total - offset)`, then clean epilogue.
    let mut tail_state = pre_loop_state;
    let guard_word = window[tail_guard];
    let ControlOp::Branch { .. } = classify_control(guard_word) else {
        return None;
    };
    let tail_skip_off = i32::from(imm(guard_word));
    if op(guard_word) != 0x04 {
        return None;
    }
    let (g_rs, g_rt) = (
        tail_state.regs[rs(guard_word) as usize],
        tail_state.regs[rt(guard_word) as usize],
    );
    let total_val = L2Val::TotalLen { start_arg, end_arg };
    let offset_val = L2Val::Offset { stepped: false };
    if !((g_rs == offset_val && g_rt == total_val) || (g_rs == total_val && g_rt == offset_val)) {
        return None;
    }
    let done_rel = usize::try_from(tail_guard as isize + 1 + tail_skip_off as isize).ok()?;
    if done_rel <= tail_call + 1 || done_rel >= window.len() {
        return None;
    }
    let &guard_delay = window.get(tail_guard + 1)?;
    if !matches!(classify_control(guard_delay), ControlOp::Plain)
        || !tail_state.step_plain(guard_delay)
    {
        return None;
    }

    let mut idx = tail_guard + 2;
    let mut tail_call_ok = false;
    while idx < done_rel {
        let w = window[idx];
        let pc = entry_va.wrapping_add((idx as u32).wrapping_mul(4));
        match classify_control(w) {
            ControlOp::Plain => {
                if !tail_state.step_plain(w) {
                    return None;
                }
                idx += 1;
            }
            ControlOp::Jal { .. } => {
                if idx != tail_call {
                    return None;
                }
                let target = direct_jal_target(w, VirtualAddress::new(pc))?;
                if target != l1.entry_va {
                    return None;
                }
                let &delay = window.get(idx + 1)?;
                if !matches!(classify_control(delay), ControlOp::Plain)
                    || !tail_state.step_plain(delay)
                {
                    return None;
                }
                if tail_state.regs[l1.device_register as usize]
                    != (L2Val::ArgPlusOffset {
                        arg: start_arg,
                        stepped: false,
                    })
                    || tail_state.regs[l1.dram_register as usize]
                        != (L2Val::ArgPlusOffset {
                            arg: dram_arg,
                            stepped: false,
                        })
                    || tail_state.regs[l1.size_register as usize]
                        != (L2Val::RemTail { start_arg, end_arg })
                {
                    return None;
                }
                tail_call_ok = true;
                tail_state.clobber_call();
                idx += 2;
            }
            _ => return None,
        }
    }
    if !tail_call_ok || !verify_clean_epilogue(window, done_rel) {
        return None;
    }

    Some(VerifiedCartReadWrapper {
        entry_va,
        dram_register: dram_arg,
        device_register: start_arg,
        size_register: end_arg,
        size_is_end: true,
    })
}

fn discover_boot_cart_read_wrappers(
    boot_words: &[u32],
    boot_start: u32,
    extra_boot_callees: &BTreeSet<u32>,
) -> Vec<VerifiedCartReadWrapper> {
    let boot_end = boot_start.saturating_add((boot_words.len() as u32).saturating_mul(4));
    let os_recv = discover_recv_mesg_host_binding(boot_words, boot_start)
        .ok()
        .flatten()
        .map(|b| b.vram)
        .filter(|&va| boot_start <= va && va < boot_end)
        .map(VirtualAddress::new);
    let os_start_thread = discover_start_thread_host_binding(boot_words, boot_start)
        .ok()
        .flatten()
        .map(|b| b.vram)
        .filter(|&va| boot_start <= va && va < boot_end)
        .map(VirtualAddress::new);

    let mut wrappers = BTreeMap::<u32, VerifiedCartReadWrapper>::new();

    if let Ok(Some(pi)) = discover_pi_start_dma_host_binding(boot_words, boot_start) {
        if boot_start <= pi.vram && pi.vram < boot_end {
            for w in infer_pi_start_dma_wrappers_with_context(
                boot_words,
                boot_start,
                VirtualAddress::new(pi.vram),
                DmaWrapperContext {
                    os_recv_mesg: os_recv,
                    os_start_thread,
                },
            ) {
                wrappers.insert(
                    w.entry_va,
                    VerifiedCartReadWrapper {
                        entry_va: w.entry_va,
                        dram_register: w.dram_register,
                        device_register: w.device_register,
                        size_register: w.size_register,
                        size_is_end: w.size_is_end,
                    },
                );
            }
        }
    }

    if let (Ok(Some(epi)), Ok(Some(cart_init))) = (
        discover_epi_start_dma_host_binding(boot_words, boot_start),
        discover_cart_rom_init_binding(boot_words, boot_start),
    ) {
        if boot_start <= epi.vram
            && epi.vram < boot_end
            && boot_start <= cart_init.vram
            && cart_init.vram < boot_end
        {
            let mut cart_init_calls = Vec::new();
            let mut epi_call_indices = Vec::new();
            let mut candidate_entries: BTreeSet<u32> = extra_boot_callees
                .iter()
                .copied()
                .filter(|&va| {
                    va.checked_sub(boot_start)
                        .is_some_and(|off| off.is_multiple_of(4) && (off as usize) / 4 < boot_words.len())
                })
                .collect();
            for (idx, &word) in boot_words.iter().enumerate() {
                let pc = boot_start.wrapping_add((idx as u32).wrapping_mul(4));
                if let Some(target) = direct_jal_target(word, VirtualAddress::new(pc)) {
                    if target == cart_init.vram {
                        cart_init_calls.push(pc);
                    } else if target == epi.vram {
                        epi_call_indices.push(idx);
                    } else if let Some(off) = target.checked_sub(boot_start) {
                        if off.is_multiple_of(4) && (off as usize) / 4 < boot_words.len() {
                            candidate_entries.insert(target);
                        }
                    }
                }
            }
            let proven_handles =
                discover_proven_cart_handles(boot_words, boot_start, &cart_init_calls, &cart_init);
            let (_, epi_wrappers) = infer_epi_start_dma_wrappers(
                boot_words,
                boot_start,
                VirtualAddress::new(epi.vram),
                os_recv,
                &proven_handles,
            );
            for w in epi_wrappers {
                wrappers.insert(
                    w.entry_va,
                    VerifiedCartReadWrapper {
                        entry_va: w.entry_va,
                        dram_register: w.dram_register,
                        device_register: w.device_register,
                        size_register: w.size_register,
                        size_is_end: false,
                    },
                );
            }

            // Also check chunked `osEPiStartDma` L1 wrappers.
            let mut examined = 0usize;
            for &entry_va in &candidate_entries {
                if wrappers.contains_key(&entry_va) {
                    continue;
                }
                let entry_idx = (entry_va.wrapping_sub(boot_start) / 4) as usize;
                let window_end = (entry_idx + MAX_CHUNKED_L1_WORDS).min(boot_words.len());
                let has_epi = epi_call_indices
                    .binary_search(&entry_idx)
                    .map_or_else(|pos| epi_call_indices.get(pos).copied(), Some)
                    .is_some_and(|i| i < window_end);
                if !has_epi {
                    continue;
                }
                if examined >= MAX_WRAPPER_CANDIDATES {
                    break;
                }
                examined += 1;
                if let Some(w) = verify_chunked_epi_l1_wrapper(
                    boot_words,
                    boot_start,
                    entry_idx,
                    window_end,
                    epi.vram,
                    os_recv.map(VirtualAddress::get),
                    &proven_handles,
                ) {
                    wrappers.insert(w.entry_va, w);
                }
            }
        }
    }

    // Level-2 `size_is_end` chunked wrappers over any verified level-1 cart-read wrapper.
    let l1_list: Vec<VerifiedCartReadWrapper> = wrappers
        .values()
        .copied()
        .filter(|w| !w.size_is_end)
        .collect();
    if !l1_list.is_empty() {
        let mut l2_call_indices: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
        let mut l2_entries: BTreeSet<u32> = extra_boot_callees
            .iter()
            .copied()
            .filter(|&va| {
                va.checked_sub(boot_start)
                    .is_some_and(|off| off.is_multiple_of(4) && (off as usize) / 4 < boot_words.len())
            })
            .collect();
        for (idx, &word) in boot_words.iter().enumerate() {
            let pc = boot_start.wrapping_add((idx as u32).wrapping_mul(4));
            if let Some(target) = direct_jal_target(word, VirtualAddress::new(pc)) {
                if l1_list.iter().any(|l1| l1.entry_va == target) {
                    l2_call_indices.entry(target).or_default().push(idx);
                } else if let Some(off) = target.checked_sub(boot_start) {
                    if off.is_multiple_of(4) && (off as usize) / 4 < boot_words.len() {
                        l2_entries.insert(target);
                    }
                }
            }
        }
        // Also scan function starts right after `jr $ra; <delay>` in case an L2
        // wrapper is called only from captured banks rather than from `boot`.
        for (idx, &word) in boot_words.iter().enumerate() {
            if is_jr_ra(word) && idx + 2 < boot_words.len() {
                let mut next = idx + 2;
                while next < boot_words.len() && boot_words[next] == 0 {
                    next += 1;
                }
                if next < boot_words.len() {
                    l2_entries.insert(boot_start.wrapping_add((next as u32).wrapping_mul(4)));
                }
            }
        }

        for l1 in l1_list {
            let Some(calls) = l2_call_indices.get(&l1.entry_va) else {
                continue;
            };
            let mut examined = 0usize;
            for &entry_va in &l2_entries {
                if wrappers.contains_key(&entry_va) || entry_va == l1.entry_va {
                    continue;
                }
                let entry_idx = (entry_va.wrapping_sub(boot_start) / 4) as usize;
                let window_end = (entry_idx + MAX_CHUNKED_L2_WORDS).min(boot_words.len());
                let has_l1 = calls
                    .binary_search(&entry_idx)
                    .map_or_else(|pos| calls.get(pos).copied(), Some)
                    .is_some_and(|i| i < window_end);
                if !has_l1 {
                    continue;
                }
                if examined >= MAX_WRAPPER_CANDIDATES {
                    break;
                }
                examined += 1;
                if let Some(w) = verify_l2_size_is_end_wrapper(
                    boot_words,
                    boot_start,
                    entry_idx,
                    window_end,
                    l1,
                ) {
                    wrappers.insert(w.entry_va, w);
                }
            }
        }
    }

    wrappers.into_values().collect()
}

/// Evaluate constant GPR arguments at a `jal` call site `call_idx` inside
/// `caller_words`, walking backward across straight-line plain instructions plus
/// a single unconditionally-dominating predecessor branch delay slot when present.
fn slice_constant_call_args(
    caller_words: &[u32],
    call_idx: usize,
) -> Option<[Option<u32>; 32]> {
    let &delay = caller_words.get(call_idx + 1)?;
    if !matches!(classify_control(delay), ControlOp::Plain) {
        return None;
    }

    // Walk backward across contiguous plain instructions in the current block.
    // Stop before any control instruction AND before its delay slot.
    let mut blk_start = call_idx;
    let min_start = call_idx.saturating_sub(MAX_CALLER_SLICE_WORDS);
    while blk_start > min_start {
        let prev = blk_start - 1;
        if !matches!(classify_control(caller_words[prev]), ControlOp::Plain) {
            break;
        }
        if prev > 0 && !matches!(classify_control(caller_words[prev - 1]), ControlOp::Plain) {
            // `prev` is the delay slot of `prev - 1`; do not absorb it blindly.
            break;
        }
        blk_start = prev;
    }

    // Check for a single unconditionally-dominating predecessor branch delay slot:
    // Case 1: `blk_start` is the fallthrough immediately after a non-likely branch.
    // Case 2: `blk_start` is immediately preceded by an unconditional jump/return
    //         (so fallthrough is impossible) and targeted by a unique local branch
    //         in `caller_words`.
    let mut prefix_delay: Option<u32> = None;
    if blk_start >= 2 {
        match classify_control(caller_words[blk_start - 2]) {
            ControlOp::Branch { .. } | ControlOp::UntakenBranch { likely: false, .. } => {
                let d = caller_words[blk_start - 1];
                if matches!(classify_control(d), ControlOp::Plain) {
                    prefix_delay = Some(d);
                }
            }
            ControlOp::J { .. } | ControlOp::Jr { .. } | ControlOp::UnconditionalBranch { .. } => {
                // Fallthrough into `blk_start` is impossible; look for a unique branch
                // targeting `blk_start` across `caller_words`.
                let mut targeting_branch: Option<usize> = None;
                let mut multiple = false;
                for (i, &w) in caller_words.iter().enumerate() {
                    match classify_control(w) {
                        ControlOp::Branch { .. }
                        | ControlOp::BranchLikely { .. }
                        | ControlOp::UnconditionalBranch { .. } => {
                            let offset_words = i32::from(imm(w));
                            if (i as isize + 1 + offset_words as isize) == blk_start as isize {
                                if targeting_branch.is_some() {
                                    multiple = true;
                                    break;
                                }
                                targeting_branch = Some(i);
                            }
                        }
                        _ => {}
                    }
                }
                if !multiple {
                    if let Some(b_idx) = targeting_branch {
                        if let Some(&d) = caller_words.get(b_idx + 1) {
                            if matches!(classify_control(d), ControlOp::Plain) {
                                prefix_delay = Some(d);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let mut regs = [None; 32];
    regs[0] = Some(0u32);
    let step = |regs: &mut [Option<u32>; 32], w: u32| {
        match op(w) {
            0x0f => {
                let d = rt(w) as usize;
                if d != 0 {
                    regs[d] = Some(u32::from(w as u16) << 16);
                }
            }
            0x09 | 0x19 => {
                let d = rt(w) as usize;
                if d != 0 {
                    regs[d] = regs[rs(w) as usize].map(|v| v.wrapping_add(i32::from(imm(w)) as u32));
                }
            }
            0x0d => {
                let d = rt(w) as usize;
                if d != 0 {
                    regs[d] = regs[rs(w) as usize].map(|v| v | u32::from(w as u16));
                }
            }
            0x00 if matches!(w & 0x7ff, 0x21 | 0x25 | 0x2d) => {
                let d = rd(w) as usize;
                if d != 0 {
                    regs[d] = if rt(w) == 0 {
                        regs[rs(w) as usize]
                    } else if rs(w) == 0 {
                        regs[rt(w) as usize]
                    } else {
                        None
                    };
                }
            }
            _ => {
                if let Some(d) = written_gpr(w) {
                    regs[d as usize] = None;
                }
            }
        }
        regs[0] = Some(0);
    };

    if let Some(d) = prefix_delay {
        step(&mut regs, d);
    }
    for &w in &caller_words[blk_start..call_idx] {
        step(&mut regs, w);
    }
    step(&mut regs, delay);
    Some(regs)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct CandidateOverlayKey {
    va_start: u32,
    va_end: u32,
    rom_start: u32,
    rom_end: u32,
}

fn target_is_delay_slot(start: u32, bytes: &[u8], target_pc: u32) -> bool {
    let Some(offset) = target_pc.checked_sub(start) else {
        return false;
    };
    if offset < 4 || !offset.is_multiple_of(4) {
        return false;
    }
    let prev_off = (offset - 4) as usize;
    let Some(prev_bytes) = bytes.get(prev_off..prev_off + 4) else {
        return false;
    };
    let prev_word = u32::from_be_bytes([
        prev_bytes[0],
        prev_bytes[1],
        prev_bytes[2],
        prev_bytes[3],
    ]);
    decode(prev_word).has_delay_slot()
}

/// Discover and admit constant PI-DMA overlays loaded by captured callers through
/// CFG-verified `boot` cartridge-ROM read wrappers.
pub fn admit_captured_pi_dma_overlays_v1(
    rom: &NormalizedRom,
    facts: &mut FactDb,
    boot_start: u32,
    boot: &[u8],
    captures: &[BootCaptureBankV1],
) -> Result<Vec<EvaluatedOverlayV1>, String> {
    if captures.is_empty() || boot.is_empty() || !boot.len().is_multiple_of(4) {
        return Ok(vec![]);
    }
    let Some(boot_end) = boot_start.checked_add(u32::try_from(boot.len()).unwrap_or(u32::MAX))
    else {
        return Ok(vec![]);
    };
    let Some(boot_phys) = direct_mapped_physical_span(boot_start, boot_end) else {
        return Ok(vec![]);
    };
    let boot_proven = facts.proven_bank_images().into_iter().any(|b| {
        matches!(
            b.backing,
            BankBackingV1::RomAffine {
                rom_space: RomAddressSpace::Physical,
                ..
            }
        ) && b.bank == "boot"
            && b.va_start == boot_start
            && b.va_end >= boot_end
    });
    if !boot_proven {
        return Ok(vec![]);
    }
    let Ok(rom_len) = u32::try_from(rom.bytes.len()) else {
        return Ok(vec![]);
    };

    let mut extra_boot_callees = BTreeSet::new();
    for cap in captures {
        if !cap.va_start.is_multiple_of(4) || !cap.bytes.len().is_multiple_of(4) {
            continue;
        }
        for (idx, chunk) in cap.bytes.chunks_exact(4).enumerate() {
            let word = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            let pc = cap.va_start.wrapping_add((idx as u32).wrapping_mul(4));
            if let Some(target) = direct_jal_target(word, VirtualAddress::new(pc)) {
                if boot_start <= target && target < boot_end {
                    extra_boot_callees.insert(target);
                }
            }
        }
    }

    let boot_words: Vec<u32> = boot
        .chunks_exact(4)
        .map(|c| u32::from_be_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    let wrappers = discover_boot_cart_read_wrappers(&boot_words, boot_start, &extra_boot_callees);
    if wrappers.is_empty() {
        return Ok(vec![]);
    }
    let wrappers_by_va: BTreeMap<u32, VerifiedCartReadWrapper> =
        wrappers.into_iter().map(|w| (w.entry_va, w)).collect();

    // Physical spans occupied by `boot` and all captured banks.
    let mut occupied_phys = vec![(boot_phys.start, boot_phys.end)];
    for cap in captures {
        let Some(len) = cap.va_end.checked_sub(cap.va_start) else {
            return Ok(vec![]);
        };
        let Some(end) = cap.physical_start.checked_add(len) else {
            return Ok(vec![]);
        };
        occupied_phys.push((cap.physical_start, end));
    }

    let va_covered_by_existing = |va: u32| -> bool {
        (boot_start <= va && va < boot_end)
            || captures.iter().any(|c| c.va_start <= va && va < c.va_end)
    };

    let mut admitted_stages: Vec<EvaluatedOverlayV1> = Vec::new();
    let mut claimed_slots: Vec<(u32, u32)> = Vec::new();
    let mut seen_banks = BTreeSet::new();

    for caller in captures {
        if !caller.va_start.is_multiple_of(4) || !caller.bytes.len().is_multiple_of(4) {
            continue;
        }
        let closure =
            build_cfg_value_set_closed(&caller.bank, &caller.bytes, caller.va_start, &caller.seed_roots);

        // Collect unresolved external direct `Call` targets from this caller's CFG.
        let mut unresolved_calls = BTreeSet::new();
        for block in &closure.cfg.blocks {
            if let BlockTerminator::Call { target, .. } = block.terminator {
                if target.is_multiple_of(4)
                    && !va_covered_by_existing(target)
                    && direct_mapped_physical_span(target, target.saturating_add(4))
                        .is_some_and(|s| s.end <= RDRAM_WINDOW_BYTES)
                {
                    unresolved_calls.insert(target);
                }
            }
        }
        if unresolved_calls.is_empty() {
            continue;
        }

        let caller_words: Vec<u32> = caller
            .bytes
            .chunks_exact(4)
            .map(|c| u32::from_be_bytes([c[0], c[1], c[2], c[3]]))
            .collect();

        let mut all_const_loads = Vec::<(u32, u32, u32)>::new(); // (phys_start, phys_end, va_start)
        let mut eligible = BTreeSet::<CandidateOverlayKey>::new();

        for (idx, &word) in caller_words.iter().enumerate() {
            let pc = caller.va_start.wrapping_add((idx as u32).wrapping_mul(4));
            let Some(target) = direct_jal_target(word, VirtualAddress::new(pc)) else {
                continue;
            };
            let Some(&wrapper) = wrappers_by_va.get(&target) else {
                continue;
            };
            let Some(args) = slice_constant_call_args(&caller_words, idx) else {
                continue;
            };
            let (Some(dram_va), Some(dev_addr), Some(raw_size)) = (
                args[wrapper.dram_register as usize],
                args[wrapper.device_register as usize],
                args[wrapper.size_register as usize],
            ) else {
                continue;
            };
            let byte_len = if wrapper.size_is_end {
                let Some(len) = raw_size.checked_sub(dev_addr) else {
                    continue;
                };
                len
            } else {
                raw_size
            };
            if byte_len == 0 || !byte_len.is_multiple_of(4) || !dram_va.is_multiple_of(4) {
                continue;
            }
            let Some(va_end) = dram_va.checked_add(byte_len) else {
                continue;
            };
            let Some(phys) = direct_mapped_physical_span(dram_va, va_end) else {
                continue;
            };
            if phys.end > RDRAM_WINDOW_BYTES {
                continue;
            }
            all_const_loads.push((phys.start, phys.end, dram_va));

            let Some((rom_start, rom_end)) =
                normalize_cart_rom_device_address(dev_addr, byte_len, rom_len)
            else {
                continue;
            };
            if rom_start < 0x1000 || !rom_start.is_multiple_of(4) || !rom_end.is_multiple_of(4) {
                continue;
            }
            if occupied_phys
                .iter()
                .any(|&(a, b)| phys.start < b && a < phys.end)
            {
                continue;
            }
            if !unresolved_calls
                .iter()
                .any(|&t| dram_va <= t && t < va_end)
            {
                continue;
            }
            eligible.insert(CandidateOverlayKey {
                va_start: dram_va,
                va_end,
                rom_start,
                rom_end,
            });
        }

        // Group eligible loads by slot `va_start`.
        let mut by_slot: BTreeMap<u32, Vec<CandidateOverlayKey>> = BTreeMap::new();
        for key in eligible {
            by_slot.entry(key.va_start).or_default().push(key);
        }

        for (slot_va, keys) in by_slot {
            let max_end = keys.iter().map(|k| k.va_end).max().unwrap_or(slot_va);
            let Some(slot_phys) = direct_mapped_physical_span(slot_va, max_end) else {
                continue;
            };
            // Refuse partial overlaps or physical aliases with any other constant load
            // from this caller or already-claimed slots from earlier callers.
            let has_partial_conflict = all_const_loads.iter().any(|&(ps, pe, va)| {
                ps < slot_phys.end && slot_phys.start < pe && (ps != slot_phys.start || va != slot_va)
            }) || claimed_slots
                .iter()
                .any(|&(a, b)| slot_phys.start < b && a < slot_phys.end);
            if has_partial_conflict {
                continue;
            }

            let mut slot_stages = Vec::with_capacity(keys.len());
            let mut slot_valid = true;
            for key in &keys {
                let len = (key.rom_end - key.rom_start) as usize;
                if len > MAX_EVALUATED_OVERLAY_BYTES {
                    slot_valid = false;
                    break;
                }
                let source = MaterializedImageSourceV1 {
                    rom_space: RomAddressSpace::Physical,
                    rom_start: key.rom_start,
                    rom_end: key.rom_end,
                    cursor: 0,
                };
                let limits = MaterializedImageLimitsV1 {
                    max_source_bytes: len,
                    max_stream_output_bytes: len,
                    max_aggregate_output_bytes: len,
                    max_streams: 1,
                    ..Default::default()
                };
                let Ok(image) = evaluate_materialized_image_v1(
                    rom,
                    facts,
                    &source,
                    &MaterializationEvaluatorV1::RawPhysicalRomCopyV1,
                    limits,
                ) else {
                    slot_valid = false;
                    break;
                };
                let Some(text_end) = compute_single_blob_text_end(key.va_start, image.bytes()) else {
                    slot_valid = false;
                    break;
                };
                if !(key.va_start < text_end && text_end <= key.va_end) {
                    slot_valid = false;
                    break;
                }
                let text_bytes = &image.bytes()[..(text_end - key.va_start) as usize];
                let roots: Vec<u32> = unresolved_calls
                    .iter()
                    .copied()
                    .filter(|&t| {
                        key.va_start <= t
                            && t < text_end
                            && !target_is_delay_slot(key.va_start, text_bytes, t)
                    })
                    .collect();
                if roots.is_empty() {
                    slot_valid = false;
                    break;
                }
                let bank = format!("evaluated_pi_dma_{:08x}_{:08x}", key.va_start, key.rom_start);
                let stage_closure =
                    build_cfg_value_set_closed(&bank, text_bytes, key.va_start, &roots);
                if !cfg_decodes_cleanly(&stage_closure.cfg, text_bytes, key.va_start) {
                    slot_valid = false;
                    break;
                }
                if !seen_banks.insert(bank.clone()) {
                    slot_valid = false;
                    break;
                }
                slot_stages.push(EvaluatedOverlayV1 {
                    bank,
                    caller: caller.bank.clone(),
                    caller_digest: caller.bytes_sha256.clone(),
                    start: key.va_start,
                    text_end,
                    bss_end: key.va_end,
                    image,
                });
            }
            if !slot_valid || slot_stages.is_empty() {
                continue;
            }
            // Reject equal or prefix-compatible `.text` in the same slot so live
            // SHA-256 activation uniquely identifies the generation.
            let prefix_collision = slot_stages.iter().enumerate().any(|(i, si)| {
                let ti = si.input().bytes;
                slot_stages[..i].iter().any(|sj| {
                    let tj = sj.input().bytes;
                    ti.starts_with(tj) || tj.starts_with(ti)
                })
            });
            if prefix_collision || admitted_stages.len() + slot_stages.len() > MAX_ADMITTED_STAGES {
                continue;
            }
            claimed_slots.push((slot_phys.start, slot_phys.end));
            admitted_stages.extend(slot_stages);
        }
    }

    for stage in &admitted_stages {
        let fact = facts.insert(Fact::EvaluatedImage {
            bank: stage.bank.clone(),
            va_start: stage.start,
            va_end: stage.start + stage.image.receipt().output_len,
            receipt: stage.image.receipt().clone(),
        });
        facts
            .conclude(
                format!("bank:{}", stage.bank),
                ProofState::Proven,
                vec![fact],
                "captured_pi_dma_loader_v1",
            )
            .map_err(|e| e.to_string())?;
    }

    Ok(admitted_stages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog_transfer_fixed_point::{
        compose_catalog_bound_direct_transfer_fixed_point_with_boot_captures_v1,
        CatalogTransferFixedPointLimitsV1,
    };
    use crate::closure::scoreboard;
    use crate::dense_aot_pack::{build_dense_aot_pack_v1, DenseAotGenerationInput};
    use crate::facts::{BankAddr, CandidateDetector, FunctionEntryEvidence, function_entry_subject};
    use crate::generation_topology::build_generation_topology_with_evaluated_overlays_v1;
    use crate::host_bindings::CartRomInitBinding;
    use crate::runtime_generation_catalog::build_backed_dense_generation_catalog_with_boot_captures_v1;
    use crate::snapshot::MaterializedBankInput;
    use fn64_cpu_runtime::{GenerationLookupError, GuestPc, Rdram, RDRAM_LEN};
    use sha2::{Digest, Sha256};

    const BOOT_START: u32 = 0x8002_0000;
    const HANDLE_GLOBAL_VA: u32 = 0x8009_a638;
    const CART_HANDLE_VA: u32 = 0x800b_4308;

    fn jal(target: u32) -> u32 {
        0x0c00_0000 | ((target >> 2) & 0x03ff_ffff)
    }

    fn j_inst(target: u32) -> u32 {
        0x0800_0000 | ((target >> 2) & 0x03ff_ffff)
    }

    fn put_words(buf: &mut [u8], rom_off: usize, words: &[u32]) {
        for (i, &w) in words.iter().enumerate() {
            buf[rom_off + i * 4..rom_off + i * 4 + 4].copy_from_slice(&w.to_be_bytes());
        }
    }

    /// Minimal `osCreateMesgQueue` leaf writing only `0..=20($a0)`.
    fn synth_create_mesg_queue() -> Vec<u32> {
        vec![
            0x3c02_8009, // lui $v0, 0x8009
            0x2442_4650, // addiu $v0, $v0, 0x4650
            0xac82_0000, // sw $v0, 0($a0)
            0xac82_0004, // sw $v0, 4($a0)
            0xac80_0008, // sw $zero, 8($a0)
            0xac80_000c, // sw $zero, 12($a0)
            0xac86_0010, // sw $a2, 16($a0)
            0x03e0_0008, // jr $ra
            0xac85_0014, // sw $a1, 20($a0)
        ]
    }

    /// Minimal `is_cache_maintenance_leaf` routine (`osInvalICache`-shaped).
    fn synth_cache_leaf() -> Vec<u32> {
        vec![
            0x18a0_0005, // blez $a1, done
            0x0000_0000, // nop
            0x0080_4021, // addu $t0, $a0, $zero
            0xbd10_0000, // cache 0x10, 0($t0)
            0x03e0_0008, // jr $ra
            0x0000_0000, // nop
            0x03e0_0008, // jr $ra
            0x0000_0000, // nop
        ]
    }

    /// Minimal `osEPiStartDma` matching `discover_epi_start_dma_host_binding`
    /// (request types 15/16, `sw $a0, 20($s0)`, `sh $v0, 0($s0)`).
    fn synth_epi_start_dma(send_mesg_va: u32) -> Vec<u32> {
        vec![
            0x3c02_800a, // lui $v0, 0x800a
            0x8c42_0100, // lw $v0, 0x100($v0)
            0x27bd_ffe8, // addiu $sp, $sp, -24
            0xafb0_0010, // sw $s0, 16($sp)
            0x00a0_8021, // addu $s0, $a1, $zero
            0x1440_0003, // bne $v0, $zero, +3
            0xafbf_0014, // sw $ra, 20($sp)
            0x1000_000a, // beq $zero, $zero, +10
            0x2402_ffff, // addiu $v0, $zero, -1
            0x14c0_0003, // bne $a2, $zero, +3
            0xae04_0014, // sw $a0, 0x14($s0)
            0x1000_0002, // beq $zero, $zero, +2
            0x2402_000f, // addiu $v0, $zero, 15 (OS_MESG_TYPE_EDMAREAD)
            0x2402_0010, // addiu $v0, $zero, 16 (OS_MESG_TYPE_EDMAWRITE)
            0xa602_0000, // sh $v0, 0($s0)
            jal(send_mesg_va),
            0x0000_0000,
            0x8fbf_0014, // lw $ra, 20($sp)
            0x8fb0_0010, // lw $s0, 16($sp)
            0x03e0_0008, // jr $ra
            0x27bd_0018, // addiu $sp, $sp, 24
        ]
    }

    /// Minimal `osCartRomInit` matching `discover_cart_rom_init_binding`
    /// returning `CART_HANDLE_VA` (`0x800b_4308`).
    fn synth_cart_rom_init() -> Vec<u32> {
        vec![
            0x27bd_ffe0, // addiu $sp, $sp, -32
            0xafbf_0018, // sw $ra, 24($sp)
            0x3c08_800b, // lui $t0, 0x800b
            0x3508_4308, // ori $t0, $t0, 0x4308 (CART_HANDLE_VA)
            0xa100_0004, // sb $zero, 4($t0) (type = DEVICE_TYPE_CART)
            0xa100_0009, // sb $zero, 9($t0) (domain = PI_DOMAIN1)
            0x3c09_b000, // lui $t1, 0xb000
            0xad09_000c, // sw $t1, 12($t0) (baseAddress = 0xb000_0000)
            0xad00_0010, // sw $zero, 16($t0) (speed = 0)
            0x3c0a_a460, // lui $t2, 0xa460
            0x354b_0010, // ori $t3, $t2, 0x10 (PI_STATUS)
            0x8d6b_0000, // lw $t3, 0($t3)
            0x354b_0014, // ori $t3, $t2, 0x14 (PI_BSD_DOM1_LAT)
            0x354b_0018, // ori $t3, $t2, 0x18 (PI_BSD_DOM1_PWD)
            0x354b_001c, // ori $t3, $t2, 0x1c (PI_BSD_DOM1_PGS)
            0x354b_0020, // ori $t3, $t2, 0x20 (PI_BSD_DOM1_RLS)
            0x3c02_800b, // lui $v0, 0x800b
            0x3442_4308, // ori $v0, $v0, 0x4308
            0x8fbf_0018, // lw $ra, 24($sp)
            0x03e0_0008, // jr $ra
            0x27bd_0020, // addiu $sp, $sp, 32
            0x0000_0000,
            0x0000_0000,
            0x0000_0000,
        ]
    }

    /// Build a chunked level-1 `osEPiStartDma` wrapper `(a0=rom, a1=dram, a2=len)`.
    fn synth_l1_chunked_wrapper(
        create_mq: u32,
        cache_leaf: u32,
        epi_start_dma: u32,
        recv_mesg: u32,
        direction: u32,
        invert_clamp: bool,
        skip_dev_step: bool,
    ) -> Vec<u32> {
        let clamp_branch = if invert_clamp {
            0x1040_0002u32 // beq $v0, $zero, +2 (max instead of min!)
        } else {
            0x1440_0002 // bne $v0, $zero, +2 (min(rem, 0x4000))
        };
        let dev_step = if skip_dev_step {
            0x0000_0000u32 // nop (buggy: forgets dev += chunk!)
        } else {
            0x0270_9821 // addu $s3, $s3, $s0
        };
        vec![
            0x27bd_ffa0, // 0: addiu $sp, $sp, -96
            0xafb3_0054, // 1: sw $s3, 84($sp)
            0x0080_982d, // 2: daddu $s3, $a0, $zero (dev)
            0xafb2_0050, // 3: sw $s2, 80($sp)
            0x00a0_902d, // 4: daddu $s2, $a1, $zero (dram)
            0xafb1_004c, // 5: sw $s1, 76($sp)
            0x00c0_882d, // 6: daddu $s1, $a2, $zero (rem)
            0xafb0_0048, // 7: sw $s0, 72($sp)
            0x27b0_0028, // 8: addiu $s0, $sp, 40
            0x0200_202d, // 9: daddu $a0, $s0, $zero
            0x27a5_0040, // 10: addiu $a1, $sp, 64
            0xafbf_0058, // 11: sw $ra, 88($sp)
            jal(create_mq), // 12: jal osCreateMesgQueue
            0x2406_0001, // 13: addiu $a2, $zero, 1
            0x0240_202d, // 14: daddu $a0, $s2, $zero
            0x0220_282d, // 15: daddu $a1, $s1, $zero
            0xa3a0_0012, // 16: sb $zero, 18($sp)
            jal(cache_leaf), // 17: jal osInvalDCache
            0xafb0_0014, // 18: sw $s0, 20($sp)
            0x1220_0015, // 19: beq $s1, $zero, 41 (done)
            0x0000_0000, // 20: nop
            // loop_head (21):
            0x2e22_4001, // 21: sltiu $v0, $s1, 0x4001
            clamp_branch, // 22: bne $v0, $zero, 25
            0x0220_802d, // 23: daddu $s0, $s1, $zero
            0x2410_4000, // 24: addiu $s0, $zero, 0x4000
            // merge (25):
            0x27a5_0010, // 25: addiu $a1, $sp, 16
            0x3c04_800a, // 26: lui $a0, 0x800a
            0x8c84_a638, // 27: lw $a0, -22984($a0) (0x8009a638)
            0x2406_0000 | (direction & 0xffff), // 28: addiu $a2, $zero, direction
            0xafb2_0018, // 29: sw $s2, 24($sp) (dramAddr)
            0xafb3_001c, // 30: sw $s3, 28($sp) (devAddr)
            jal(epi_start_dma), // 31: jal osEPiStartDma
            0xafb0_0020, // 32: sw $s0, 32($sp) (size)
            0x27a4_0028, // 33: addiu $a0, $sp, 40
            0x27a5_0040, // 34: addiu $a1, $sp, 64
            jal(recv_mesg), // 35: jal osRecvMesg
            0x2406_0001, // 36: addiu $a2, $zero, 1
            dev_step,    // 37: addu $s3, $s3, $s0
            0x0230_8823, // 38: subu $s1, $s1, $s0
            0x1620_ffed, // 39: bne $s1, $zero, 21 (loop_head)
            0x0250_9021, // 40: addu $s2, $s2, $s0
            // done (41):
            0x8fbf_0058, // 41: lw $ra, 88($sp)
            0x8fb3_0054, // 42: lw $s3, 84($sp)
            0x8fb2_0050, // 43: lw $s2, 80($sp)
            0x8fb1_004c, // 44: lw $s1, 76($sp)
            0x8fb0_0048, // 45: lw $s0, 72($sp)
            0x03e0_0008, // 46: jr $ra
            0x27bd_0060, // 47: addiu $sp, $sp, 96
        ]
    }

    /// Build a level-2 `size_is_end` chunked wrapper `(a0=rom_start, a1=rom_end, a2=dram_va)`
    /// with compiler-rotated loop back-edge delay slot calling `l1_va`.
    fn synth_l2_chunked_wrapper(cache_leaf: u32, l1_va: u32, step: u16, mismatch_step: bool) -> Vec<u32> {
        let inc_step = if mismatch_step { step / 2 } else { step };
        vec![
            0x27bd_ffd8, // 0: addiu $sp, $sp, -40
            0xafb2_0018, // 1: sw $s2, 24($sp)
            0x0080_902d, // 2: daddu $s2, $a0, $zero (rom_start)
            0xafb3_001c, // 3: sw $s3, 28($sp)
            0x00c0_982d, // 4: daddu $s3, $a2, $zero (dram)
            0x0260_202d, // 5: daddu $a0, $s3, $zero
            0xafb1_0014, // 6: sw $s1, 20($sp)
            0x00b2_8823, // 7: subu $s1, $a1, $s2 (total_len = end - start)
            0x0220_282d, // 8: daddu $a1, $s1, $zero
            0xafbf_0020, // 9: sw $ra, 32($sp)
            jal(cache_leaf), // 10: jal osInvalICache
            0xafb0_0010, // 11: sw $s0, 16($sp)
            0x2402_0000 | u32::from(step), // 12: addiu $v0, $zero, step
            0x0051_102b, // 13: sltu $v0, $v0, $s1
            0x1040_000a, // 14: beq $v0, $zero, 25 (tail_guard)
            0x0000_802d, // 15: daddu $s0, $zero, $zero (offset = 0)
            // loop_entry (16):
            0x0250_2021, // 16: addu $a0, $s2, $s0
            // rotated back_target (17):
            0x0270_2821, // 17: addu $a1, $s3, $s0
            jal(l1_va),  // 18: jal l1
            0x2406_0000 | u32::from(step), // 19: addiu $a2, $zero, step
            0x2610_0000 | u32::from(inc_step), // 20: addiu $s0, $s0, inc_step
            0x2602_0000 | u32::from(step), // 21: addiu $v0, $s0, step
            0x0051_102b, // 22: sltu $v0, $v0, $s1
            0x1440_fff9, // 23: bne $v0, $zero, 17 (rotated back_target!)
            0x0250_2021, // 24: addu $a0, $s2, $s0 (duplicated loop_entry)
            // tail_guard (25):
            0x1211_0004, // 25: beq $s0, $s1, 30 (done)
            0x0250_2021, // 26: addu $a0, $s2, $s0
            0x0270_2821, // 27: addu $a1, $s3, $s0
            jal(l1_va),  // 28: jal l1
            0x0230_3023, // 29: subu $a2, $s1, $s0
            // done (30):
            0x0220_102d, // 30: daddu $v0, $s1, $zero
            0x8fbf_0020, // 31: lw $ra, 32($sp)
            0x8fb3_001c, // 32: lw $s3, 28($sp)
            0x8fb2_0018, // 33: lw $s2, 24($sp)
            0x8fb1_0014, // 34: lw $s1, 20($sp)
            0x8fb0_0010, // 35: lw $s0, 16($sp)
            0x03e0_0008, // 36: jr $ra
            0x27bd_0028, // 37: addiu $sp, $sp, 40
        ]
    }

    #[test]
    fn hoisted_readonly_gcarthandle_and_adjacent_halfword_store_accept_while_escape_rejects() {
        let cart_init_va = BOOT_START + 0x100;
        let ci_binding = CartRomInitBinding {
            vram: cart_init_va,
            handle_vram: CART_HANDLE_VA,
        };
        let mut words = vec![0u32; 0x200];
        // Init sequence storing osCartRomInit() result into HANDLE_GLOBAL_VA (0x8009_a638).
        let init_seq = [
            jal(cart_init_va),
            0x0000_0000,
            0x3c01_800a, // lui $at, 0x800a
            0xac22_a638, // sw  $v0, -22984($at) -> 0x8009_a638
            0x03e0_0008,
            0x0000_0000,
        ];
        words[0..init_seq.len()].copy_from_slice(&init_seq);
        // Adjacent 2-byte `sh` at `0x8009_a634` (`[0x8009a634, 0x8009a636)`) must NOT reject `0x8009_a638`.
        let adj_sh = [
            0x3c08_800a, // lui $t0, 0x800a
            0xa500_a634, // sh  $zero, -22988($t0) -> 0x8009_a634
            0x03e0_0008,
            0x0000_0000,
        ];
        words[0x10..0x10 + adj_sh.len()].copy_from_slice(&adj_sh);
        // Hoisted read-only `$s0` pointer with intra-function `j` to epilogue restore.
        let epilogue_va = BOOT_START + (0x20 + 8) * 4;
        let hoisted_ok = [
            0x3c10_800a, // lui $s0, 0x800a
            0x2610_a638, // addiu $s0, $s0, -22984 -> 0x8009_a638
            0x8e04_0000, // lw $a0, 0($s0)
            0x1480_0004, // bne $a0, $zero, epilogue
            0x0000_0000,
            j_inst(epilogue_va),
            0x0000_0000,
            0x0000_0000,
            0x8fb0_0010, // epilogue: lw $s0, 16($sp) (kills $s0)
            0x03e0_0008, // jr $ra
            0x0000_0000,
        ];
        words[0x20..0x20 + hoisted_ok.len()].copy_from_slice(&hoisted_ok);

        let proven = discover_proven_cart_handles(&words, BOOT_START, &[BOOT_START], &ci_binding);
        assert!(proven.contains_global_slot(HANDLE_GLOBAL_VA));

        // Negative 1: escaping `$s0` via `addu $a0, $s0, $zero` must reject the global slot.
        let mut escaped = words.clone();
        escaped[0x22] = 0x0200_2021; // addu $a0, $s0, $zero (passes pointer!)
        let rej_escape =
            discover_proven_cart_handles(&escaped, BOOT_START, &[BOOT_START], &ci_binding);
        assert!(!rej_escape.contains_global_slot(HANDLE_GLOBAL_VA));

        // Negative 2: storing through `$s0` (`sw $zero, 0($s0)`) must reject the global slot.
        let mut stored = words.clone();
        stored[0x22] = 0xae00_0000; // sw $zero, 0($s0)
        let rej_store =
            discover_proven_cart_handles(&stored, BOOT_START, &[BOOT_START], &ci_binding);
        assert!(!rej_store.contains_global_slot(HANDLE_GLOBAL_VA));

        // Negative 3: 8-byte `sd` at `0x8009_a634` overlaps `[0x8009a638, 0x8009a63c)` -> rejects!
        let mut overlap_sd = words.clone();
        overlap_sd[0x11] = 0xfd00_a634; // sd $zero, -22988($t0)
        let rej_sd =
            discover_proven_cart_handles(&overlap_sd, BOOT_START, &[BOOT_START], &ci_binding);
        assert!(!rej_sd.contains_global_slot(HANDLE_GLOBAL_VA));
    }

    #[test]
    fn chunked_epi_l1_and_l2_size_is_end_verifiers_accept_valid_and_reject_defective() {
        let create_mq_va = BOOT_START + 0x100;
        let cache_va = BOOT_START + 0x140;
        let epi_va = BOOT_START + 0x180;
        let recv_va = BOOT_START + 0x200;
        let l1_va = BOOT_START + 0x300;
        let l2_va = BOOT_START + 0x480;

        let mut proven = ProvenCartHandles::default();
        proven.global_slots.insert(HANDLE_GLOBAL_VA);

        let build_words = |dir: u32, inv_clamp: bool, skip_dev: bool, mismatch_l2: bool| {
            let mut words = vec![0u32; 0x200];
            let put = |w: &mut [u32], va: u32, seq: &[u32]| {
                let idx = ((va - BOOT_START) / 4) as usize;
                w[idx..idx + seq.len()].copy_from_slice(seq);
            };
            put(&mut words, create_mq_va, &synth_create_mesg_queue());
            put(&mut words, cache_va, &synth_cache_leaf());
            put(&mut words, epi_va, &synth_epi_start_dma(recv_va));
            put(
                &mut words,
                l1_va,
                &synth_l1_chunked_wrapper(
                    create_mq_va,
                    cache_va,
                    epi_va,
                    recv_va,
                    dir,
                    inv_clamp,
                    skip_dev,
                ),
            );
            put(
                &mut words,
                l2_va,
                &synth_l2_chunked_wrapper(cache_va, l1_va, 0x2000, mismatch_l2),
            );
            words
        };

        let ok_words = build_words(0, false, false, false);
        let l1_idx = ((l1_va - BOOT_START) / 4) as usize;
        let l1 = verify_chunked_epi_l1_wrapper(
            &ok_words,
            BOOT_START,
            l1_idx,
            (l1_idx + MAX_CHUNKED_L1_WORDS).min(ok_words.len()),
            epi_va,
            Some(recv_va),
            &proven,
        )
        .expect("valid chunked osEPiStartDma L1 wrapper must verify");
        assert_eq!(
            l1,
            VerifiedCartReadWrapper {
                entry_va: l1_va,
                dram_register: 5,
                device_register: 4,
                size_register: 6,
                size_is_end: false,
            }
        );

        let l2_idx = ((l2_va - BOOT_START) / 4) as usize;
        let l2 = verify_l2_size_is_end_wrapper(
            &ok_words,
            BOOT_START,
            l2_idx,
            (l2_idx + MAX_CHUNKED_L2_WORDS).min(ok_words.len()),
            l1,
        )
        .expect("valid L2 size_is_end chunked wrapper must verify");
        assert_eq!(
            l2,
            VerifiedCartReadWrapper {
                entry_va: l2_va,
                dram_register: 6,
                device_register: 4,
                size_register: 5,
                size_is_end: true,
            }
        );

        // Defective L1 variants must fail closed.
        for (dir, inv_clamp, skip_dev, label) in [
            (1, false, false, "OS_WRITE direction"),
            (0, true, false, "inverse clamp max(rem, cap)"),
            (0, false, true, "missing dev cursor step"),
        ] {
            let bad = build_words(dir, inv_clamp, skip_dev, false);
            assert!(
                verify_chunked_epi_l1_wrapper(
                    &bad,
                    BOOT_START,
                    l1_idx,
                    (l1_idx + MAX_CHUNKED_L1_WORDS).min(bad.len()),
                    epi_va,
                    Some(recv_va),
                    &proven,
                )
                .is_none(),
                "{label} must be rejected"
            );
        }

        // Defective L2 variant (step mismatch) must fail closed.
        let bad_l2 = build_words(0, false, false, true);
        assert!(verify_l2_size_is_end_wrapper(
            &bad_l2,
            BOOT_START,
            l2_idx,
            (l2_idx + MAX_CHUNKED_L2_WORDS).min(bad_l2.len()),
            l1,
        )
        .is_none());
    }

    #[test]
    fn captured_caller_four_shared_slot_overlays_resolve_to_zero_unsupported_with_guarded_dispatch() {
        const CALLER_VA: u32 = 0x800d_c500;
        const CALLER_PA: u32 = 0x000d_c500;
        const SLOT_VA: u32 = 0x802b_7000;
        const SLOT_PA: u32 = 0x002b_7000;
        const TARGETS: [u32; 4] = [0x802b_7000, 0x802b_7040, 0x802b_7080, 0x802b_70c0];
        const ROM_OFFS: [u32; 4] = [0x0000_4000, 0x0000_4200, 0x0000_4400, 0x0000_4600];
        const OV_LEN: u32 = 0x100;

        let create_mq_va = BOOT_START + 0x100;
        let cache_va = BOOT_START + 0x140;
        let epi_va = BOOT_START + 0x180;
        let cart_init_va = BOOT_START + 0x200;
        let recv_va = BOOT_START + 0x280;
        let l1_va = BOOT_START + 0x300;
        let l2_va = BOOT_START + 0x480;

        let mut raw = vec![0u8; 0x5000];
        raw[0..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
        raw[8..12].copy_from_slice(&BOOT_START.to_be_bytes());

        let mut boot_words = vec![0u32; 0x400]; // 0x1000 bytes
        let put_boot = |w: &mut [u32], va: u32, seq: &[u32]| {
            let idx = ((va - BOOT_START) / 4) as usize;
            w[idx..idx + seq.len()].copy_from_slice(seq);
        };
        // Entry at BOOT_START: calls osCartRomInit, stores into HANDLE_GLOBAL_VA, returns.
        put_boot(
            &mut boot_words,
            BOOT_START,
            &[
                0x27bd_ffe8,
                0xafbf_0010,
                jal(cart_init_va),
                0x0000_0000,
                0x3c01_800a,
                0xac22_a638,
                0x8fbf_0010,
                0x03e0_0008,
                0x27bd_0018,
            ],
        );
        put_boot(&mut boot_words, create_mq_va, &synth_create_mesg_queue());
        put_boot(&mut boot_words, cache_va, &synth_cache_leaf());
        put_boot(&mut boot_words, epi_va, &synth_epi_start_dma(recv_va));
        put_boot(&mut boot_words, cart_init_va, &synth_cart_rom_init());
        // Minimal osRecvMesg structural stub isn't needed if L1 skips recv; keep a clean leaf
        // and omit recv from L1 via direct valid L1 using only cache + osEPiStartDma.
        // Here we construct a valid L1 without calling osRecvMesg (os_recv_mesg = None).
        let mut l1_words = synth_l1_chunked_wrapper(
            create_mq_va,
            cache_va,
            epi_va,
            recv_va,
            0,
            false,
            false,
        );
        // Replace `jal recv_va; addiu $a2, $0, 1` with `nop; nop` so test doesn't depend
        // on full osRecvMesg structural signature.
        l1_words[35] = 0x0000_0000;
        l1_words[36] = 0x0000_0000;
        put_boot(&mut boot_words, l1_va, &l1_words);
        put_boot(
            &mut boot_words,
            l2_va,
            &synth_l2_chunked_wrapper(cache_va, l1_va, 0x2000, false),
        );
        put_words(&mut raw, 0x1000, &boot_words);

        // Build 4 distinct overlays in ROM for shared slot SLOT_VA:
        // Each overlay has valid code at its own target plus a trailing jr $ra at 0x0e0
        // and distinct `.rodata` words after 0x0e8. Overlay 0 deliberately places a branch
        // whose delay slot lands at TARGETS[3] (0x802b_70c0) to verify delay-slot exclusion!
        for (idx, (&rom_off, &target)) in ROM_OFFS.iter().zip(&TARGETS).enumerate() {
            let mut ov = vec![0u32; (OV_LEN / 4) as usize];
            // Fill text region [0..0xe8) with harmless `addiu $v0, $zero, idx+1` + `jr $ra; nop`
            // blocks so every non-delay-slot target decodes cleanly.
            for w in &mut ov[..0x38] {
                *w = 0x2402_0000 | (idx as u32 + 1);
            }
            ov[0x38] = 0x03e0_0008; // jr $ra at +0xe0
            ov[0x39] = 0x0000_0000; // nop at +0xe4 (text_end = SLOT_VA + 0xe8)
            // Distinct .rodata signature after text_end.
            ov[0x3a] = 0xdead_0000 | (idx as u32 + 1);
            let t_idx = ((target - SLOT_VA) / 4) as usize;
            ov[t_idx] = 0x2402_0010 | (idx as u32 + 1);
            ov[t_idx + 1] = 0x03e0_0008;
            ov[t_idx + 2] = 0x0000_0000;
            if idx == 0 {
                // Place `j TARGETS[0]` at TARGETS[3] - 4 so TARGETS[3] is a delay slot in ov0!
                let ds_idx = ((TARGETS[3] - SLOT_VA) / 4) as usize;
                ov[ds_idx - 1] = j_inst(TARGETS[0]);
                ov[ds_idx] = 0x0000_0000;
            }
            put_words(&mut raw, rom_off as usize, &ov);
        }

        // Build captured caller bank at CALLER_VA with:
        // - root function executing 4 conditional JALs into TARGETS[0..4]
        // - 4 nearby unreached-from-boot loader helpers calling `jal l2_va` with constant args
        //   (including fallthrough delay-slot `lui` for ov3 and taken-branch delay-slot `lui` for ov2!).
        let mut caller_words = vec![
            0x27bd_ffe8u32, // 0: addiu $sp, $sp, -24
            0xafbf_0010,    // 1: sw $ra, 16($sp)
            jal(TARGETS[0]),
            0x0000_0000,
            jal(TARGETS[1]),
            0x0000_0000,
            jal(TARGETS[2]),
            0x0000_0000,
            jal(TARGETS[3]),
            0x0000_0000,
            0x8fbf_0010,
            0x03e0_0008,
            0x27bd_0018,
        ];
        // Loader 0 (plain straight-line):
        caller_words.extend_from_slice(&[
            0x3c06_802b,                        // lui $a2, 0x802b
            0x2404_0000 | (ROM_OFFS[0] & 0xffff), // addiu $a0, $zero, rom0
            0x2405_0000 | ((ROM_OFFS[0] + OV_LEN) & 0xffff),
            jal(l2_va),
            0x34c6_7000,                        // ori $a2, $a2, 0x7000
            0x03e0_0008,
            0x0000_0000,
        ]);
        // Loader 1 (plain straight-line):
        caller_words.extend_from_slice(&[
            0x3c06_802b,
            0x2404_0000 | (ROM_OFFS[1] & 0xffff),
            0x2405_0000 | ((ROM_OFFS[1] + OV_LEN) & 0xffff),
            jal(l2_va),
            0x34c6_7000,
            0x03e0_0008,
            0x0000_0000,
        ]);
        // Loader 2 (taken-branch delay-slot `lui $a2, 0x802b`, preceded by `j` + delay):
        caller_words.extend_from_slice(&[
            0x1440_0003,                        // bne $v0, $zero, +3 (lands at ori $a2)
            0x3c06_802b,                        // delay slot: lui $a2, 0x802b
            j_inst(CALLER_VA),                  // unconditional jump (blocks fallthrough)
            0x0000_0000,
            0x34c6_7000,                        // ori $a2, $a2, 0x7000
            0x2404_0000 | (ROM_OFFS[2] & 0xffff),
            0x2405_0000 | ((ROM_OFFS[2] + OV_LEN) & 0xffff),
            jal(l2_va),
            0x0000_0000,
            0x03e0_0008,
            0x0000_0000,
        ]);
        // Loader 3 (fallthrough non-likely branch delay-slot `lui $a2, 0x802b`):
        caller_words.extend_from_slice(&[
            0x1440_0007,                        // bne $v0, $zero, +7 (skip)
            0x3c06_802b,                        // delay slot: lui $a2, 0x802b
            0x2404_0000 | (ROM_OFFS[3] & 0xffff),
            0x2405_0000 | ((ROM_OFFS[3] + OV_LEN) & 0xffff),
            jal(l2_va),
            0x34c6_7000,                        // ori $a2, $a2, 0x7000
            0x03e0_0008,
            0x0000_0000,
        ]);

        let caller_bytes: Vec<u8> = caller_words.iter().flat_map(|w| w.to_be_bytes()).collect();
        const CALLER_ROM: usize = 0x3000;
        raw[CALLER_ROM..CALLER_ROM + caller_bytes.len()].copy_from_slice(&caller_bytes);
        let caller = BootCaptureBankV1 {
            bank: "boot_capture_800dc500".into(),
            va_start: CALLER_VA,
            va_end: CALLER_VA + caller_bytes.len() as u32,
            physical_start: CALLER_PA,
            bytes_sha256: format!("{:x}", Sha256::digest(&caller_bytes)),
            bytes: caller_bytes,
            seed_roots: vec![CALLER_VA],
            generation: 0,
        };
        let rom = crate::normalize(&raw).unwrap();
        let mut facts = FactDb::new();
        let boot_len = (boot_words.len() * 4) as u32;
        let map_fact = facts.insert(Fact::RomMapping {
            bank: "boot".into(),
            rom_space: RomAddressSpace::Physical,
            rom_start: 0x1000,
            rom_end: 0x1000 + boot_len,
            va_start: BOOT_START,
            va_end: BOOT_START + boot_len,
        });
        facts
            .conclude("bank:boot", ProofState::Proven, vec![map_fact], "test_boot")
            .unwrap();
        let entry = BankAddr::new("boot", BOOT_START);
        let claim = facts.insert(Fact::FunctionEntryClaim {
            target: entry.clone(),
            detector: CandidateDetector::HardwareEntrypoint,
            evidence: FunctionEntryEvidence::RomHeaderEntrypoint,
            proposed_state: ProofState::Proven,
        });
        facts
            .conclude(
                function_entry_subject(&entry),
                ProofState::Proven,
                vec![claim],
                "test_entry",
            )
            .unwrap();
        // Admit caller bank with a genuinely re-derivable EvaluatedImage receipt.
        let caller_eval = evaluate_materialized_image_v1(
            &rom,
            &facts,
            &MaterializedImageSourceV1 {
                rom_space: RomAddressSpace::Physical,
                rom_start: CALLER_ROM as u32,
                rom_end: CALLER_ROM as u32 + caller.bytes.len() as u32,
                cursor: 0,
            },
            &MaterializationEvaluatorV1::RawPhysicalRomCopyV1,
            MaterializedImageLimitsV1::default(),
        )
        .unwrap();
        let cap_fact = facts.insert(Fact::EvaluatedImage {
            bank: caller.bank.clone(),
            va_start: caller.va_start,
            va_end: caller.va_end,
            receipt: caller_eval.receipt().clone(),
        });
        facts
            .conclude(
                format!("bank:{}", caller.bank),
                ProofState::Proven,
                vec![cap_fact],
                "test_cap",
            )
            .unwrap();

        let boot_slice = &rom.bytes[0x1000..0x1000 + boot_len as usize];
        let stages = admit_captured_pi_dma_overlays_v1(
            &rom,
            &mut facts,
            BOOT_START,
            boot_slice,
            std::slice::from_ref(&caller),
        )
        .unwrap();
        assert_eq!(stages.len(), 4, "all 4 shared-slot overlays must be admitted");

        let dense_pack = build_dense_aot_pack_v1(
            &rom,
            &[DenseAotGenerationInput {
                name: "boot",
                source_rom_start: 0x1000,
                source_rom_end: 0x1000 + boot_len,
                load_start: BOOT_START,
                text_start: BOOT_START,
                text_end: BOOT_START + boot_len,
                data_start: BOOT_START + boot_len,
                data_end: BOOT_START + boot_len,
                bss_start: BOOT_START + boot_len,
                bss_end: BOOT_START + boot_len,
            }],
        )
        .unwrap();
        let topology = build_generation_topology_with_evaluated_overlays_v1(
            &rom,
            &dense_pack,
            "boot",
            b"fn64:captured-pi-dma-test:v1:",
            &[],
            std::slice::from_ref(&caller),
            &stages,
        )
        .unwrap();
        let mut catalog = build_backed_dense_generation_catalog_with_boot_captures_v1(
            &rom,
            &dense_pack,
            &topology,
            std::slice::from_ref(&caller),
        )
        .unwrap();

        let boot_roots = [BOOT_START];
        let mut inputs = vec![
            MaterializedBankInput {
                bank: "boot",
                va_start: BOOT_START,
                bytes: boot_slice,
                seed_roots: &boot_roots,
            },
            MaterializedBankInput {
                bank: &caller.bank,
                va_start: caller.va_start,
                bytes: &caller.bytes,
                seed_roots: &caller.seed_roots,
            },
        ];
        inputs.extend(stages.iter().map(EvaluatedOverlayV1::input));

        let fixed_point = compose_catalog_bound_direct_transfer_fixed_point_with_boot_captures_v1(
            &rom,
            &facts,
            &inputs,
            &dense_pack,
            &topology,
            &catalog,
            std::slice::from_ref(&caller),
            CatalogTransferFixedPointLimitsV1::default(),
        )
        .unwrap();
        assert_eq!(
            scoreboard(fixed_point.validated().snapshots()).unsupported,
            0,
            "all 4 shared-slot JALs must resolve to u=0"
        );

        // Verify live generation-correct dispatch for all 4 images on Rdram.
        let mut storage = vec![0u8; RDRAM_LEN];
        {
            let mem = Rdram::new(&mut storage);
            assert!(matches!(
                catalog.activate_for_fetch(GuestPc::new(TARGETS[0]), &mem),
                Err(GenerationLookupError::NoGenerationMatched { .. })
            ));
        }
        let mut seen_gens = BTreeSet::new();
        for (idx, (&rom_off, &target)) in ROM_OFFS.iter().zip(&TARGETS).enumerate() {
            if idx > 0 {
                let retired = catalog
                    .invalidate_physical_write(SLOT_PA, SLOT_PA + OV_LEN)
                    .unwrap();
                assert_eq!(retired.len(), 1);
            }
            for (i, &b) in rom.bytes[rom_off as usize..(rom_off + OV_LEN) as usize]
                .iter()
                .enumerate()
            {
                storage[(SLOT_PA as usize + i) ^ 3] = b;
            }
            let mem = Rdram::new(&mut storage);
            let resolved = catalog
                .activate_for_fetch(GuestPc::new(target), &mem)
                .expect("loaded evaluated overlay generation must activate cleanly");
            assert_eq!(catalog.resolve_active(GuestPc::new(target)), Ok(resolved.entry));
            assert!(seen_gens.insert(resolved.generation.get()));
        }
        assert_eq!(seen_gens.len(), 4);
    }
}

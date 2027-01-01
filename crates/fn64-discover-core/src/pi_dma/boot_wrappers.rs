//! Bounded CFG-sound inference of 1-level `osPiStartDma` boot-stub wrappers
//! and strict cartridge-ROM physical device-address normalization.
//!
//! Provenance:
//! - Public libultra `osPiStartDma(mb, priority, direction, devAddr, vAddr, nbytes, mq)`
//!   o32 ABI (`$a2 = direction`, `$a3 = devAddr`, `$sp+0x10 = vAddr`, `$sp+0x14 = nbytes`,
//!   `OS_READ = 0`).
//! - Public N64 PI Domain 1 Address 2 memory map (`0x1000_0000..0x1fc0_0000` physical,
//!   `0xb000_0000..0xbfc0_0000` KSEG1; IPL3 boot region `0x0000..0x1000` excluded;
//!   64DD/SRAM/FlashRAM `0x0500_0000..0x1000_0000` excluded).

use super::direct_jal_target;
use crate::cfg::{classify_control, ControlOp};
use crate::loaders::VirtualAddress;
use fn64_cpu_runtime::decoder::{decode, Instruction};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const CART_BOOT_ROM_START: u32 = 0x0000_1000;
const CART_ROM_MAX_ZERO_BASED: u32 = 0x0500_0000;
const PI_DOM1_ADDR2_START: u32 = 0x1000_0000;
const PI_DOM1_ADDR2_LIMIT: u32 = 0x1fc0_0000;
const PI_DOM1_ADDR2_KSEG1_START: u32 = 0xb000_0000;
const PI_DOM1_ADDR2_KSEG1_LIMIT: u32 = 0xbfc0_0000;

const MAX_WRAPPER_WORDS: usize = 128;
const MAX_WRAPPER_CANDIDATES: usize = 1024;
const MAX_FIXPOINT_STEPS: usize = 512;
const MAX_CHUNK_CAP_BYTES: u32 = 0x0010_0000;
const MAX_CALLEE_DEPTH: usize = 4;
const MAX_CALLEE_BLOCKS: usize = 128;

/// Normalize a raw PI device address and byte length into a 4-byte-aligned
/// cartridge ROM interval `[rom_start, rom_end)`.
///
/// Accepts:
/// - 0-based cartridge ROM offsets `[0x1000, 0x0500_0000)`
/// - Physical `PI_DOM1_ADDR2` `[0x1000_1000, 0x1fc0_0000)`
/// - KSEG1 `PHYS_TO_K1(PI_DOM1_ADDR2)` `[0xb000_1000, 0xbfc0_0000)`
///
/// Rejects header/IPL3 `< 0x1000`, 64DD/SRAM/FlashRAM `0x0500_0000..0x1000_0000`,
/// PIF/out-of-domain addresses `>= 0x1fc0_0000` / `>= 0xbfc0_0000`, unaligned
/// offsets/lengths, zero lengths, and spans exceeding `rom_len`.
pub fn normalize_cart_rom_device_address(
    dev_addr: u32,
    byte_len: u32,
    rom_len: u32,
) -> Option<(u32, u32)> {
    if byte_len == 0
        || !byte_len.is_multiple_of(4)
        || !dev_addr.is_multiple_of(4)
        || rom_len < CART_BOOT_ROM_START
    {
        return None;
    }
    let (rom_start, domain_limit) =
        if (CART_BOOT_ROM_START..CART_ROM_MAX_ZERO_BASED).contains(&dev_addr) {
            (dev_addr, CART_ROM_MAX_ZERO_BASED.min(rom_len))
        } else if (PI_DOM1_ADDR2_START + CART_BOOT_ROM_START..PI_DOM1_ADDR2_LIMIT)
            .contains(&dev_addr)
        {
            (
                dev_addr - PI_DOM1_ADDR2_START,
                (PI_DOM1_ADDR2_LIMIT - PI_DOM1_ADDR2_START).min(rom_len),
            )
        } else if (PI_DOM1_ADDR2_KSEG1_START + CART_BOOT_ROM_START..PI_DOM1_ADDR2_KSEG1_LIMIT)
            .contains(&dev_addr)
        {
            (
                dev_addr - PI_DOM1_ADDR2_KSEG1_START,
                (PI_DOM1_ADDR2_KSEG1_LIMIT - PI_DOM1_ADDR2_KSEG1_START).min(rom_len),
            )
        } else {
            return None;
        };
    let rom_end = rom_start.checked_add(byte_len)?;
    (rom_end <= domain_limit).then_some((rom_start, rom_end))
}

/// Verified 1-level wrapper around a uniquely recognized `osPiStartDma`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiStartDmaWrapper {
    pub entry_va: u32,
    pub dram_register: u8,
    pub device_register: u8,
    pub size_register: u8,
    /// When `true`, `size_register` carries the exclusive ROM end address
    /// (`byte_count = size_register - device_register`); otherwise it carries
    /// the byte count directly.
    pub size_is_end: bool,
    /// `true` when the wrapper transfers in a verified chunked loop advancing
    /// both `device_register` and `dram_register` by the exact chunk step
    /// passed to `osPiStartDma` while reducing remaining size by that same step.
    pub chunked: bool,
    pub nested_dma_call_pc: u32,
    pub callers: Vec<u32>,
    /// Admission relied on the recognized-`osStartThread` running-thread
    /// trust for a global load after an unproven thread-queue write.
    pub relies_on_thread_global_trust: bool,
    /// Optional caller argument register (`$a0..$a3`) that must equal `0` at
    /// the call site to select the verified synchronous/clean path.
    pub required_zero_arg: Option<u8>,
    /// Required low-bit zero alignment mask on `(dev, dram, size)` at the call
    /// site (`0` = no extra alignment requirement; `7` = 8-byte aligned fast path).
    pub required_align_mask: u32,
}

/// Optional recognized libultra runtime symbols in `boot` that refine
/// interprocedural helper verification without bypassing CFG soundness checks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DmaWrapperContext {
    /// Uniquely recognized `osRecvMesg` entry in `boot`.
    pub os_recv_mesg: Option<VirtualAddress>,
    /// Uniquely recognized `osStartThread` entry in `boot`.
    pub os_start_thread: Option<VirtualAddress>,
}

/// Infer 1-level `osPiStartDma(..., OS_READ, ...)` wrappers inside `words`.
///
/// Every admitted wrapper is verified by a two-pass bounded CFG abstract
/// interpretation against the exact recognized `os_pi_start_dma` target:
/// 1. An acyclic entry-iteration pass proves that the first `osPiStartDma` call
///    receives `direction == 0`, unmodified `Arg(device_register)` in `$a3`, and
///    unmodified `Arg(dram_register)` at `$sp + 0x10` (rejecting pre-call base
///    offsets).
/// 2. A full-CFG fixpoint pass (including all branches and loop backedges) proves
///    that `direction == 0` holds across every reachable path/iteration, no
///    second `osPiStartDma` or indirect transfer exists in the wrapper body, and
///    any chunked loop advances both cursors and reduces remaining size by the
///    exact same contiguous chunk step passed to `osPiStartDma`.
pub fn infer_pi_start_dma_wrappers(
    words: &[u32],
    image_va_start: u32,
    os_pi_start_dma: VirtualAddress,
) -> Vec<PiStartDmaWrapper> {
    infer_pi_start_dma_wrappers_with_context(
        words,
        image_va_start,
        os_pi_start_dma,
        DmaWrapperContext::default(),
    )
}

/// Same as [`infer_pi_start_dma_wrappers`], supplying recognized `boot`
/// libultra scheduler entries (`osRecvMesg` / `osStartThread`) so synchronous
/// DMA wrappers calling CFG-verified `osRecvMesg` can be admitted soundly.
pub fn infer_pi_start_dma_wrappers_with_context(
    words: &[u32],
    image_va_start: u32,
    os_pi_start_dma: VirtualAddress,
    context: DmaWrapperContext,
) -> Vec<PiStartDmaWrapper> {
    let mut callers = BTreeMap::<u32, Vec<u32>>::new();
    let mut dma_call_indices = Vec::<usize>::new();

    for (index, &word) in words.iter().enumerate() {
        let pc = image_va_start.wrapping_add((index as u32).wrapping_mul(4));
        if let Some(target) = direct_jal_target(word, VirtualAddress::new(pc)) {
            if target == os_pi_start_dma.get() {
                dma_call_indices.push(index);
                continue;
            }
            let offset = target.wrapping_sub(image_va_start);
            if offset.is_multiple_of(4) && (offset as usize) / 4 < words.len() {
                callers.entry(target).or_default().push(pc);
            }
        }
    }

    if dma_call_indices.is_empty() {
        return Vec::new();
    }

    let mut admitted = Vec::new();
    let mut examined = 0usize;

    for (entry_va, caller_sites) in &callers {
        let entry_va = *entry_va;
        let entry_index = (entry_va.wrapping_sub(image_va_start) / 4) as usize;
        let window_end = (entry_index + MAX_WRAPPER_WORDS).min(words.len());
        // Fast pre-filter: a candidate can only be a 1-level wrapper if a
        // direct `jal os_pi_start_dma` appears within its bounded word window.
        let has_dma_in_window = dma_call_indices
            .binary_search(&entry_index)
            .map_or_else(|pos| dma_call_indices.get(pos).copied(), Some)
            .is_some_and(|idx| idx < window_end);
        if !has_dma_in_window {
            continue;
        }
        if examined >= MAX_WRAPPER_CANDIDATES {
            break;
        }
        examined += 1;
        if let Some(mut wrapper) = verify_wrapper_candidate(
            words,
            image_va_start,
            &words[entry_index..window_end],
            entry_va,
            os_pi_start_dma.get(),
            context,
        )
        .or_else(|| {
            verify_straight_pi_wrapper_with_known_recv(
                words,
                image_va_start,
                &words[entry_index..window_end],
                entry_va,
                os_pi_start_dma.get(),
                context,
            )
        })
        .or_else(|| {
            verify_chunked_pi_wrapper(
                words,
                image_va_start,
                &words[entry_index..window_end],
                entry_va,
                os_pi_start_dma.get(),
                context,
            )
        }) {
            wrapper.callers = caller_sites.clone();
            admitted.push(wrapper);
        }
    }

    let level2 = infer_level2_pi_start_dma_wrappers(
        words,
        image_va_start,
        &admitted,
        &callers,
    );
    admitted.extend(level2);

    admitted
}

/// Pure leaf zero-fill verifier (e.g. `bzero(dst, len)`): performs no calls,
/// indirect jumps, traps, or non-zero memory stores; every store writes `$zero`
/// (`rt == 0`), and every reachable exit returns via `jr $ra` within a bounded
/// window.
fn is_zero_fill_leaf(words: &[u32]) -> bool {
    const MAX_ZERO_FILL_WORDS: usize = 64;
    let mut pending = vec![0usize];
    let mut seen = [false; MAX_ZERO_FILL_WORDS];
    let mut returned = false;
    let mut saw_zero_store = false;

    let safe_plain = |word: u32, saw_store: &mut bool| -> bool {
        if word == 0 {
            return true;
        }
        // Restrict ALU destination registers to temporaries + argument/return
        // registers (`$zero`, `$at`, `$v0..$v1`, `$a0..$a3`, `$t0..$t9`),
        // matching sibling leaf verifiers and rejecting writes to callee-saved
        // registers (`$s0..$s7`, `$gp`, `$sp`, `$fp`, `$ra`).
        let allowed_dst = |r: u8| matches!(r, 0..=15 | 24..=25);
        let op = word >> 26;
        match op {
            // Pure ALU / shift / compare / lui / move instructions (no calls,
            // no traps, no COP0/MMIO side effects).
            0x00 => {
                let funct = word & 0x3f;
                let rd = ((word >> 11) & 0x1f) as u8;
                allowed_dst(rd)
                    && matches!(
                        funct,
                        0x00 | 0x02
                            | 0x03
                            | 0x04
                            | 0x06
                            | 0x07
                            | 0x20..=0x27
                            | 0x2a
                            | 0x2b
                            | 0x2c..=0x2f
                    )
            }
            0x08..=0x0f | 0x18..=0x19 => {
                let rt = ((word >> 16) & 0x1f) as u8;
                allowed_dst(rt)
            }
            // Memory stores are permitted ONLY when storing `$zero` (`rt == 0`)
            // and never targeting `$sp` (`rs == 29`).
            0x28 | 0x29 | 0x2a | 0x2b | 0x2e | 0x3f => {
                let rs = ((word >> 21) & 0x1f) as u8;
                let rt = ((word >> 16) & 0x1f) as u8;
                if rt == 0 && rs != 29 {
                    *saw_store = true;
                    true
                } else {
                    false
                }
            }
            _ => false,
        }
    };

    while let Some(i) = pending.pop() {
        let Some(&word) = words.get(i) else {
            return false;
        };
        if i >= MAX_ZERO_FILL_WORDS {
            return false;
        }
        if std::mem::replace(&mut seen[i], true) {
            continue;
        }
        match classify_control(word) {
            ControlOp::Plain => {
                if !safe_plain(word, &mut saw_zero_store) {
                    return false;
                }
                pending.push(i + 1);
            }
            ControlOp::Jr { rs: 31 } => {
                let Some(&delay) = words.get(i + 1) else {
                    return false;
                };
                if !matches!(classify_control(delay), ControlOp::Plain)
                    || !safe_plain(delay, &mut saw_zero_store)
                {
                    return false;
                }
                returned = true;
            }
            ControlOp::Branch { link: false, .. } | ControlOp::BranchLikely { link: false, .. } => {
                let Some(&delay) = words.get(i + 1) else {
                    return false;
                };
                if !matches!(classify_control(delay), ControlOp::Plain)
                    || !safe_plain(delay, &mut saw_zero_store)
                {
                    return false;
                }
                let imm = (word & 0xffff) as i16;
                let Some(target) = (i + 1).checked_add_signed(isize::from(imm)) else {
                    return false;
                };
                pending.push(target);
                pending.push(i + 2);
            }
            ControlOp::UnconditionalBranch { .. } => {
                let Some(&delay) = words.get(i + 1) else {
                    return false;
                };
                if !matches!(classify_control(delay), ControlOp::Plain)
                    || !safe_plain(delay, &mut saw_zero_store)
                {
                    return false;
                }
                let imm = (word & 0xffff) as i16;
                let Some(target) = (i + 1).checked_add_signed(isize::from(imm)) else {
                    return false;
                };
                pending.push(target);
            }
            _ => return false,
        }
    }
    saw_zero_store && returned
}

/// Infer bounded acyclic 2-level `osPiStartDma` section-loader wrappers that
/// invoke only pure cache-maintenance / zero-fill leaves plus exactly one
/// verified Level-1 `PiStartDmaWrapper` with unmodified `(device, dram, size)`
/// or `(device, dram, end - device)` arguments in distinct `$a0..$a3` slots.
fn infer_level2_pi_start_dma_wrappers(
    words: &[u32],
    image_va_start: u32,
    level1: &[PiStartDmaWrapper],
    callers: &BTreeMap<u32, Vec<u32>>,
) -> Vec<PiStartDmaWrapper> {
    const MAX_LEVEL2_WORDS: usize = 64;
    if level1.is_empty() {
        return Vec::new();
    }
    let existing_entries: BTreeSet<u32> = level1.iter().map(|w| w.entry_va).collect();
    let mut out = Vec::new();

    for l1 in level1 {
        if l1.size_is_end || l1.required_zero_arg.is_some() || l1.required_align_mask != 0 {
            continue;
        }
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

        let mut examined = 0usize;
        for (&entry_va, caller_sites) in callers {
            if existing_entries.contains(&entry_va) {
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
            if examined >= MAX_WRAPPER_CANDIDATES {
                break;
            }
            examined += 1;
            if let Some(mut wrapper) = verify_level2_pi_wrapper(
                words,
                image_va_start,
                &words[entry_idx..window_end],
                entry_va,
                l1,
            ) {
                wrapper.callers = caller_sites.clone();
                out.push(wrapper);
            }
        }
    }
    out
}

fn verify_level2_pi_wrapper(
    words: &[u32],
    image_va_start: u32,
    window: &[u32],
    entry_va: u32,
    l1: &PiStartDmaWrapper,
) -> Option<PiStartDmaWrapper> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum L2Val {
        Unknown,
        Stack(i32),
        Arg(u8),
        EndMinusStart { start: u8, end: u8 },
    }

    let mut regs = [L2Val::Unknown; 32];
    for r in 4..=7u8 {
        regs[r as usize] = L2Val::Arg(r);
    }
    regs[29] = L2Val::Stack(0);
    let mut stack = BTreeMap::<i32, L2Val>::new();
    let mut frame_escaped = false;
    let mut matched: Option<(u32, u8, u8, u8, bool)> = None;

    let step = |word: u32,
                regs: &mut [L2Val; 32],
                stack: &mut BTreeMap<i32, L2Val>,
                frame_escaped: &mut bool| {
        match decode(word) {
            Instruction::Nop => {}
            Instruction::Addiu { rt, rs, imm } | Instruction::Daddiu { rt, rs, imm } => {
                if rt != 0 {
                    if rs == 29 && rt != 29 {
                        *frame_escaped = true;
                    }
                    regs[rt as usize] = match regs[rs as usize] {
                        L2Val::Stack(off) => {
                            off.checked_add(i32::from(imm))
                                .map_or(L2Val::Unknown, L2Val::Stack)
                        }
                        other if imm == 0 => other,
                        _ => L2Val::Unknown,
                    };
                }
            }
            Instruction::Addu { rd, rs, rt }
            | Instruction::Daddu { rd, rs, rt }
            | Instruction::Or { rd, rs, rt } => {
                if rd != 0 {
                    if (rs == 29 || rt == 29) && rd != 29 {
                        *frame_escaped = true;
                    }
                    regs[rd as usize] = if rt == 0 {
                        regs[rs as usize]
                    } else if rs == 0 {
                        regs[rt as usize]
                    } else {
                        L2Val::Unknown
                    };
                }
            }
            Instruction::Subu { rd, rs, rt } => {
                if rd != 0 {
                    regs[rd as usize] = match (regs[rs as usize], regs[rt as usize]) {
                        (L2Val::Arg(end), L2Val::Arg(start)) if end != start => {
                            L2Val::EndMinusStart { start, end }
                        }
                        _ => L2Val::Unknown,
                    };
                }
            }
            Instruction::Sw { rt, base, off } => {
                if rt == 29 {
                    *frame_escaped = true;
                }
                if let L2Val::Stack(sp) = regs[base as usize] {
                    if let Some(slot) = sp.checked_add(i32::from(off)) {
                        stack.insert(slot, regs[rt as usize]);
                    } else {
                        stack.clear();
                    }
                }
            }
            Instruction::Lw { rt, base, off } => {
                if rt != 0 {
                    regs[rt as usize] = match regs[base as usize] {
                        L2Val::Stack(sp) => sp
                            .checked_add(i32::from(off))
                            .and_then(|slot| stack.get(&slot).copied())
                            .unwrap_or(L2Val::Unknown),
                        _ => L2Val::Unknown,
                    };
                }
            }
            _ => {
                let op = word >> 26;
                if matches!(op, 0x28 | 0x29 | 0x2a | 0x2c | 0x2d | 0x2e | 0x38..=0x3f) {
                    stack.clear();
                }
                if let Some(dst) = crate::pi_dma::epi_wrappers::written_gpr_pub(word) {
                    regs[dst as usize] = L2Val::Unknown;
                }
            }
        }
        regs[0] = L2Val::Unknown;
    };

    let mut i = 0usize;
    while i < window.len() {
        let word = window[i];
        let pc = entry_va.wrapping_add((i as u32).wrapping_mul(4));
        match classify_control(word) {
            ControlOp::Plain => {
                step(word, &mut regs, &mut stack, &mut frame_escaped);
                i += 1;
            }
            ControlOp::Jr { rs: 31 } => {
                let delay = *window.get(i + 1)?;
                if !is_valid_delay_slot(delay) {
                    return None;
                }
                step(delay, &mut regs, &mut stack, &mut frame_escaped);
                if regs[29] != L2Val::Stack(0) {
                    return None;
                }
                let (nested_dma_call_pc, dram_register, device_register, size_register, size_is_end) =
                    matched?;
                return Some(PiStartDmaWrapper {
                    entry_va,
                    dram_register,
                    device_register,
                    size_register,
                    size_is_end,
                    chunked: l1.chunked,
                    nested_dma_call_pc,
                    callers: Vec::new(),
                    relies_on_thread_global_trust: l1.relies_on_thread_global_trust,
                    required_zero_arg: None,
                    required_align_mask: 0,
                });
            }
            ControlOp::Jal { .. } => {
                let delay = *window.get(i + 1)?;
                if !is_valid_delay_slot(delay) {
                    return None;
                }
                let target = direct_jal_target(word, VirtualAddress::new(pc))?;
                step(delay, &mut regs, &mut stack, &mut frame_escaped);
                if target == l1.entry_va {
                    if matched.is_some() {
                        return None;
                    }
                    let L2Val::Arg(dev_reg) = regs[l1.device_register as usize] else {
                        return None;
                    };
                    let L2Val::Arg(dram_reg) = regs[l1.dram_register as usize] else {
                        return None;
                    };
                    let (size_reg, size_is_end) = match regs[l1.size_register as usize] {
                        L2Val::Arg(sz) => (sz, false),
                        L2Val::EndMinusStart { start, end } if start == dev_reg => (end, true),
                        _ => return None,
                    };
                    if dev_reg == dram_reg || dev_reg == size_reg || dram_reg == size_reg {
                        return None;
                    }
                    matched = Some((pc, dram_reg, dev_reg, size_reg, size_is_end));
                } else {
                    let helper_delta = target.checked_sub(image_va_start)?;
                    if !helper_delta.is_multiple_of(4) {
                        return None;
                    }
                    let helper_idx = (helper_delta / 4) as usize;
                    let helper_slice = words.get(helper_idx..)?;
                    if !(crate::pi_dma::epi_wrappers::is_cache_maintenance_leaf(helper_slice)
                        || is_zero_fill_leaf(helper_slice))
                    {
                        return None;
                    }
                }
                for r in 1..32u8 {
                    if !matches!(r, 16..=23 | 28 | 29 | 30) {
                        regs[r as usize] = L2Val::Unknown;
                    }
                }
                if frame_escaped {
                    stack.clear();
                } else if let L2Val::Stack(sp) = regs[29] {
                    if let Some(floor) = sp.checked_add(16) {
                        stack.retain(|&slot, _| slot >= floor);
                    } else {
                        stack.clear();
                    }
                } else {
                    stack.clear();
                }
                i += 2;
            }
            _ => return None,
        }
    }
    None
}

/// Identifies a wrapper's total-length parameter (`Arg(reg)` or
/// `EndMinusStart { start, end }`) for proving that every return path either
/// received zero input length or completed the full transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct LenKey {
    reg: u8,
    start_if_end: Option<u8>,
}

/// Path-local completion proof carried to `WrapTerm::Return` blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExhaustedProof {
    /// Controlling branch proved input length `<= 0` (unreachable for positive
    /// caller lengths admitted by `normalize_cart_rom_device_address`).
    ZeroInput(LenKey),
    /// Path executed `osPiStartDma` (satisfies 1-shot wrappers only; NOT
    /// sufficient for chunked loops, which must prove `RemZero`).
    DmaDone,
    /// Shared epilogue reached from both `ZeroInput(k)` and `DmaDone`.
    ZeroInputOrDmaDone(LenKey),
    /// Controlling branch proved post-DMA reduced remainder `Rem { reduced: true }`
    /// reached `<= 0` (exact `0` because every chunk satisfies `0 < chunk <= rem`).
    RemZero(LenKey, ChunkStep),
    /// Shared epilogue reached from both `ZeroInput(k)` and `RemZero(k, step)`.
    ZeroInputOrRemZero(LenKey, ChunkStep),
}

impl ExhaustedProof {
    fn join(a: Option<Self>, b: Option<Self>) -> Option<Self> {
        use ExhaustedProof::*;
        match (a?, b?) {
            (x, y) if x == y => Some(x),
            (ZeroInput(k), DmaDone) | (DmaDone, ZeroInput(k)) => Some(ZeroInputOrDmaDone(k)),
            (ZeroInput(k), ZeroInputOrDmaDone(k2)) | (ZeroInputOrDmaDone(k2), ZeroInput(k))
                if k == k2 =>
            {
                Some(ZeroInputOrDmaDone(k))
            }
            (DmaDone, ZeroInputOrDmaDone(k)) | (ZeroInputOrDmaDone(k), DmaDone) => {
                Some(ZeroInputOrDmaDone(k))
            }
            (ZeroInput(k1), RemZero(k2, s))
            | (RemZero(k2, s), ZeroInput(k1))
            | (ZeroInput(k1), ZeroInputOrRemZero(k2, s))
            | (ZeroInputOrRemZero(k2, s), ZeroInput(k1))
                if k1 == k2 =>
            {
                Some(ZeroInputOrRemZero(k1, s))
            }
            (RemZero(k1, s1), ZeroInputOrRemZero(k2, s2))
            | (ZeroInputOrRemZero(k2, s2), RemZero(k1, s1))
                if k1 == k2 && s1 == s2 =>
            {
                Some(ZeroInputOrRemZero(k1, s1))
            }
            _ => None,
        }
    }
}

/// Identifies the exact value being compared against a chunk cap (`rem <= cap`
/// vs `rem >= cap`), carrying `rem_step: Some(step)` when derived from a
/// loop-reduced `Rem` and `None` when derived from an unreduced entry `Arg`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum RemSubject {
    Arg {
        reg: u8,
        rem_step: Option<ChunkStep>,
    },
    EndMinusStart {
        start: u8,
        end: u8,
        rem_step: Option<ChunkStep>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CmpKind {
    /// `tested < bound`
    LtConst,
    /// `bound < tested` (i.e. `tested > bound`)
    GtConst,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ClampSlot {
    Reg(u8),
    Stack(i32),
}

/// Identifies the exact merge site and storage slot where a verified
/// `min(rem, cap)` chunk value was synthesized.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ClampOrigin {
    merge_block: usize,
    slot: ClampSlot,
}

/// The exact verified `min(rem, cap)` chunk step advancing cursors and reducing
/// remaining byte count in a chunked DMA loop. Both `dev` and `dram` cursors,
/// the DMA `nbytes` argument, and the loop's remainder reduction must all agree
/// on this single verified step (no fixed-constant underflow steps).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ChunkStep {
    reg: u8,
    is_end: bool,
    cap: u32,
    origin: ClampOrigin,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WrapVal {
    Bottom,
    Const(u32),
    Stack(i32),
    Arg(u8),
    /// Bytes transferred since the zero-offset entry, before adding a base.
    Offset {
        step: ChunkStep,
        stepped: bool,
    },
    /// `stepped == true` means this cursor has already been advanced ONCE since
    /// the preceding `osPiStartDma` call; advancing again before the next DMA
    /// call yields `Unknown` so double-advances per loop iteration are rejected.
    Cursor {
        base: u8,
        step: ChunkStep,
        stepped: bool,
    },
    EndMinusStart {
        start: u8,
        end: u8,
    },
    /// Result of comparing a remaining-length subject against a chunk cap via
    /// `slti`/`sltiu`/`slt`/`sltu`. `tested_regs` tracks GPRs still guaranteed
    /// equal to the compared value.
    Cmp {
        subject: RemSubject,
        bound: u32,
        kind: CmpKind,
        tested_regs: u32,
    },
    /// Result of testing whether an input length or reduced remainder is `<= 0`
    /// via `slti`/`sltiu $p, $r, 1` (`zero_when_true: true`) or
    /// `slt`/`sltu $p, $zero, $r` (`zero_when_true: false`).
    CmpZero {
        proof: ExhaustedProof,
        zero_when_true: bool,
    },
    /// Verified `min(rem, cap)` chunk size synthesized at a controlling
    /// min-clamp branch merge (`origin`), passed to `osPiStartDma` and added to
    /// cursors / subtracted from remainder. `rem_step` records the exact
    /// reduction step carried by the `Rem` that fed the clamp (`None` on the
    /// initial unreduced `Arg` iteration).
    Chunk {
        reg: u8,
        cap: u32,
        origin: ClampOrigin,
        rem_step: Option<ChunkStep>,
    },
    /// Remaining length tracked across loop iterations; `step` is the exact
    /// verified `ChunkStep` that reduced it on every backedge, and
    /// `reduced == true` means it was already reduced ONCE since the preceding
    /// `osPiStartDma` call.
    Rem {
        reg: u8,
        step: ChunkStep,
        reduced: bool,
    },
    ChunkEndMinusStart {
        start: u8,
        end: u8,
        cap: u32,
        origin: ClampOrigin,
        rem_step: Option<ChunkStep>,
    },
    RemEndMinusStart {
        start: u8,
        end: u8,
        step: ChunkStep,
        reduced: bool,
    },
    Unknown,
}

/// Path-local guard established by a controlling branch testing a `WrapVal::Cmp`
/// against a valid chunk cap. Only a merge whose incoming edges pair matching
/// `Le` (with the tested remainder) and `Ge` (with `Const(cap)`) from the exact
/// same `branch_block` synthesizes a verified `Chunk`.
#[derive(Clone, Debug, PartialEq, Eq)]
enum RemGuard {
    Le {
        branch_block: usize,
        subject: RemSubject,
        cap: u32,
        regs: u32,
        stack_slots: BTreeSet<i32>,
    },
    Ge {
        branch_block: usize,
        subject: RemSubject,
        cap: u32,
    },
}

impl RemGuard {
    fn key(&self) -> (usize, RemSubject, u32) {
        match *self {
            RemGuard::Le {
                branch_block,
                subject,
                cap,
                ..
            }
            | RemGuard::Ge {
                branch_block,
                subject,
                cap,
            } => (branch_block, subject, cap),
        }
    }

    fn join(a: &Option<Self>, b: &Option<Self>) -> Option<Self> {
        match (a, b) {
            (
                Some(RemGuard::Le {
                    branch_block: b1,
                    subject: s1,
                    cap: c1,
                    regs: r1,
                    stack_slots: st1,
                }),
                Some(RemGuard::Le {
                    branch_block: b2,
                    subject: s2,
                    cap: c2,
                    regs: r2,
                    stack_slots: st2,
                }),
            ) if b1 == b2 && s1 == s2 && c1 == c2 => {
                let regs = r1 & r2;
                let stack_slots: BTreeSet<i32> = st1.intersection(st2).copied().collect();
                if regs == 0 && stack_slots.is_empty() {
                    None
                } else {
                    Some(RemGuard::Le {
                        branch_block: *b1,
                        subject: *s1,
                        cap: *c1,
                        regs,
                        stack_slots,
                    })
                }
            }
            (
                Some(RemGuard::Ge {
                    branch_block: b1,
                    subject: s1,
                    cap: c1,
                }),
                Some(RemGuard::Ge {
                    branch_block: b2,
                    subject: s2,
                    cap: c2,
                }),
            ) if b1 == b2 && s1 == s2 && c1 == c2 => Some(RemGuard::Ge {
                branch_block: *b1,
                subject: *s1,
                cap: *c1,
            }),
            _ => None,
        }
    }
}

fn rem_subject_of(val: WrapVal) -> Option<RemSubject> {
    match val {
        WrapVal::Arg(reg) => Some(RemSubject::Arg {
            reg,
            rem_step: None,
        }),
        WrapVal::Rem { reg, step, .. } => Some(RemSubject::Arg {
            reg,
            rem_step: Some(step),
        }),
        WrapVal::EndMinusStart { start, end } => Some(RemSubject::EndMinusStart {
            start,
            end,
            rem_step: None,
        }),
        WrapVal::RemEndMinusStart {
            start, end, step, ..
        } => Some(RemSubject::EndMinusStart {
            start,
            end,
            rem_step: Some(step),
        }),
        _ => None,
    }
}

fn is_valid_lt_bound(bound: u32) -> bool {
    is_chunk_cap(bound) || (bound > 1 && is_chunk_cap(bound - 1))
}

fn is_valid_gt_bound(bound: u32) -> bool {
    is_chunk_cap(bound) || is_chunk_cap(bound.wrapping_add(1))
}

fn cap_from_lt_bound(bound: u32) -> Option<u32> {
    if is_chunk_cap(bound) {
        Some(bound)
    } else if bound > 1 && is_chunk_cap(bound - 1) {
        Some(bound - 1)
    } else {
        None
    }
}

fn cap_from_gt_bound(bound: u32) -> Option<u32> {
    if is_chunk_cap(bound) {
        Some(bound)
    } else if is_chunk_cap(bound.wrapping_add(1)) {
        Some(bound.wrapping_add(1))
    } else {
        None
    }
}

fn is_chunk_cap(c: u32) -> bool {
    c > 0 && c <= MAX_CHUNK_CAP_BYTES && c.is_multiple_of(4)
}

impl WrapVal {
    /// Strict join used for combining forward edges together or combining
    /// backedges together. Never promotes `(Arg, Rem)` or `(Arg, Cursor)` and
    /// never synthesizes `Chunk` from `(Arg|Rem, Const)`.
    fn join_strict(self, other: Self) -> Self {
        use WrapVal::*;
        match (self, other) {
            (Bottom, x) | (x, Bottom) => x,
            (a, b) if a == b => a,
            (
                Cmp {
                    subject: s1,
                    bound: b1,
                    kind: k1,
                    tested_regs: r1,
                },
                Cmp {
                    subject: s2,
                    bound: b2,
                    kind: k2,
                    tested_regs: r2,
                },
            ) if s1 == s2 && b1 == b2 && k1 == k2 => {
                let regs = r1 & r2;
                if regs != 0 {
                    Cmp {
                        subject: s1,
                        bound: b1,
                        kind: k1,
                        tested_regs: regs,
                    }
                } else {
                    Unknown
                }
            }
            _ => Unknown,
        }
    }

    /// Asymmetric loop-header join combining the joined forward-entry state
    /// (`self`) with the joined backedge state (`back`). Only promotes an
    /// entry `Arg`/`EndMinusStart` to a loop-carried `Rem`/`Cursor` when every
    /// backedge already completed its single post-DMA step (`reduced: true` /
    /// `stepped: true`).
    fn join_loop_header(self, back: Self) -> Self {
        use WrapVal::*;
        match (self, back) {
            (Const(0), Offset { stepped: true, .. }) => back,
            (
                Arg(l),
                Rem {
                    reg: l2,
                    step,
                    reduced: true,
                },
            ) if l == l2 => Rem {
                reg: l,
                step,
                reduced: true,
            },
            (
                EndMinusStart { start, end },
                RemEndMinusStart {
                    start: s2,
                    end: e2,
                    step,
                    reduced: true,
                },
            ) if start == s2 && end == e2 => RemEndMinusStart {
                start,
                end,
                step,
                reduced: true,
            },
            (
                Arg(p),
                Cursor {
                    base: p2,
                    step,
                    stepped: true,
                },
            ) if p == p2 => Cursor {
                base: p,
                step,
                stepped: true,
            },
            _ => self.join_strict(back),
        }
    }

    fn reset_after_dma_call(self) -> Self {
        match self {
            WrapVal::Offset { step, .. } => WrapVal::Offset {
                step,
                stepped: false,
            },
            WrapVal::Cursor { base, step, .. } => WrapVal::Cursor {
                base,
                step,
                stepped: false,
            },
            WrapVal::Rem { reg, step, .. } => WrapVal::Rem {
                reg,
                step,
                reduced: false,
            },
            WrapVal::RemEndMinusStart {
                start, end, step, ..
            } => WrapVal::RemEndMinusStart {
                start,
                end,
                step,
                reduced: false,
            },
            // Pre-DMA zero comparisons cannot prove post-DMA remainder exhaustion.
            WrapVal::CmpZero { .. } => WrapVal::Unknown,
            other => other,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WrapState {
    regs: [WrapVal; 32],
    stack: BTreeMap<i32, WrapVal>,
    /// Equivalence classes of GPRs guaranteed to hold the exact same 32-bit
    /// runtime value on all paths reaching this state (`copy_of[r]` always has
    /// bit `r` set).
    copy_of: [u32; 32],
    /// Path-local `rem <= cap` / `rem >= cap` guard from a controlling branch.
    rem_guard: Option<RemGuard>,
    /// Path-local transfer-completion / remainder-exhaustion proof checked at
    /// every reachable `WrapTerm::Return` block.
    exit_proof: Option<ExhaustedProof>,
    /// True once any stack address (`&local` / `$sp + imm`) has been
    /// materialized outside `$sp` or stored to memory. Any subsequent helper
    /// call could alias arbitrary frame slots and must clear tracked stack.
    stack_addr_escaped: bool,
    /// Minimum frame-relative byte offset of any stack address escaped outside
    /// `$sp` via a known constant offset (`$sp + imm`), or `Some(i32::MIN)` if
    /// an unknown/non-constant stack-derived address escaped. Checked at every
    /// `jal` call so no escaped wrapper pointer can ever lie below the callee's
    /// entry `$sp` (proving the callee's private frame `[callee_sp, 0)` is
    /// unaliased).
    min_escaped_stack_offset: Option<i32>,
    /// Bitmask of GPRs (excluding `$zero` and `$sp`) that may still hold a
    /// stack-derived pointer whose exact frame offset was lost (e.g., via a CFG
    /// join of distinct `WrapVal::Stack(_)` offsets or across `clobber_call`).
    /// Reading any register in this mask in a non-copy operation forces
    /// `min_escaped_stack_offset = Some(i32::MIN)` so subsequent arithmetic
    /// cannot craft an untracked below-`$sp` address.
    maybe_stack_regs: u32,
    /// Frame-relative stack slot offsets that previously held a
    /// `WrapVal::Stack(_)` before being widened/dropped (join, partial
    /// overwrite, or `clear_stack`). Reloading from one of these slots (or from
    /// an unknown base while non-empty) marks the destination in `maybe_stack_regs`.
    maybe_stack_slots: BTreeSet<i32>,
    /// Constant global addresses that received a `WrapVal::Stack(_)` store.
    maybe_stack_globals: BTreeSet<u32>,
    /// True once a `WrapVal::Stack(_)` is stored via an unknown base address
    /// that may alias either stack or global memory.
    stack_ptr_in_unknown_mem: bool,
    /// Like `stack_ptr_in_unknown_mem`, excluding stores the trust-bearing
    /// `osRecvMesg` call tree may perform (see `CalleeState::thread_global_trust`).
    stack_ptr_in_untrusted_mem: bool,
    /// True once a `WrapVal::Stack(_)` may have been stored into unknown
    /// global/non-stack memory (e.g., `osPiStartDma` enqueueing `&ioMesg` into
    /// the global PI queue without writing unrelated wrapper stack locals).
    stack_ptr_in_unknown_global: bool,
}

impl WrapState {
    fn entry() -> Self {
        let mut regs = [WrapVal::Unknown; 32];
        regs[0] = WrapVal::Const(0);
        for reg in 4..=7 {
            regs[reg] = WrapVal::Arg(reg as u8);
        }
        regs[29] = WrapVal::Stack(0);
        let mut copy_of = [0u32; 32];
        for (idx, mask) in copy_of.iter_mut().enumerate() {
            *mask = 1u32 << idx;
        }
        Self {
            regs,
            stack: BTreeMap::new(),
            copy_of,
            rem_guard: None,
            exit_proof: None,
            stack_addr_escaped: false,
            min_escaped_stack_offset: None,
            maybe_stack_regs: 0,
            maybe_stack_slots: BTreeSet::new(),
            maybe_stack_globals: BTreeSet::new(),
            stack_ptr_in_unknown_mem: false,
            stack_ptr_in_untrusted_mem: false,
            stack_ptr_in_unknown_global: false,
        }
    }

    fn has_any_stack_ptr_slot(&self) -> bool {
        self.stack_ptr_in_unknown_mem
            || self.stack_ptr_in_unknown_global
            || !self.maybe_stack_slots.is_empty()
            || !self.maybe_stack_globals.is_empty()
            || self.stack.values().any(|v| matches!(v, WrapVal::Stack(_)))
    }

    /// True if a `WrapVal::Stack(_)` was stored to a location potentially
    /// reachable through a non-`$sp`-derived pointer (global memory, unknown
    /// base, or caller-frame slot `>= 0`). A pointer not derived from `$sp`
    /// (`!maybe_stack_regs`) cannot alias the wrapper's freshly allocated local
    /// frame (`slot < 0`).
    fn has_non_local_stack_ptr_slot(&self) -> bool {
        self.stack_ptr_in_unknown_mem
            || self.stack_ptr_in_unknown_global
            || !self.maybe_stack_globals.is_empty()
            || self.maybe_stack_slots.iter().any(|&slot| slot >= 0)
            || self
                .stack
                .iter()
                .any(|(&slot, v)| slot >= 0 && matches!(v, WrapVal::Stack(_)))
    }

    fn range_may_overlap_stack_ptr_slot(&self, addr: i32, width: i32) -> bool {
        if self.stack_ptr_in_unknown_mem {
            return true;
        }
        let overlaps = |slot: i32| {
            let slot_end = slot.saturating_add(4);
            let addr_end = addr.saturating_add(width);
            addr < slot_end && addr_end > slot
        };
        self.maybe_stack_slots.iter().copied().any(overlaps)
            || self
                .stack
                .iter()
                .any(|(&slot, v)| matches!(v, WrapVal::Stack(_)) && overlaps(slot))
    }

    fn detach_reg_aliases(&mut self, reg: usize) {
        let bit = 1u32 << reg;
        let old_group = self.copy_of[reg];
        if old_group != bit {
            let remaining = old_group & !bit;
            let mut bits = remaining;
            while bits != 0 {
                let b = bits.trailing_zeros() as usize;
                self.copy_of[b] = remaining;
                bits &= bits - 1;
            }
            self.copy_of[reg] = bit;
        }
        for slot in &mut self.regs {
            if let WrapVal::Cmp { tested_regs, .. } = slot {
                *tested_regs &= !bit;
            }
        }
        for slot in self.stack.values_mut() {
            if let WrapVal::Cmp { tested_regs, .. } = slot {
                *tested_regs &= !bit;
            }
        }
        if let Some(RemGuard::Le { regs, .. }) = &mut self.rem_guard {
            *regs &= !bit;
        }
    }

    fn set_reg(&mut self, reg: usize, value: WrapVal) {
        if reg == 0 {
            return;
        }
        self.detach_reg_aliases(reg);
        self.maybe_stack_regs &= !(1u32 << reg);
        if reg != 29 && matches!(value, WrapVal::Stack(_)) {
            self.stack_addr_escaped = true;
        }
        self.regs[reg] = value;
    }

    fn move_reg(&mut self, dst: usize, src: usize) {
        if dst == 0 || dst == src {
            return;
        }
        if src == 0 {
            self.set_reg(dst, WrapVal::Const(0));
            return;
        }
        let value = self.regs[src];
        self.detach_reg_aliases(dst);
        if (self.maybe_stack_regs & (1u32 << src)) != 0 {
            self.maybe_stack_regs |= 1u32 << dst;
        } else {
            self.maybe_stack_regs &= !(1u32 << dst);
        }
        if dst != 29 && matches!(value, WrapVal::Stack(_)) {
            self.stack_addr_escaped = true;
        }
        self.regs[dst] = value;
        let src_bit = 1u32 << src;
        let dst_bit = 1u32 << dst;
        let group = self.copy_of[src] | dst_bit;
        let mut bits = group;
        while bits != 0 {
            let b = bits.trailing_zeros() as usize;
            self.copy_of[b] = group;
            bits &= bits - 1;
        }
        for slot in &mut self.regs {
            if let WrapVal::Cmp { tested_regs, .. } = slot {
                if (*tested_regs & src_bit) != 0 {
                    *tested_regs |= dst_bit;
                }
            }
        }
        for slot in self.stack.values_mut() {
            if let WrapVal::Cmp { tested_regs, .. } = slot {
                if (*tested_regs & src_bit) != 0 {
                    *tested_regs |= dst_bit;
                }
            }
        }
        if let Some(RemGuard::Le { regs, .. }) = &mut self.rem_guard {
            if (*regs & src_bit) != 0 {
                *regs |= dst_bit;
            }
        }
    }

    fn join_strict(&self, other: &Self) -> Self {
        let mut regs = [WrapVal::Bottom; 32];
        let mut maybe_stack_regs = self.maybe_stack_regs | other.maybe_stack_regs;
        let mut maybe_stack_slots: BTreeSet<i32> = self
            .maybe_stack_slots
            .union(&other.maybe_stack_slots)
            .copied()
            .collect();
        let mut lost_sp = false;
        for (idx, slot) in regs.iter_mut().enumerate() {
            let merged = self.regs[idx].join_strict(other.regs[idx]);
            if (matches!(self.regs[idx], WrapVal::Stack(_))
                || matches!(other.regs[idx], WrapVal::Stack(_)))
                && !matches!(merged, WrapVal::Stack(_))
            {
                if idx == 29 {
                    lost_sp = true;
                } else if idx != 0 {
                    maybe_stack_regs |= 1u32 << idx;
                }
            }
            *slot = merged;
        }
        regs[0] = WrapVal::Const(0);
        maybe_stack_regs &= !1u32;
        let mut stack = BTreeMap::new();
        for (&offset, &left) in &self.stack {
            if let Some(&right) = other.stack.get(&offset) {
                let merged = left.join_strict(right);
                if (matches!(left, WrapVal::Stack(_)) || matches!(right, WrapVal::Stack(_)))
                    && !matches!(merged, WrapVal::Stack(_))
                {
                    maybe_stack_slots.insert(offset);
                }
                if merged != WrapVal::Unknown {
                    stack.insert(offset, merged);
                }
            } else if matches!(left, WrapVal::Stack(_)) {
                maybe_stack_slots.insert(offset);
            }
        }
        for (&offset, &right) in &other.stack {
            if !self.stack.contains_key(&offset) && matches!(right, WrapVal::Stack(_)) {
                maybe_stack_slots.insert(offset);
            }
        }
        let mut copy_of = [0u32; 32];
        for (idx, slot) in copy_of.iter_mut().enumerate() {
            *slot = (self.copy_of[idx] & other.copy_of[idx]) | (1u32 << idx);
        }
        let min_escaped_stack_offset = if lost_sp {
            Some(i32::MIN)
        } else {
            match (self.min_escaped_stack_offset, other.min_escaped_stack_offset) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            }
        };
        Self {
            regs,
            stack,
            copy_of,
            rem_guard: RemGuard::join(&self.rem_guard, &other.rem_guard),
            exit_proof: ExhaustedProof::join(self.exit_proof, other.exit_proof),
            stack_addr_escaped: self.stack_addr_escaped || other.stack_addr_escaped || lost_sp,
            min_escaped_stack_offset,
            maybe_stack_regs,
            maybe_stack_slots,
            maybe_stack_globals: self
                .maybe_stack_globals
                .union(&other.maybe_stack_globals)
                .copied()
                .collect(),
            stack_ptr_in_unknown_mem: self.stack_ptr_in_unknown_mem
                || other.stack_ptr_in_unknown_mem,
            stack_ptr_in_untrusted_mem: self.stack_ptr_in_untrusted_mem
                || other.stack_ptr_in_untrusted_mem,
            stack_ptr_in_unknown_global: self.stack_ptr_in_unknown_global
                || other.stack_ptr_in_unknown_global,
        }
    }

    fn join_loop_header(&self, back: &Self) -> Self {
        let mut regs = [WrapVal::Bottom; 32];
        let mut maybe_stack_regs = self.maybe_stack_regs | back.maybe_stack_regs;
        let mut maybe_stack_slots: BTreeSet<i32> = self
            .maybe_stack_slots
            .union(&back.maybe_stack_slots)
            .copied()
            .collect();
        let mut lost_sp = false;
        for (idx, slot) in regs.iter_mut().enumerate() {
            let merged = self.regs[idx].join_loop_header(back.regs[idx]);
            if (matches!(self.regs[idx], WrapVal::Stack(_))
                || matches!(back.regs[idx], WrapVal::Stack(_)))
                && !matches!(merged, WrapVal::Stack(_))
            {
                if idx == 29 {
                    lost_sp = true;
                } else if idx != 0 {
                    maybe_stack_regs |= 1u32 << idx;
                }
            }
            *slot = merged;
        }
        regs[0] = WrapVal::Const(0);
        maybe_stack_regs &= !1u32;
        let mut stack = BTreeMap::new();
        for (&offset, &left) in &self.stack {
            if let Some(&right) = back.stack.get(&offset) {
                let merged = left.join_loop_header(right);
                if (matches!(left, WrapVal::Stack(_)) || matches!(right, WrapVal::Stack(_)))
                    && !matches!(merged, WrapVal::Stack(_))
                {
                    maybe_stack_slots.insert(offset);
                }
                if merged != WrapVal::Unknown {
                    stack.insert(offset, merged);
                }
            } else if matches!(left, WrapVal::Stack(_)) {
                maybe_stack_slots.insert(offset);
            }
        }
        for (&offset, &right) in &back.stack {
            if !self.stack.contains_key(&offset) && matches!(right, WrapVal::Stack(_)) {
                maybe_stack_slots.insert(offset);
            }
        }
        let mut copy_of = [0u32; 32];
        for (idx, slot) in copy_of.iter_mut().enumerate() {
            *slot = (self.copy_of[idx] & back.copy_of[idx]) | (1u32 << idx);
        }
        let min_escaped_stack_offset = if lost_sp {
            Some(i32::MIN)
        } else {
            match (self.min_escaped_stack_offset, back.min_escaped_stack_offset) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            }
        };
        Self {
            regs,
            stack,
            copy_of,
            rem_guard: None,
            exit_proof: None,
            stack_addr_escaped: self.stack_addr_escaped || back.stack_addr_escaped || lost_sp,
            min_escaped_stack_offset,
            maybe_stack_regs,
            maybe_stack_slots,
            maybe_stack_globals: self
                .maybe_stack_globals
                .union(&back.maybe_stack_globals)
                .copied()
                .collect(),
            stack_ptr_in_unknown_mem: self.stack_ptr_in_unknown_mem
                || back.stack_ptr_in_unknown_mem,
            stack_ptr_in_untrusted_mem: self.stack_ptr_in_untrusted_mem
                || back.stack_ptr_in_untrusted_mem,
            stack_ptr_in_unknown_global: self.stack_ptr_in_unknown_global
                || back.stack_ptr_in_unknown_global,
        }
    }

    fn stack_word(&self, offset: i32) -> WrapVal {
        let WrapVal::Stack(sp) = self.regs[29] else {
            return WrapVal::Unknown;
        };
        let Some(slot) = sp.checked_add(offset) else {
            return WrapVal::Unknown;
        };
        self.stack_word_at_frame_offset(slot)
    }

    fn stack_word_at_frame_offset(&self, slot: i32) -> WrapVal {
        if slot.rem_euclid(4) != 0 {
            return WrapVal::Unknown;
        }
        self.stack.get(&slot).copied().unwrap_or(WrapVal::Unknown)
    }

    /// On a taken BGTZ backedge, rem - min(rem, cap) > 0 implies the
    /// transferred chunk was exactly cap. The delay slot still needs its
    /// symbolic chunk for the last cursor update.
    fn restore_loop_cap(&mut self, tested: WrapVal) {
        let WrapVal::Rem { step, reduced: true, .. } = tested else {
            return;
        };
        let ClampSlot::Reg(reg) = step.origin.slot else {
            return;
        };
        let reg = usize::from(reg);
        if matches!(step_from_addend(self.regs[reg]), Some((chunk, _)) if chunk == step) {
            self.set_reg(reg, WrapVal::Const(step.cap));
        }
    }

    fn reset_stepped_after_dma_call(&mut self) {
        for slot in &mut self.regs {
            *slot = slot.reset_after_dma_call();
        }
        for slot in self.stack.values_mut() {
            *slot = slot.reset_after_dma_call();
        }
        self.rem_guard = None;
        self.exit_proof = Some(ExhaustedProof::DmaDone);
    }

    fn clear_stack(&mut self) {
        for (&offset, &val) in &self.stack {
            if matches!(val, WrapVal::Stack(_)) {
                self.maybe_stack_slots.insert(offset);
            }
        }
        self.stack.clear();
        if let Some(RemGuard::Le { stack_slots, .. }) = &mut self.rem_guard {
            stack_slots.clear();
        }
    }

    fn clobber_call(
        &mut self,
        callee_arg_area_bytes: i32,
        is_dma_call: bool,
        summary: Option<&CalleeSummary>,
    ) {
        let dma_mb_reg = self.regs[4];
        // Clobber every register not proven preserved across verified callees
        // (`$s0..$s7` = 16..=23, `$sp` = 29, `$fp` = 30), including `$k0`, `$k1`, `$gp`, `$ra`.
        for reg in [
            1usize, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 24, 25, 26, 27, 28, 31,
        ] {
            if is_dma_call && reg == 2 {
                // `osPiStartDma` returns integer status `0` / `-1` in `$v0`, never a stack pointer.
                self.maybe_stack_regs &= !(1u32 << reg);
            } else if self.stack_addr_escaped || matches!(self.regs[reg], WrapVal::Stack(_)) {
                self.maybe_stack_regs |= 1u32 << reg;
            }
            self.detach_reg_aliases(reg);
            self.regs[reg] = WrapVal::Unknown;
        }
        if self.stack_addr_escaped {
            // Any callee (including `osPiStartDma`) may write into its o32
            // incoming argument home area `[cur_sp, cur_sp + callee_arg_area_bytes)`.
            if let WrapVal::Stack(sp) = self.regs[29] {
                if sp.rem_euclid(4) == 0 && callee_arg_area_bytes.rem_euclid(4) == 0 {
                    let mut off = 0i32;
                    while off < callee_arg_area_bytes {
                        if let Some(slot) = sp.checked_add(off) {
                            self.maybe_stack_slots.insert(slot);
                        } else {
                            self.stack_ptr_in_unknown_mem = true;
                            self.stack_ptr_in_untrusted_mem = true;
                            break;
                        }
                        off += 4;
                    }
                } else {
                    self.stack_ptr_in_unknown_mem = true;
                    self.stack_ptr_in_untrusted_mem = true;
                }
            } else {
                self.stack_ptr_in_unknown_mem = true;
                self.stack_ptr_in_untrusted_mem = true;
            }
            if is_dma_call {
                match dma_mb_reg {
                    WrapVal::Stack(io_off) if io_off.rem_euclid(4) == 0 => {
                        for step in 0..6i32 {
                            if let Some(slot) = io_off.checked_add(step * 4) {
                                self.maybe_stack_slots.insert(slot);
                            }
                        }
                        self.stack_ptr_in_unknown_global = true;
                    }
                    WrapVal::Const(_) => {
                        self.stack_ptr_in_unknown_global = true;
                    }
                    _ => {
                        self.stack_ptr_in_unknown_mem = true;
                        self.stack_ptr_in_untrusted_mem = true;
                    }
                }
            } else if summary.is_none_or(|s| {
                s.stored_arg_mask != 0
                    || s.may_clobber_caller_frame
                    || s.may_write_unproven_ptr
                    || s.may_store_nonconst_nonprivate
            }) {
                self.stack_ptr_in_unknown_mem = true;
                if summary.is_none_or(|s| s.trusted_global_words.is_none()) {
                    self.stack_ptr_in_untrusted_mem = true;
                }
            }
            self.clear_stack();
            return;
        }
        // Without an escaped stack pointer, MIPS o32 permits a callee to write
        // its own incoming argument area (`$sp + 0 .. $sp + arg_area_bytes`)
        // and below `$sp`, while preserving the caller's saved frame locals.
        if let WrapVal::Stack(sp) = self.regs[29] {
            if let Some(preserved_floor) = sp.checked_add(callee_arg_area_bytes) {
                for (&offset, &v) in &self.stack {
                    if offset < preserved_floor && matches!(v, WrapVal::Stack(_)) {
                        self.maybe_stack_slots.insert(offset);
                    }
                }
                self.stack.retain(|&offset, _| offset >= preserved_floor);
                if let Some(RemGuard::Le { stack_slots, .. }) = &mut self.rem_guard {
                    stack_slots.retain(|&offset| offset >= preserved_floor);
                }
            } else {
                self.clear_stack();
            }
        } else {
            self.clear_stack();
        }
    }

    fn invalidate_stack_range(&mut self, start: i32, byte_len: i32) {
        let Some(end) = start.checked_add(byte_len) else {
            self.clear_stack();
            return;
        };
        for (&slot, &v) in &self.stack {
            if !(slot + 4 <= start || slot >= end) && matches!(v, WrapVal::Stack(_)) {
                self.maybe_stack_slots.insert(slot);
            }
        }
        self.stack
            .retain(|&slot, _| slot + 4 <= start || slot >= end);
        if let Some(RemGuard::Le { stack_slots, .. }) = &mut self.rem_guard {
            stack_slots.retain(|&slot| slot + 4 <= start || slot >= end);
        }
    }

    fn apply_store_invalidation(&mut self, base: WrapVal, imm: i32, align_mask: i32, width: i32) {
        match base {
            WrapVal::Stack(sp) => {
                if let Some(slot) = sp.checked_add(imm) {
                    self.invalidate_stack_range(slot & align_mask, width);
                } else {
                    self.clear_stack();
                }
            }
            WrapVal::Const(_) => {}
            _ => self.clear_stack(),
        }
    }
}

#[derive(Clone, Debug)]
enum WrapTerm {
    Fallthrough(usize),
    Jump(usize),
    Branch {
        target: usize,
        fallthrough: usize,
        likely: bool,
    },
    Call {
        target_va: u32,
        next: usize,
    },
    Return,
    /// Non-returning compiler divide-by-zero/overflow guard (`break 6` / `break 7`)
    /// inside a uniquely recognized `osRecvMesg` body.
    AbortTrap,
}

#[derive(Clone, Debug)]
struct WrapBlock {
    start: usize,
    /// Exclusive word index, including the delay slot for control terminators.
    end: usize,
    term: WrapTerm,
}

struct WrapCfg {
    blocks: Vec<WrapBlock>,
    by_start: BTreeMap<usize, usize>,
    dma_call_pc: u32,
    /// `(pred, succ)` edges where `succ` dominates `pred` in the CFG.
    natural_backedges: BTreeSet<(usize, usize)>,
    /// Subset of `natural_backedges` that are genuine DMA-loop backedges:
    /// `succ` dominates both `pred` and `dma_call_block`, and every path from
    /// `succ` to `pred` passes through `dma_call_block`.
    dma_loop_backedges: BTreeSet<(usize, usize)>,
    /// Blocks in the strongly-connected DMA loop containing `dma_call_block`.
    dma_loop_blocks: BTreeSet<usize>,
}

fn block_successors(block: &WrapBlock, by_start: &BTreeMap<usize, usize>) -> Vec<usize> {
    let mut succs = Vec::new();
    match block.term {
        WrapTerm::Fallthrough(t) | WrapTerm::Jump(t) | WrapTerm::Call { next: t, .. } => {
            if let Some(&idx) = by_start.get(&t) {
                succs.push(idx);
            }
        }
        WrapTerm::Branch {
            target,
            fallthrough,
            ..
        } => {
            if let Some(&idx) = by_start.get(&target) {
                succs.push(idx);
            }
            if let Some(&idx) = by_start.get(&fallthrough) {
                succs.push(idx);
            }
        }
        WrapTerm::Return | WrapTerm::AbortTrap => {}
    }
    succs
}

fn compute_dominators(blocks: &[WrapBlock], by_start: &BTreeMap<usize, usize>) -> Vec<BTreeSet<usize>> {
    let n = blocks.len();
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (idx, block) in blocks.iter().enumerate() {
        for succ in block_successors(block, by_start) {
            preds[succ].push(idx);
        }
    }
    let all_blocks: BTreeSet<usize> = (0..n).collect();
    let mut dom: Vec<BTreeSet<usize>> = vec![all_blocks; n];
    if n == 0 {
        return dom;
    }
    dom[0] = BTreeSet::from([0usize]);
    let mut changed = true;
    while changed {
        changed = false;
        for b in 1..n {
            if preds[b].is_empty() {
                continue;
            }
            let mut iter = preds[b].iter();
            let first = *iter.next().unwrap();
            let mut next_dom = dom[first].clone();
            for &p in iter {
                next_dom.retain(|node| dom[p].contains(node));
            }
            next_dom.insert(b);
            if next_dom != dom[b] {
                dom[b] = next_dom;
                changed = true;
            }
        }
    }
    dom
}

fn reachable_without_dma(
    blocks: &[WrapBlock],
    by_start: &BTreeMap<usize, usize>,
    dma_call_block: usize,
    start: usize,
) -> BTreeSet<usize> {
    let mut visited = BTreeSet::new();
    let mut queue = VecDeque::from([start]);
    while let Some(b) = queue.pop_front() {
        if !visited.insert(b) {
            continue;
        }
        if b == dma_call_block {
            continue;
        }
        for succ in block_successors(&blocks[b], by_start) {
            if !visited.contains(&succ) {
                queue.push_back(succ);
            }
        }
    }
    visited
}

fn is_non_eret_trap_instruction(inst: &Instruction) -> bool {
    matches!(
        inst,
        Instruction::Unknown { .. }
            | Instruction::ReservedCop0 { .. }
            | Instruction::ReservedCop1 { .. }
            | Instruction::Syscall { .. }
            | Instruction::Break { .. }
            | Instruction::Tge { .. }
            | Instruction::Tgeu { .. }
            | Instruction::Tlt { .. }
            | Instruction::Tltu { .. }
            | Instruction::Teq { .. }
            | Instruction::Tne { .. }
            | Instruction::Tgei { .. }
            | Instruction::Tgeiu { .. }
            | Instruction::Tlti { .. }
            | Instruction::Tltiu { .. }
            | Instruction::Teqi { .. }
            | Instruction::Tnei { .. }
    )
}

fn is_exception_or_trap_instruction(inst: &Instruction) -> bool {
    matches!(inst, Instruction::Eret) || is_non_eret_trap_instruction(inst)
}

fn is_valid_delay_slot(word: u32) -> bool {
    let inst = decode(word);
    !is_exception_or_trap_instruction(&inst)
        && !inst.is_prohibited_in_delay_slot()
        && matches!(classify_control(word), ControlOp::Plain)
}

fn target_word_index(target_va: u32, entry_va: u32, word_count: usize) -> Option<usize> {
    let diff = target_va.checked_sub(entry_va)?;
    if !diff.is_multiple_of(4) {
        return None;
    }
    let idx = (diff / 4) as usize;
    (idx < word_count).then_some(idx)
}

fn build_wrapper_cfg(
    window: &[u32],
    entry_va: u32,
    os_pi_start_dma: u32,
) -> Option<WrapCfg> {
    if window.is_empty() {
        return None;
    }
    let mut worklist = VecDeque::from([0usize]);
    let mut leaders = BTreeSet::from([0usize]);
    let mut raw_blocks = BTreeMap::<usize, (usize, WrapTerm)>::new();
    let mut dma_call_pcs = BTreeSet::new();
    let mut saw_return = false;

    while let Some(start) = worklist.pop_front() {
        if raw_blocks.contains_key(&start) {
            continue;
        }
        let mut cursor = start;
        loop {
            if cursor >= window.len() {
                return None;
            }
            let word = window[cursor];
            let decoded = decode(word);
            if is_exception_or_trap_instruction(&decoded) {
                return None;
            }
            let pc = entry_va.wrapping_add((cursor as u32).wrapping_mul(4));
            if pc == os_pi_start_dma {
                return None;
            }
            let term = match classify_control(word) {
                ControlOp::Plain => {
                    cursor += 1;
                    if leaders.contains(&cursor) {
                        Some((cursor, WrapTerm::Fallthrough(cursor)))
                    } else {
                        None
                    }
                }
                ControlOp::Eret | ControlOp::Trap | ControlOp::Invalid { .. } => return None,
                ControlOp::Jalr { .. } => return None,
                ControlOp::Jr { rs } => {
                    if rs != 31 {
                        return None;
                    }
                    let delay = window.get(cursor + 1).copied()?;
                    if !is_valid_delay_slot(delay) {
                        return None;
                    }
                    saw_return = true;
                    Some((cursor + 2, WrapTerm::Return))
                }
                ControlOp::J { target } => {
                    let delay = window.get(cursor + 1).copied()?;
                    if !is_valid_delay_slot(delay) {
                        return None;
                    }
                    let target_va = ((pc.wrapping_add(4)) & 0xf000_0000) | (target << 2);
                    let target_idx = target_word_index(target_va, entry_va, window.len())?;
                    Some((cursor + 2, WrapTerm::Jump(target_idx)))
                }
                ControlOp::UnconditionalBranch { target } => {
                    let delay = window.get(cursor + 1).copied()?;
                    if !is_valid_delay_slot(delay) {
                        return None;
                    }
                    let target_va = pc.wrapping_add(4).wrapping_add(target.wrapping_mul(4));
                    let target_idx = target_word_index(target_va, entry_va, window.len())?;
                    Some((cursor + 2, WrapTerm::Jump(target_idx)))
                }
                ControlOp::UntakenBranch { likely, link } => {
                    if likely || link {
                        return None;
                    }
                    let delay = window.get(cursor + 1).copied()?;
                    if !is_valid_delay_slot(delay) {
                        return None;
                    }
                    let fallthrough_idx = cursor + 2;
                    if fallthrough_idx >= window.len() {
                        return None;
                    }
                    Some((cursor + 2, WrapTerm::Jump(fallthrough_idx)))
                }
                ControlOp::Branch { target, link } => {
                    if link {
                        return None;
                    }
                    let delay = window.get(cursor + 1).copied()?;
                    if !is_valid_delay_slot(delay) {
                        return None;
                    }
                    let target_va = pc.wrapping_add(4).wrapping_add(target.wrapping_mul(4));
                    let target_idx = target_word_index(target_va, entry_va, window.len())?;
                    let fallthrough_idx = cursor + 2;
                    if fallthrough_idx >= window.len() {
                        return None;
                    }
                    Some((
                        cursor + 2,
                        WrapTerm::Branch {
                            target: target_idx,
                            fallthrough: fallthrough_idx,
                            likely: false,
                        },
                    ))
                }
                ControlOp::BranchLikely { target, link } => {
                    if link {
                        return None;
                    }
                    let delay = window.get(cursor + 1).copied()?;
                    if !is_valid_delay_slot(delay) {
                        return None;
                    }
                    let target_va = pc.wrapping_add(4).wrapping_add(target.wrapping_mul(4));
                    let target_idx = target_word_index(target_va, entry_va, window.len())?;
                    let fallthrough_idx = cursor + 2;
                    if fallthrough_idx >= window.len() {
                        return None;
                    }
                    Some((
                        cursor + 2,
                        WrapTerm::Branch {
                            target: target_idx,
                            fallthrough: fallthrough_idx,
                            likely: true,
                        },
                    ))
                }
                ControlOp::Jal { target } => {
                    let delay = window.get(cursor + 1).copied()?;
                    if !is_valid_delay_slot(delay) {
                        return None;
                    }
                    let target_va = ((pc.wrapping_add(4)) & 0xf000_0000) | (target << 2);
                    let next_idx = cursor + 2;
                    if next_idx >= window.len() {
                        return None;
                    }
                    if target_va == os_pi_start_dma {
                        dma_call_pcs.insert(pc);
                    }
                    Some((
                        cursor + 2,
                        WrapTerm::Call {
                            target_va,
                            next: next_idx,
                        },
                    ))
                }
            };
            if let Some((end, term)) = term {
                match &term {
                    WrapTerm::Fallthrough(next)
                    | WrapTerm::Jump(next)
                    | WrapTerm::Call { next, .. } => {
                        if leaders.insert(*next) {
                            worklist.push_back(*next);
                        }
                    }
                    WrapTerm::Branch {
                        target,
                        fallthrough,
                        ..
                    } => {
                        if leaders.insert(*target) {
                            worklist.push_back(*target);
                        }
                        if leaders.insert(*fallthrough) {
                            worklist.push_back(*fallthrough);
                        }
                    }
                    WrapTerm::Return | WrapTerm::AbortTrap => {}
                }
                raw_blocks.insert(start, (end, term));
                break;
            }
        }
    }

    if !saw_return || dma_call_pcs.len() != 1 {
        return None;
    }
    let dma_call_pc = *dma_call_pcs.iter().next()?;

    // Split any block whose interior contains another leader (e.g. a backward
    // branch landing in the middle of an already-scanned block).
    let mut blocks = Vec::new();
    let mut by_start = BTreeMap::new();
    for (&start, (end, term)) in &raw_blocks {
        if let Some(&split) = leaders.range((start + 1)..*end).next() {
            // A leader cannot legally land on a branch/jump delay slot.
            if !matches!(term, WrapTerm::Fallthrough(_)) && split == end - 1 {
                return None;
            }
            let block_idx = blocks.len();
            by_start.insert(start, block_idx);
            blocks.push(WrapBlock {
                start,
                end: split,
                term: WrapTerm::Fallthrough(split),
            });
            if !raw_blocks.contains_key(&split) {
                let mut cur = split;
                while let Some(&next_split) = leaders.range((cur + 1)..*end).next() {
                    if !matches!(term, WrapTerm::Fallthrough(_)) && next_split == end - 1 {
                        return None;
                    }
                    let idx = blocks.len();
                    by_start.insert(cur, idx);
                    blocks.push(WrapBlock {
                        start: cur,
                        end: next_split,
                        term: WrapTerm::Fallthrough(next_split),
                    });
                    cur = next_split;
                }
                let idx = blocks.len();
                by_start.insert(cur, idx);
                blocks.push(WrapBlock {
                    start: cur,
                    end: *end,
                    term: term.clone(),
                });
            }
        } else {
            let block_idx = blocks.len();
            by_start.insert(start, block_idx);
            blocks.push(WrapBlock {
                start,
                end: *end,
                term: term.clone(),
            });
        }
    }

    let dma_call_word_idx = ((dma_call_pc - entry_va) / 4) as usize;
    let dma_call_block = blocks.iter().position(|b| {
        matches!(b.term, WrapTerm::Call { target_va, .. } if target_va == os_pi_start_dma)
            && b.end == dma_call_word_idx + 2
    })?;

    // Reject recursive or intra-wrapper `jal` calls targeting any instruction
    // inside the wrapper's own reachable blocks (e.g. `jal epilogue` jumping
    // directly to `lw $ra; jr $ra`, which would bypass the modeled post-call tail).
    if blocks.iter().any(|b| {
        matches!(b.term, WrapTerm::Call { target_va, .. } if blocks.iter().any(|r| {
            let start_va = entry_va.wrapping_add((r.start as u32).wrapping_mul(4));
            let end_va = entry_va.wrapping_add((r.end as u32).wrapping_mul(4));
            target_va >= start_va && target_va < end_va
        }))
    }) {
        return None;
    }

    let dom = compute_dominators(&blocks, &by_start);
    let mut natural_backedges = BTreeSet::new();
    let mut dma_loop_backedges = BTreeSet::new();
    let mut reach_cache: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
    for (pred, block) in blocks.iter().enumerate() {
        for succ in block_successors(block, &by_start) {
            if dom[pred].contains(&succ) {
                natural_backedges.insert((pred, succ));
                if dom[dma_call_block].contains(&succ) {
                    let without_dma = reach_cache
                        .entry(succ)
                        .or_insert_with(|| reachable_without_dma(&blocks, &by_start, dma_call_block, succ));
                    if !without_dma.contains(&pred) {
                        dma_loop_backedges.insert((pred, succ));
                    }
                }
            }
        }
    }

    let dma_loop_blocks = blocks_in_dma_loop(&blocks, &by_start, dma_call_block).unwrap_or_default();

    Some(WrapCfg {
        blocks,
        by_start,
        dma_call_pc,
        natural_backedges,
        dma_loop_backedges,
        dma_loop_blocks,
    })
}

fn advance_cursor(base: WrapVal, step: ChunkStep, chunk_is_looped: bool) -> WrapVal {
    match base {
        WrapVal::Const(0) if !chunk_is_looped => WrapVal::Offset { step, stepped: true },
        WrapVal::Offset { step: prior, stepped: false } if prior == step && chunk_is_looped => {
            WrapVal::Offset { step, stepped: true }
        }
        // An unadvanced `Arg(p)` may only advance on the initial unlooped
        // iteration (`!chunk_is_looped`); on looped iterations (`rem_step.is_some()`),
        // advancing an unlooped saved `Arg(p)` instead of the loop cursor is rejected.
        WrapVal::Arg(p) if !chunk_is_looped => WrapVal::Cursor {
            base: p,
            step,
            stepped: true,
        },
        // Only an unstepped cursor (reset right after `osPiStartDma`) may
        // advance once; advancing a `stepped: true` cursor again yields Unknown.
        WrapVal::Cursor {
            base: p,
            step: existing,
            stepped: false,
        } if existing == step => WrapVal::Cursor {
            base: p,
            step,
            stepped: true,
        },
        _ => WrapVal::Unknown,
    }
}

fn step_from_addend(val: WrapVal) -> Option<(ChunkStep, bool)> {
    match val {
        // Only a verified min-clamp `Chunk` / `ChunkEndMinusStart` is a valid
        // per-iteration chunk step addend (no fixed-constant underflow steps).
        WrapVal::Chunk {
            reg,
            cap,
            origin,
            rem_step,
        } => Some((
            ChunkStep {
                reg,
                is_end: false,
                cap,
                origin,
            },
            rem_step.is_some(),
        )),
        WrapVal::ChunkEndMinusStart {
            end,
            cap,
            origin,
            rem_step,
            ..
        } => Some((
            ChunkStep {
                reg: end,
                is_end: true,
                cap,
                origin,
            },
            rem_step.is_some(),
        )),
        _ => None,
    }
}

fn exec_wrap_word(state: &mut WrapState, word: u32) {
    let op = word >> 26;
    let rs = ((word >> 21) & 0x1f) as usize;
    let rt = ((word >> 16) & 0x1f) as usize;
    let rd = ((word >> 11) & 0x1f) as usize;
    let imm = (word & 0xffff) as i16 as i32;
    let uimm = word & 0xffff;

    let has_maybe_stack =
        |mask: u32, r: usize| -> bool { r != 0 && (mask & (1u32 << r)) != 0 };
    if state.maybe_stack_regs != 0 {
        let reads_maybe_stack = match op {
            0x00 => {
                let funct = word & 0x3f;
                let is_pure_copy = matches!(funct, 0x21 | 0x25 | 0x2d) && (rs == 0 || rt == 0);
                if is_pure_copy {
                    false
                } else {
                    match funct {
                        0x00 | 0x02 | 0x03 | 0x38 | 0x3a | 0x3b | 0x3c | 0x3e | 0x3f => {
                            has_maybe_stack(state.maybe_stack_regs, rt)
                        }
                        0x08 | 0x09 | 0x11 | 0x13 => has_maybe_stack(state.maybe_stack_regs, rs),
                        0x0c | 0x0d | 0x0f | 0x10 | 0x12 => false,
                        _ => {
                            has_maybe_stack(state.maybe_stack_regs, rs)
                                || has_maybe_stack(state.maybe_stack_regs, rt)
                        }
                    }
                }
            }
            0x01..=0x07 | 0x0f | 0x14..=0x17 => false,
            0x08 | 0x09 => imm != 0 && has_maybe_stack(state.maybe_stack_regs, rs),
            0x0d => uimm != 0 && has_maybe_stack(state.maybe_stack_regs, rs),
            0x0a..=0x0c | 0x0e | 0x18 | 0x19 => has_maybe_stack(state.maybe_stack_regs, rs),
            0x10..=0x13 => {
                matches!((word >> 21) & 0x1f, 0x04 | 0x05 | 0x06)
                    && has_maybe_stack(state.maybe_stack_regs, rt)
            }
            // Partial loads merge with the existing `rt` value.
            0x1a | 0x1b | 0x22 | 0x26 => has_maybe_stack(state.maybe_stack_regs, rt),
            // Stores reading a `maybe_stack_regs` value into memory.
            0x28..=0x2e | 0x38 | 0x3c | 0x3f => has_maybe_stack(state.maybe_stack_regs, rt),
            _ => false,
        };
        if reads_maybe_stack {
            state.stack_addr_escaped = true;
            state.min_escaped_stack_offset = Some(i32::MIN);
        }
    }

    // Conservatively mark `stack_addr_escaped` whenever ANY non-memory,
    // non-branch instruction reads a `WrapVal::Stack(_)` operand without
    // exclusively updating `$sp` (reg 29). This catches direct escapes
    // (`addiu`/`daddiu`/`daddu`/`or` into non-`$sp`) AND indirect transfers
    // through HI/LO (`mthi`/`mtlo`) or coprocessor registers (`mtc*`/`dmtc*`/`ctc*`).
    let is_mem_op = matches!(op, 0x20..=0x3f);
    let is_branch_or_jump = matches!(op, 0x01..=0x07 | 0x14..=0x17);
    if !is_mem_op && !is_branch_or_jump {
        let escaped = match op {
            0x00 => {
                let funct = word & 0x3f;
                let updates_sp_only = rd == 29
                    && matches!(funct, 0x20 | 0x21 | 0x22 | 0x23 | 0x2c | 0x2d | 0x2e | 0x2f);
                !updates_sp_only
                    && (matches!(state.regs[rs], WrapVal::Stack(_))
                        || matches!(state.regs[rt], WrapVal::Stack(_)))
            }
            0x08 | 0x09 | 0x18 | 0x19 => rt != 29 && matches!(state.regs[rs], WrapVal::Stack(_)),
            0x10..=0x13 => {
                // Only `mtc*`/`dmtc*`/`ctc*` read GPR `rt`; FP arithmetic uses
                // bits 20:16 as an FPR number (`$f29`), not `$sp`.
                matches!((word >> 21) & 0x1f, 0x04 | 0x05 | 0x06)
                    && matches!(state.regs[rt], WrapVal::Stack(_))
            }
            _ => matches!(state.regs[rs], WrapVal::Stack(_)),
        };
        if escaped {
            state.stack_addr_escaped = true;
            // Only `addi`/`addiu` (which retain `WrapVal::Stack(sp + imm)` in
            // `exec_wrap_word`) and zero-operand register copies produce a
            // tracked offset bound; 64-bit `daddi`/`daddiu` and arbitrary ALU
            // ops fall back to `i32::MIN` so subsequent arithmetic cannot
            // conceal a below-`$sp` offset.
            let escaped_off = if matches!(op, 0x08 | 0x09) && rt != 29 {
                match state.regs[rs] {
                    WrapVal::Stack(sp_off) => sp_off.checked_add(imm).unwrap_or(i32::MIN),
                    _ => i32::MIN,
                }
            } else if op == 0x00 && matches!(word & 0x3f, 0x21 | 0x25 | 0x2d) {
                if rs == 0 {
                    match state.regs[rt] {
                        WrapVal::Stack(sp_off) => sp_off,
                        _ => i32::MIN,
                    }
                } else if rt == 0 {
                    match state.regs[rs] {
                        WrapVal::Stack(sp_off) => sp_off,
                        _ => i32::MIN,
                    }
                } else {
                    i32::MIN
                }
            } else {
                i32::MIN
            };
            state.min_escaped_stack_offset = Some(
                state
                    .min_escaped_stack_offset
                    .map_or(escaped_off, |prev| prev.min(escaped_off)),
            );
        }
    }
    if matches!(op, 0x28..=0x2e | 0x38 | 0x3c | 0x3f)
        && matches!(state.regs[rt], WrapVal::Stack(_))
    {
        state.stack_addr_escaped = true;
        // Only an aligned 32-bit `sw` into a tracked stack slot retains the
        // stored `WrapVal::Stack(_)` in `state.stack`; any other store loses
        // offset tracking and falls back to `i32::MIN`.
        let escaped_off = if op == 0x2b {
            match (state.regs[rs], state.regs[rt]) {
                (WrapVal::Stack(base_sp), WrapVal::Stack(sp_off))
                    if base_sp
                        .checked_add(imm)
                        .is_some_and(|slot| slot.rem_euclid(4) == 0) =>
                {
                    sp_off
                }
                _ => i32::MIN,
            }
        } else {
            i32::MIN
        };
        state.min_escaped_stack_offset = Some(
            state
                .min_escaped_stack_offset
                .map_or(escaped_off, |prev| prev.min(escaped_off)),
        );
    }

    match op {
        0x00 => {
            let funct = word & 0x3f;
            match funct {
                0x21 | 0x25 | 0x2d => {
                    // addu / or / daddu
                    if rs == 0 {
                        state.move_reg(rd, rt);
                    } else if rt == 0 {
                        state.move_reg(rd, rs);
                    } else {
                        let a = state.regs[rs];
                        let b = state.regs[rt];
                        let value = if funct == 0x21 {
                            match (a, b) {
                                (WrapVal::Const(x), WrapVal::Const(y)) => {
                                    WrapVal::Const(x.wrapping_add(y))
                                }
                                (arg @ WrapVal::Arg(_), WrapVal::Const(0))
                                | (WrapVal::Const(0), arg @ WrapVal::Arg(_)) => arg,
                                (WrapVal::Arg(base), WrapVal::Offset { step, stepped: true })
                                | (WrapVal::Offset { step, stepped: true }, WrapVal::Arg(base)) => {
                                    WrapVal::Cursor { base, step, stepped: true }
                                }
                                _ => step_from_addend(b)
                                    .map(|(step, looped)| advance_cursor(a, step, looped))
                                    .or_else(|| {
                                        step_from_addend(a)
                                            .map(|(step, looped)| advance_cursor(b, step, looped))
                                    })
                                    .unwrap_or(WrapVal::Unknown),
                            }
                        } else if funct == 0x25 {
                            match (a, b) {
                                (WrapVal::Const(x), WrapVal::Const(y)) => WrapVal::Const(x | y),
                                _ => WrapVal::Unknown,
                            }
                        } else {
                            WrapVal::Unknown
                        };
                        state.set_reg(rd, value);
                    }
                }
                0x2a | 0x2b => {
                    // slt / sltu
                    let a = state.regs[rs];
                    let b = state.regs[rt];
                    let value = if let (Some(subject), WrapVal::Const(bound)) =
                        (rem_subject_of(a), b)
                    {
                        if is_valid_lt_bound(bound) {
                            let tested_regs = state.copy_of[rs] & !(1u32 << rd);
                            if tested_regs != 0 {
                                WrapVal::Cmp {
                                    subject,
                                    bound,
                                    kind: CmpKind::LtConst,
                                    tested_regs,
                                }
                            } else {
                                WrapVal::Unknown
                            }
                        } else if bound == 1 {
                            zero_proof_for_val(a).map_or(WrapVal::Unknown, |proof| {
                                WrapVal::CmpZero {
                                    proof,
                                    zero_when_true: true,
                                }
                            })
                        } else {
                            WrapVal::Unknown
                        }
                    } else if let (WrapVal::Const(bound), Some(subject)) = (a, rem_subject_of(b)) {
                        if is_valid_gt_bound(bound) {
                            let tested_regs = state.copy_of[rt] & !(1u32 << rd);
                            if tested_regs != 0 {
                                WrapVal::Cmp {
                                    subject,
                                    bound,
                                    kind: CmpKind::GtConst,
                                    tested_regs,
                                }
                            } else {
                                WrapVal::Unknown
                            }
                        } else if bound == 0 {
                            zero_proof_for_val(b).map_or(WrapVal::Unknown, |proof| {
                                WrapVal::CmpZero {
                                    proof,
                                    zero_when_true: false,
                                }
                            })
                        } else {
                            WrapVal::Unknown
                        }
                    } else {
                        WrapVal::Unknown
                    };
                    state.set_reg(rd, value);
                }
                0x23 => {
                    // subu
                    let a = state.regs[rs];
                    let b = state.regs[rt];
                    let mut reduced_rem = false;
                    let value = match (a, b) {
                        (WrapVal::Const(x), WrapVal::Const(y)) => {
                            WrapVal::Const(x.wrapping_sub(y))
                        }
                        (WrapVal::Arg(end), WrapVal::Arg(start)) if end != start => {
                            WrapVal::EndMinusStart { start, end }
                        }
                        // Unlooped iteration 1 (`rem_step: None`): subtracting
                        // a verified min-clamp `Chunk` from `Arg(l)` produces
                        // `Rem { reg: l, step, reduced: true }`. Subtracting a
                        // loop-derived `Chunk` (`rem_step: Some(_)`) from an
                        // unreduced saved `Arg(l)` is rejected (`Unknown`).
                        (
                            WrapVal::Arg(l),
                            WrapVal::Chunk {
                                reg: l2,
                                cap,
                                origin,
                                rem_step: None,
                            },
                        ) if l == l2 => {
                            reduced_rem = true;
                            WrapVal::Rem {
                                reg: l,
                                step: ChunkStep {
                                    reg: l,
                                    is_end: false,
                                    cap,
                                    origin,
                                },
                                reduced: true,
                            }
                        }
                        (
                            WrapVal::Rem {
                                reg: l,
                                step: existing,
                                reduced: false,
                            },
                            WrapVal::Chunk {
                                reg: l2,
                                cap,
                                origin,
                                rem_step: Some(chunk_rem_step),
                            },
                        ) if l == l2 => {
                            let step = ChunkStep {
                                reg: l,
                                is_end: false,
                                cap,
                                origin,
                            };
                            if existing == step && chunk_rem_step == step {
                                reduced_rem = true;
                                WrapVal::Rem {
                                    reg: l,
                                    step,
                                    reduced: true,
                                }
                            } else {
                                WrapVal::Unknown
                            }
                        }
                        (
                            WrapVal::EndMinusStart { start, end },
                            WrapVal::ChunkEndMinusStart {
                                start: s2,
                                end: e2,
                                cap,
                                origin,
                                rem_step: None,
                            },
                        ) if start == s2 && end == e2 => {
                            reduced_rem = true;
                            WrapVal::RemEndMinusStart {
                                start,
                                end,
                                step: ChunkStep {
                                    reg: end,
                                    is_end: true,
                                    cap,
                                    origin,
                                },
                                reduced: true,
                            }
                        }
                        (
                            WrapVal::RemEndMinusStart {
                                start,
                                end,
                                step: existing,
                                reduced: false,
                            },
                            WrapVal::ChunkEndMinusStart {
                                start: s2,
                                end: e2,
                                cap,
                                origin,
                                rem_step: Some(chunk_rem_step),
                            },
                        ) if start == s2 && end == e2 => {
                            let step = ChunkStep {
                                reg: end,
                                is_end: true,
                                cap,
                                origin,
                            };
                            if existing == step && chunk_rem_step == step {
                                reduced_rem = true;
                                WrapVal::RemEndMinusStart {
                                    start,
                                    end,
                                    step,
                                    reduced: true,
                                }
                            } else {
                                WrapVal::Unknown
                            }
                        }
                        _ => WrapVal::Unknown,
                    };
                    if reduced_rem && rd != 0 {
                        state.rem_guard = None;
                    }
                    state.set_reg(rd, value);
                }
                // Non-GPR-writing SPECIAL instructions (jr/sync/mult*/div*/mtlo/mthi/traps)
                0x08 | 0x0f | 0x11 | 0x13 | 0x18..=0x1f | 0x30..=0x37 => {}
                _ => {
                    state.set_reg(rd, WrapVal::Unknown);
                }
            }
        }
        0x08 | 0x09 => {
            // addi / addiu
            if imm == 0 {
                state.move_reg(rt, rs);
            } else {
                let value = match state.regs[rs] {
                    WrapVal::Stack(sp) => sp
                        .checked_add(imm)
                        .map_or(WrapVal::Unknown, WrapVal::Stack),
                    WrapVal::Const(c) => WrapVal::Const(c.wrapping_add(imm as u32)),
                    _ => WrapVal::Unknown,
                };
                state.set_reg(rt, value);
            }
        }
        0x0a | 0x0b => {
            // slti / sltiu
            let value = if imm > 0 {
                let bound = imm as u32;
                if let Some(subject) = rem_subject_of(state.regs[rs]) {
                    if is_valid_lt_bound(bound) {
                        let tested_regs = state.copy_of[rs] & !(1u32 << rt);
                        if tested_regs != 0 {
                            WrapVal::Cmp {
                                subject,
                                bound,
                                kind: CmpKind::LtConst,
                                tested_regs,
                            }
                        } else {
                            WrapVal::Unknown
                        }
                    } else if bound == 1 {
                        zero_proof_for_val(state.regs[rs]).map_or(WrapVal::Unknown, |proof| {
                            WrapVal::CmpZero {
                                proof,
                                zero_when_true: true,
                            }
                        })
                    } else {
                        WrapVal::Unknown
                    }
                } else {
                    WrapVal::Unknown
                }
            } else {
                WrapVal::Unknown
            };
            state.set_reg(rt, value);
        }
        0x0d => {
            // ori
            if uimm == 0 {
                state.move_reg(rt, rs);
            } else {
                let value = match state.regs[rs] {
                    WrapVal::Const(c) => WrapVal::Const(c | uimm),
                    _ => WrapVal::Unknown,
                };
                state.set_reg(rt, value);
            }
        }
        0x0f => {
            // lui
            state.set_reg(rt, WrapVal::Const(uimm << 16));
        }
        0x23 => {
            // lw
            let mut from_le_slot = false;
            let value = match state.regs[rs] {
                WrapVal::Stack(sp) => sp
                    .checked_add(imm)
                    .filter(|slot| slot.rem_euclid(4) == 0)
                    .map(|slot| {
                        if let Some(RemGuard::Le { stack_slots, .. }) = &state.rem_guard {
                            from_le_slot = stack_slots.contains(&slot);
                        }
                        state.stack.get(&slot).copied().unwrap_or(WrapVal::Unknown)
                    })
                    .unwrap_or(WrapVal::Unknown),
                _ => WrapVal::Unknown,
            };
            let may_load_stack_slot = match state.regs[rs] {
                WrapVal::Stack(sp) => sp
                    .checked_add(imm)
                    .is_none_or(|slot| state.range_may_overlap_stack_ptr_slot(slot, 4)),
                WrapVal::Const(c) => {
                    state.stack_ptr_in_unknown_mem
                        || state.stack_ptr_in_unknown_global
                        || state
                            .maybe_stack_globals
                            .contains(&c.wrapping_add(imm as u32))
                }
                _ if has_maybe_stack(state.maybe_stack_regs, rs) => state.has_any_stack_ptr_slot(),
                _ => state.has_non_local_stack_ptr_slot(),
            };
            state.set_reg(rt, value);
            if rt != 0 && value == WrapVal::Unknown && may_load_stack_slot {
                state.maybe_stack_regs |= 1u32 << rt;
            }
            if from_le_slot && rt != 0 {
                if let Some(RemGuard::Le { regs, .. }) = &mut state.rem_guard {
                    *regs |= 1u32 << rt;
                }
            }
        }
        0x2b => {
            // sw
            let stores_stack_ptr = matches!(state.regs[rt], WrapVal::Stack(_));
            if stores_stack_ptr {
                state.stack_addr_escaped = true;
            }
            let rt_is_le = matches!(
                &state.rem_guard,
                Some(RemGuard::Le { regs, .. }) if (*regs & (1u32 << rt)) != 0
            );
            match state.regs[rs] {
                WrapVal::Stack(sp) => {
                    if let Some(slot) = sp.checked_add(imm) {
                        if slot.rem_euclid(4) == 0 {
                            let val = state.regs[rt];
                            if val == WrapVal::Unknown {
                                state.stack.remove(&slot);
                            } else {
                                state.stack.insert(slot, val);
                            }
                            if let Some(RemGuard::Le { stack_slots, .. }) = &mut state.rem_guard {
                                if rt_is_le {
                                    stack_slots.insert(slot);
                                } else {
                                    stack_slots.remove(&slot);
                                }
                            }
                        } else {
                            state.invalidate_stack_range(slot, 4);
                            if stores_stack_ptr {
                                state.maybe_stack_slots.insert(slot & !3);
                                state.maybe_stack_slots.insert(slot.saturating_add(3) & !3);
                            }
                        }
                    } else {
                        state.clear_stack();
                        if stores_stack_ptr {
                            state.stack_ptr_in_unknown_mem = true;
                            state.stack_ptr_in_untrusted_mem = true;
                        }
                    }
                }
                WrapVal::Const(c) => {
                    // Static global store (e.g. global OSIoMesg); disjoint from stack.
                    if stores_stack_ptr {
                        state.maybe_stack_globals.insert(c.wrapping_add(imm as u32));
                    }
                }
                _ => {
                    state.clear_stack();
                    if stores_stack_ptr {
                        state.stack_ptr_in_unknown_mem = true;
                        state.stack_ptr_in_untrusted_mem = true;
                    }
                }
            }
        }
        // sb / sh / sd: aligned or sub-word/doubleword stores.
        0x28 => state.apply_store_invalidation(state.regs[rs], imm, !0, 1),
        0x29 => state.apply_store_invalidation(state.regs[rs], imm, !0, 2),
        0x3f => {
            if matches!(state.regs[rt], WrapVal::Stack(_)) {
                state.stack_addr_escaped = true;
                match state.regs[rs] {
                    WrapVal::Stack(sp) => {
                        if let Some(slot) = sp.checked_add(imm) {
                            state.maybe_stack_slots.insert(slot & !3);
                            state.maybe_stack_slots.insert(slot.saturating_add(4) & !3);
                            state.maybe_stack_slots.insert(slot.saturating_add(7) & !3);
                        } else {
                            state.stack_ptr_in_unknown_mem = true;
                            state.stack_ptr_in_untrusted_mem = true;
                        }
                    }
                    WrapVal::Const(c) => {
                        let base = c.wrapping_add(imm as u32);
                        state.maybe_stack_globals.insert(base);
                        state.maybe_stack_globals.insert(base.wrapping_add(4));
                    }
                    _ => {
                        state.stack_ptr_in_unknown_mem = true;
                        state.stack_ptr_in_untrusted_mem = true;
                    }
                }
            }
            state.apply_store_invalidation(state.regs[rs], imm, !0, 8);
        }
        // swl / swr: unaligned word stores affecting the enclosing 4-byte aligned word.
        0x2a | 0x2e => state.apply_store_invalidation(state.regs[rs], imm, !3, 4),
        // sdl / sdr: unaligned doubleword stores affecting the enclosing 8-byte doubleword.
        0x2c | 0x2d => {
            if matches!(state.regs[rt], WrapVal::Stack(_)) {
                state.stack_addr_escaped = true;
                match state.regs[rs] {
                    WrapVal::Stack(sp) => {
                        if let Some(slot) = sp.checked_add(imm) {
                            let aligned = slot & !7;
                            state.maybe_stack_slots.insert(aligned);
                            state.maybe_stack_slots.insert(aligned.saturating_add(4));
                        } else {
                            state.stack_ptr_in_unknown_mem = true;
                            state.stack_ptr_in_untrusted_mem = true;
                        }
                    }
                    WrapVal::Const(c) => {
                        let aligned = c.wrapping_add(imm as u32) & !7;
                        state.maybe_stack_globals.insert(aligned);
                        state.maybe_stack_globals.insert(aligned.wrapping_add(4));
                    }
                    _ => {
                        state.stack_ptr_in_unknown_mem = true;
                        state.stack_ptr_in_untrusted_mem = true;
                    }
                }
            }
            state.apply_store_invalidation(state.regs[rs], imm, !7, 8);
        }
        // sc / scd: store conditional writes BOTH memory AND rt (0 or 1)!
        0x38 => {
            state.apply_store_invalidation(state.regs[rs], imm, !0, 4);
            state.set_reg(rt, WrapVal::Unknown);
        }
        0x3c => {
            state.apply_store_invalidation(state.regs[rs], imm, !0, 8);
            state.set_reg(rt, WrapVal::Unknown);
        }
        // Coprocessor stores (swc1/swc2/sdc1/sdc2)
        0x39 | 0x3a => state.apply_store_invalidation(state.regs[rs], imm, !0, 4),
        0x3d | 0x3e => state.apply_store_invalidation(state.regs[rs], imm, !0, 8),
        // Other GPR-writing I-type / load / ll / lld / ld instructions.
        0x0c | 0x0e | 0x18 | 0x19 => {
            state.set_reg(rt, WrapVal::Unknown);
        }
        0x1a | 0x1b | 0x20..=0x27 | 0x30 | 0x34 | 0x37 => {
            let may_load_stack_slot = match state.regs[rs] {
                WrapVal::Stack(sp) => sp
                    .checked_add(imm)
                    .is_none_or(|addr| state.range_may_overlap_stack_ptr_slot(addr, 8)),
                WrapVal::Const(c) => {
                    let eff = c.wrapping_add(imm as u32);
                    state.stack_ptr_in_unknown_mem
                        || state.stack_ptr_in_unknown_global
                        || state.maybe_stack_globals.iter().any(|&g| {
                            let diff = eff.wrapping_sub(g) as i32;
                            (-7..=7).contains(&diff)
                        })
                }
                _ if has_maybe_stack(state.maybe_stack_regs, rs) => state.has_any_stack_ptr_slot(),
                _ => state.has_non_local_stack_ptr_slot(),
            };
            state.set_reg(rt, WrapVal::Unknown);
            if rt != 0 && may_load_stack_slot {
                state.maybe_stack_regs |= 1u32 << rt;
            }
        }
        0x10 | 0x11 | 0x12 => {
            // mfc*/dmfc*/cfc* write `rt`
            if matches!((word >> 21) & 0x1f, 0x00 | 0x01 | 0x02) {
                state.set_reg(rt, WrapVal::Unknown);
            }
        }
        _ => {}
    }
}

fn zero_proof_for_val(val: WrapVal) -> Option<ExhaustedProof> {
    match val {
        WrapVal::Arg(reg) => Some(ExhaustedProof::ZeroInput(LenKey {
            reg,
            start_if_end: None,
        })),
        WrapVal::EndMinusStart { start, end } => Some(ExhaustedProof::ZeroInput(LenKey {
            reg: end,
            start_if_end: Some(start),
        })),
        WrapVal::Rem {
            reg,
            step,
            reduced: true,
        } => Some(ExhaustedProof::RemZero(
            LenKey {
                reg,
                start_if_end: None,
            },
            step,
        )),
        WrapVal::RemEndMinusStart {
            start,
            end,
            step,
            reduced: true,
        } => Some(ExhaustedProof::RemZero(
            LenKey {
                reg: end,
                start_if_end: Some(start),
            },
            step,
        )),
        _ => None,
    }
}

fn extract_branch_exhausted_proofs(
    branch_word: u32,
    state: &WrapState,
) -> (Option<ExhaustedProof>, Option<ExhaustedProof>) {
    let op = branch_word >> 26;
    let rs = ((branch_word >> 21) & 0x1f) as usize;
    let rt = ((branch_word >> 16) & 0x1f) as usize;

    let (tested, taken_means_zero) = match op {
        // beq / beql against $zero: taken when reg == 0
        0x04 | 0x14 if rt == 0 => (state.regs[rs], true),
        0x04 | 0x14 if rs == 0 => (state.regs[rt], true),
        // bne / bnel against $zero: fallthrough when reg == 0
        0x05 | 0x15 if rt == 0 => (state.regs[rs], false),
        0x05 | 0x15 if rs == 0 => (state.regs[rt], false),
        // blez / blezl: taken when signed <= 0 (exact 0 for non-negative rem/len)
        0x06 | 0x16 if rt == 0 => (state.regs[rs], true),
        // bgtz / bgtzl: fallthrough when signed <= 0 (exact 0 for non-negative rem/len)
        0x07 | 0x17 if rt == 0 => (state.regs[rs], false),
        _ => return (None, None),
    };

    if let Some(proof) = zero_proof_for_val(tested) {
        return if taken_means_zero {
            (Some(proof), None)
        } else {
            (None, Some(proof))
        };
    }
    if let WrapVal::CmpZero {
        proof,
        zero_when_true,
    } = tested
    {
        // `taken_means_zero` means branch is taken when `tested == 0` (false).
        let taken_proves_zero = if zero_when_true {
            !taken_means_zero
        } else {
            taken_means_zero
        };
        return if taken_proves_zero {
            (Some(proof), None)
        } else {
            (None, Some(proof))
        };
    }
    (None, None)
}

fn extract_branch_rem_guards(
    branch_word: u32,
    branch_block: usize,
    state: &WrapState,
) -> Option<(RemGuard, RemGuard)> {
    let op = branch_word >> 26;
    let rs = ((branch_word >> 21) & 0x1f) as usize;
    let rt = ((branch_word >> 16) & 0x1f) as usize;

    let (cmp_val, taken_when_true) = match op {
        // beq / beql against $zero: taken when cmp == 0 (false)
        0x04 | 0x14 if rt == 0 => (state.regs[rs], false),
        0x04 | 0x14 if rs == 0 => (state.regs[rt], false),
        // bne / bnel against $zero: taken when cmp != 0 (true)
        0x05 | 0x15 if rt == 0 => (state.regs[rs], true),
        0x05 | 0x15 if rs == 0 => (state.regs[rt], true),
        // blez / blezl on 0/1 slt* result: <= 0 <=> == 0 (false)
        0x06 | 0x16 if rt == 0 => (state.regs[rs], false),
        // bgtz / bgtzl on 0/1 slt* result: > 0 <=> == 1 (true)
        0x07 | 0x17 if rt == 0 => (state.regs[rs], true),
        _ => return None,
    };

    let WrapVal::Cmp {
        subject,
        bound,
        kind,
        tested_regs,
    } = cmp_val
    else {
        return None;
    };
    if tested_regs == 0 {
        return None;
    }

    let (true_guard, false_guard) = match kind {
        CmpKind::LtConst => {
            let cap = cap_from_lt_bound(bound)?;
            (
                RemGuard::Le {
                    branch_block,
                    subject,
                    cap,
                    regs: tested_regs,
                    stack_slots: BTreeSet::new(),
                },
                RemGuard::Ge {
                    branch_block,
                    subject,
                    cap,
                },
            )
        }
        CmpKind::GtConst => {
            let cap = cap_from_gt_bound(bound)?;
            (
                RemGuard::Ge {
                    branch_block,
                    subject,
                    cap,
                },
                RemGuard::Le {
                    branch_block,
                    subject,
                    cap,
                    regs: tested_regs,
                    stack_slots: BTreeSet::new(),
                },
            )
        }
    };

    if taken_when_true {
        Some((true_guard, false_guard))
    } else {
        Some((false_guard, true_guard))
    }
}

fn synthesize_min_clamp_chunks(
    merge_block: usize,
    edges: &BTreeMap<(usize, u8), WrapState>,
    joined: &mut WrapState,
) {
    if edges.len() < 2 {
        return;
    }
    let mut common_key: Option<(usize, RemSubject, u32)> = None;
    let mut saw_le = false;
    let mut saw_ge = false;
    for state in edges.values() {
        let Some(guard) = &state.rem_guard else {
            return;
        };
        let key = guard.key();
        match common_key {
            None => common_key = Some(key),
            Some(existing) if existing == key => {}
            Some(_) => return,
        }
        match guard {
            RemGuard::Le { .. } => saw_le = true,
            RemGuard::Ge { .. } => saw_ge = true,
        }
    }
    if !saw_le || !saw_ge {
        return;
    }
    let Some((_, subject, cap)) = common_key else {
        return;
    };

    let make_chunk = |slot: ClampSlot| -> WrapVal {
        let origin = ClampOrigin { merge_block, slot };
        match subject {
            RemSubject::Arg { reg, rem_step } => WrapVal::Chunk {
                reg,
                cap,
                origin,
                rem_step,
            },
            RemSubject::EndMinusStart {
                start,
                end,
                rem_step,
            } => WrapVal::ChunkEndMinusStart {
                start,
                end,
                cap,
                origin,
                rem_step,
            },
        }
    };

    // GPR min-clamp synthesis: every `Le` edge must supply a verified copy of
    // the tested remainder and every `Ge` edge must supply `Const(cap)`.
    for reg in 1usize..32 {
        let bit = 1u32 << reg;
        let all_match = edges.values().all(|state| match &state.rem_guard {
            Some(RemGuard::Le { regs, .. }) => {
                (*regs & bit) != 0 && rem_subject_of(state.regs[reg]) == Some(subject)
            }
            Some(RemGuard::Ge { .. }) => state.regs[reg] == WrapVal::Const(cap),
            None => false,
        });
        if all_match {
            joined.regs[reg] = make_chunk(ClampSlot::Reg(reg as u8));
        }
    }

    // Stack-slot min-clamp synthesis (for spilled `chunk = min(rem, cap)`).
    if let Some(first) = edges.values().next() {
        let candidate_slots: Vec<i32> = first.stack.keys().copied().collect();
        for off in candidate_slots {
            let all_match = edges.values().all(|state| match &state.rem_guard {
                Some(RemGuard::Le { stack_slots, .. }) => {
                    stack_slots.contains(&off)
                        && state
                            .stack
                            .get(&off)
                            .is_some_and(|&v| rem_subject_of(v) == Some(subject))
                }
                Some(RemGuard::Ge { .. }) => state.stack.get(&off) == Some(&WrapVal::Const(cap)),
                None => false,
            });
            if all_match {
                joined.stack.insert(off, make_chunk(ClampSlot::Stack(off)));
            }
        }
    }
}

struct PassResult {
    dma_call_state: WrapState,
    return_states: BTreeMap<usize, WrapState>,
}

fn run_wrapper_pass(
    cfg: &WrapCfg,
    window: &[u32],
    entry_va: u32,
    os_pi_start_dma: u32,
    callee_summaries: &BTreeMap<u32, CalleeSummary>,
    allow_backedges: bool,
) -> Option<PassResult> {
    // Store per-predecessor-edge incoming states and recompute each block's
    // entry state cleanly from its active incoming edges, separating forward
    // edges from loop backedges so `(Arg, Rem)` and `(Arg, Cursor)` promotions
    // only ever happen at loop headers when every backedge stepped/reduced once.
    let mut edge_in: Vec<BTreeMap<(usize, u8), WrapState>> = vec![BTreeMap::new(); cfg.blocks.len()];
    edge_in[0].insert((usize::MAX, 0), WrapState::entry());
    let mut incoming: Vec<Option<WrapState>> = vec![None; cfg.blocks.len()];
    incoming[0] = Some(WrapState::entry());
    let mut worklist = BTreeSet::from([0usize]);
    let mut dma_call_state: Option<WrapState> = None;
    let mut return_states: BTreeMap<usize, WrapState> = BTreeMap::new();
    let mut steps = 0usize;

    while let Some(block_idx) = worklist.pop_first() {
        steps += 1;
        if steps > MAX_FIXPOINT_STEPS {
            return None;
        }
        let block = &cfg.blocks[block_idx];
        let mut state = incoming[block_idx].clone()?;

        match &block.term {
            WrapTerm::Fallthrough(next) => {
                for &word in &window[block.start..block.end] {
                    exec_wrap_word(&mut state, word);
                }
                propagate_edge(
                    cfg,
                    block_idx,
                    0,
                    block.start,
                    *next,
                    &state,
                    allow_backedges,
                    &mut edge_in,
                    &mut incoming,
                    &mut worklist,
                );
            }
            WrapTerm::Jump(target) => {
                for &word in &window[block.start..block.end - 2] {
                    exec_wrap_word(&mut state, word);
                }
                exec_wrap_word(&mut state, window[block.end - 1]);
                propagate_edge(
                    cfg,
                    block_idx,
                    0,
                    block.start,
                    *target,
                    &state,
                    allow_backedges,
                    &mut edge_in,
                    &mut incoming,
                    &mut worklist,
                );
            }
            WrapTerm::Branch {
                target,
                fallthrough,
                likely,
            } => {
                for &word in &window[block.start..block.end - 2] {
                    exec_wrap_word(&mut state, word);
                }
                let branch_word = window[block.end - 2];
                let delay_word = window[block.end - 1];
                let guards = extract_branch_rem_guards(branch_word, block_idx, &state);
                let loop_test = (branch_word >> 26 == 0x07
                    && (branch_word >> 16) & 31 == 0
                    && cfg.by_start.get(target).is_some_and(|&succ| {
                        cfg.dma_loop_backedges.contains(&(block_idx, succ))
                    }))
                    .then(|| state.regs[((branch_word >> 21) & 31) as usize]);
                let (taken_exhausted, fall_exhausted) =
                    extract_branch_exhausted_proofs(branch_word, &state);
                let mut taken_state = state.clone();
                let mut fall_state = state;
                if let Some((taken_guard, fall_guard)) = guards {
                    taken_state.rem_guard = Some(taken_guard);
                    fall_state.rem_guard = Some(fall_guard);
                }
                if let Some(proof) = taken_exhausted {
                    taken_state.exit_proof = Some(proof);
                }
                if let Some(proof) = fall_exhausted {
                    fall_state.exit_proof = Some(proof);
                }
                exec_wrap_word(&mut taken_state, delay_word);
                if let Some(tested) = loop_test {
                    taken_state.restore_loop_cap(tested);
                }
                if !*likely {
                    exec_wrap_word(&mut fall_state, delay_word);
                }
                propagate_edge(
                    cfg,
                    block_idx,
                    1,
                    block.start,
                    *target,
                    &taken_state,
                    allow_backedges,
                    &mut edge_in,
                    &mut incoming,
                    &mut worklist,
                );
                propagate_edge(
                    cfg,
                    block_idx,
                    0,
                    block.start,
                    *fallthrough,
                    &fall_state,
                    allow_backedges,
                    &mut edge_in,
                    &mut incoming,
                    &mut worklist,
                );
            }
            WrapTerm::Call { target_va, next } => {
                for &word in &window[block.start..block.end - 2] {
                    exec_wrap_word(&mut state, word);
                }
                // MIPS-III `jal` writes `$ra = pc + 8` BEFORE executing its delay slot.
                // Reject calls whose delay slot mutates `$ra` away from `return_va`,
                // which would redirect the callee's return past the modeled `next` block.
                let return_va = entry_va.wrapping_add((block.end as u32).wrapping_mul(4));
                state.set_reg(31, WrapVal::Const(return_va));
                exec_wrap_word(&mut state, window[block.end - 1]);
                if state.regs[31] != WrapVal::Const(return_va) {
                    return None;
                }
                if let Some(min_escaped) = state.min_escaped_stack_offset {
                    match state.regs[29] {
                        WrapVal::Stack(cur_sp)
                            if cur_sp
                                .checked_add(0x10)
                                .is_some_and(|arg_end| min_escaped >= arg_end) => {}
                        _ => return None,
                    }
                }
                if *target_va == os_pi_start_dma {
                    dma_call_state = Some(state.clone());
                    state.clobber_call(0x1c, true, None);
                    state.reset_stepped_after_dma_call();
                } else {
                    let summary = callee_summaries.get(target_va);
                    if let Some(trusted) = summary.and_then(|s| s.trusted_global_words) {
                        // The running-thread trust holds only if this wrapper
                        // never published a stack address that could reach
                        // the trusted words.
                        if summary.is_some_and(|s| {
                            s.thread_global_trust_violated || s.may_clobber_caller_frame
                        }) || state.stack_ptr_in_untrusted_mem
                            || state
                                .maybe_stack_globals
                                .iter()
                                .any(|&g| trusted.overlaps(GlobalWordSpan::bytes(g, 4)))
                        {
                            return None;
                        }
                    }
                    state.clobber_call(0x10, false, summary);
                }
                propagate_edge(
                    cfg,
                    block_idx,
                    0,
                    block.start,
                    *next,
                    &state,
                    allow_backedges,
                    &mut edge_in,
                    &mut incoming,
                    &mut worklist,
                );
            }
            WrapTerm::Return | WrapTerm::AbortTrap => {
                for &word in &window[block.start..block.end - 2] {
                    exec_wrap_word(&mut state, word);
                }
                exec_wrap_word(&mut state, window[block.end - 1]);
                return_states.insert(block_idx, state);
            }
        }
    }

    Some(PassResult {
        dma_call_state: dma_call_state?,
        return_states,
    })
}

#[allow(clippy::too_many_arguments)]
fn propagate_edge(
    cfg: &WrapCfg,
    source_block_idx: usize,
    edge_tag: u8,
    _source_word_start: usize,
    target_word_start: usize,
    outgoing: &WrapState,
    allow_backedges: bool,
    edge_in: &mut [BTreeMap<(usize, u8), WrapState>],
    incoming: &mut [Option<WrapState>],
    worklist: &mut BTreeSet<usize>,
) {
    let Some(&succ_idx) = cfg.by_start.get(&target_word_start) else {
        return;
    };
    if !allow_backedges && cfg.natural_backedges.contains(&(source_block_idx, succ_idx)) {
        return;
    }
    let slot = edge_in[succ_idx].entry((source_block_idx, edge_tag));
    let edge_changed = match slot {
        std::collections::btree_map::Entry::Occupied(mut occ) => {
            if occ.get() == outgoing {
                false
            } else {
                occ.insert(outgoing.clone());
                true
            }
        }
        std::collections::btree_map::Entry::Vacant(vac) => {
            vac.insert(outgoing.clone());
            true
        }
    };
    if !edge_changed {
        return;
    }
    let mut entry_edges: Vec<(usize, &WrapState)> = Vec::new();
    let mut dma_backedges: Vec<&WrapState> = Vec::new();
    let mut has_other_backedge = false;
    for (&(pred_idx, _), state) in &edge_in[succ_idx] {
        if pred_idx != usize::MAX && cfg.dma_loop_backedges.contains(&(pred_idx, succ_idx)) {
            dma_backedges.push(state);
        } else if pred_idx != usize::MAX && cfg.natural_backedges.contains(&(pred_idx, succ_idx)) {
            has_other_backedge = true;
            entry_edges.push((pred_idx, state));
        } else {
            entry_edges.push((pred_idx, state));
        }
    }
    let all_entries_outside_loop = entry_edges
        .iter()
        .all(|&(pred, _)| pred == usize::MAX || !cfg.dma_loop_blocks.contains(&pred));
    let use_loop_header_join = !dma_backedges.is_empty()
        && !has_other_backedge
        && !entry_edges.is_empty()
        && all_entries_outside_loop;
    let joined = if use_loop_header_join {
        let mut fwd_joined: Option<WrapState> = None;
        for &(_, state) in &entry_edges {
            fwd_joined = Some(match fwd_joined {
                Some(prev) => prev.join_strict(state),
                None => state.clone(),
            });
        }
        let mut back_joined: Option<WrapState> = None;
        for &state in &dma_backedges {
            back_joined = Some(match back_joined {
                Some(prev) => prev.join_strict(state),
                None => state.clone(),
            });
        }
        match (fwd_joined, back_joined) {
            (Some(fwd), Some(back)) => Some(fwd.join_loop_header(&back)),
            _ => None,
        }
    } else {
        let mut all_joined: Option<WrapState> = None;
        for state in edge_in[succ_idx].values() {
            all_joined = Some(match all_joined {
                Some(prev) => prev.join_strict(state),
                None => state.clone(),
            });
        }
        if dma_backedges.is_empty() && !has_other_backedge {
            if let Some(joined_state) = all_joined.as_mut() {
                synthesize_min_clamp_chunks(succ_idx, &edge_in[succ_idx], joined_state);
            }
        }
        all_joined
    };
    if incoming[succ_idx] != joined {
        incoming[succ_idx] = joined;
        worklist.insert(succ_idx);
    }
}

fn blocks_in_dma_loop(
    blocks: &[WrapBlock],
    by_start: &BTreeMap<usize, usize>,
    dma_call_block: usize,
) -> Option<BTreeSet<usize>> {
    let WrapTerm::Call { next, .. } = blocks[dma_call_block].term else {
        return None;
    };
    let &next_block = by_start.get(&next)?;
    let mut from_next = BTreeSet::new();
    let mut queue = VecDeque::from([next_block]);
    while let Some(b) = queue.pop_front() {
        if !from_next.insert(b) {
            continue;
        }
        for idx in block_successors(&blocks[b], by_start) {
            queue.push_back(idx);
        }
    }
    if !from_next.contains(&dma_call_block) {
        return None;
    }
    let mut rev: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for &b in &from_next {
        for idx in block_successors(&blocks[b], by_start) {
            rev.entry(idx).or_default().push(b);
        }
    }
    let mut loop_blocks = BTreeSet::new();
    let mut bq = VecDeque::from([dma_call_block]);
    while let Some(b) = bq.pop_front() {
        if !loop_blocks.insert(b) {
            continue;
        }
        if let Some(preds) = rev.get(&b) {
            for &p in preds {
                if from_next.contains(&p) {
                    bq.push_back(p);
                }
            }
        }
    }
    Some(loop_blocks)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CalleeVal {
    Bottom,
    Initial(u8),
    Sp(i32),
    /// Caller-supplied pointer argument (`$a0..$a3`, arg mask `u8` in bits
    /// `0..4`) plus a proven non-negative byte offset `<= 0x7fff`. Because every
    /// wrapper call proves `min_escaped_stack_offset >= caller_sp + 0x10` and
    /// `!sp_escaped`, stores at non-negative offsets from `CallerPtr` cannot
    /// alias `[current_sp, 0x10)`.
    CallerPtr(u8, u32),
    /// Pointer loaded from a constant static address (`arg_mask == 0`) or from
    /// an incoming pointer chain (`arg_mask != 0`) plus a proven non-negative
    /// byte offset `<= 0x7fff`.
    GlobalPtr(u8, u32),
    Const(u32),
    Unknown,
}

impl CalleeVal {
    fn join(self, other: Self) -> Self {
        match (self, other) {
            (CalleeVal::Bottom, x) | (x, CalleeVal::Bottom) => x,
            (a, b) if a == b => a,
            (
                CalleeVal::CallerPtr(m1, a) | CalleeVal::GlobalPtr(m1, a),
                CalleeVal::CallerPtr(m2, b) | CalleeVal::GlobalPtr(m2, b),
            ) => CalleeVal::CallerPtr(m1 | m2, a.max(b)),
            _ => CalleeVal::Unknown,
        }
    }
}

/// Caller-saved GPRs outside `$a0..$a3` and `$ra` (`$at`, `$v0..$v1`, `$t0..$t9`,
/// `$k0..$k1`, `$gp`). Used to detect callees that read uninitialized caller-
/// saved registers implicitly from their caller.
const CALLER_SAVED_NON_ARG_MASK: u32 = (1u32 << 1)
    | (1u32 << 2)
    | (1u32 << 3)
    | (0xffu32 << 8)
    | (1u32 << 24)
    | (1u32 << 25)
    | (1u32 << 26)
    | (1u32 << 27)
    | (1u32 << 28);

fn word_read_gprs(word: u32) -> u32 {
    let op = word >> 26;
    let rs = ((word >> 21) & 0x1f) as usize;
    let rt = ((word >> 16) & 0x1f) as usize;
    let b = |r: usize| if r == 0 { 0 } else { 1u32 << r };
    match op {
        0x00 => {
            let funct = word & 0x3f;
            match funct {
                0x00 | 0x02 | 0x03 | 0x38 | 0x3a | 0x3b | 0x3c | 0x3e | 0x3f => b(rt),
                0x08 | 0x09 | 0x11 | 0x13 => b(rs),
                0x0c | 0x0d | 0x0f | 0x10 | 0x12 => 0,
                _ => b(rs) | b(rt),
            }
        }
        0x01 | 0x06 | 0x07 | 0x16 | 0x17 => b(rs),
        0x02 | 0x03 | 0x0f => 0,
        0x04 | 0x05 | 0x14 | 0x15 => b(rs) | b(rt),
        0x08..=0x0e | 0x18 | 0x19 => b(rs),
        0x10..=0x13 => {
            let sub = (word >> 21) & 0x1f;
            if matches!(sub, 0x04 | 0x05 | 0x06) {
                b(rt)
            } else {
                0
            }
        }
        // Partial loads read both base `rs` and merged destination `rt`.
        0x1a | 0x1b | 0x22 | 0x26 => b(rs) | b(rt),
        // Full loads, cache/pref ops (`rt` is op/hint, not a GPR), and coprocessor loads/stores read base `rs`.
        0x20 | 0x21 | 0x23 | 0x24 | 0x25 | 0x27 | 0x2f | 0x30 | 0x31 | 0x32 | 0x33 | 0x34 | 0x35
        | 0x36 | 0x37 | 0x39 | 0x3a | 0x3d | 0x3e => b(rs),
        // Integer stores read both base `rs` and value `rt`.
        0x28..=0x2e | 0x38 | 0x3c | 0x3f => b(rs) | b(rt),
        _ => b(rs) | b(rt),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CalleeStoreTarget {
    /// Strictly inside the callee's private stack frame (`end <= 0`).
    OwnFramePrivate,
    /// Inside the caller-visible o32 incoming argument home area (`0 < end <= 0x10`).
    ArgSaveArea,
    /// Aligned 4-byte `sw` at `imm >= 0` onto a single exact incoming `CallerPtr`.
    CallerPtrWord { arg_mask: u8, off: u32, imm: i32 },
    /// Any other memory destination (globals, `GlobalPtr`, non-word, unknown).
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnprovenWrite {
    None,
    /// Every unproven non-Const store so far was an aligned 4-byte `sw` at
    /// `imm >= 0` onto a single exact incoming `CallerPtr(arg_mask, _)` within
    /// byte range `[min_off, max_off + 4)` (e.g., `mq->validCount`/`mq->first`
    /// at offsets 8..16 in `osRecvMesg`, disjoint from `mq->fullqueue` at 4).
    SingleCallerBase {
        arg_mask: u8,
        min_off: i32,
        max_off: i32,
    },
    Poisoned,
}

impl UnprovenWrite {
    fn join(self, other: Self) -> Self {
        match (self, other) {
            (UnprovenWrite::None, x) | (x, UnprovenWrite::None) => x,
            (
                UnprovenWrite::SingleCallerBase {
                    arg_mask: m1,
                    min_off: lo1,
                    max_off: hi1,
                },
                UnprovenWrite::SingleCallerBase {
                    arg_mask: m2,
                    min_off: lo2,
                    max_off: hi2,
                },
            ) if m1 == m2 && m1.count_ones() == 1 => UnprovenWrite::SingleCallerBase {
                arg_mask: m1,
                min_off: lo1.min(lo2),
                max_off: hi1.max(hi2),
            },
            _ => UnprovenWrite::Poisoned,
        }
    }

    fn is_load_disjoint(self, base: CalleeVal, imm: i32) -> bool {
        match self {
            UnprovenWrite::None => true,
            UnprovenWrite::SingleCallerBase {
                arg_mask,
                min_off,
                max_off,
            } => match base {
                CalleeVal::CallerPtr(m, off)
                    if m == arg_mask && m.count_ones() == 1 && imm >= 0 =>
                {
                    let Some(load_off) = i32::try_from(off).ok().and_then(|o| o.checked_add(imm))
                    else {
                        return false;
                    };
                    let Some(load_end) = load_off.checked_add(4) else {
                        return false;
                    };
                    let Some(write_end) = max_off.checked_add(4) else {
                        return false;
                    };
                    load_end <= min_off || load_off >= write_end
                }
                _ => false,
            },
            UnprovenWrite::Poisoned => false,
        }
    }
}

/// Constant-address global words, as a byte span `[lo, end)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GlobalWordSpan {
    lo: u32,
    end: u32,
}

impl GlobalWordSpan {
    fn bytes(addr: u32, width: u32) -> Self {
        Self {
            lo: addr,
            end: addr.saturating_add(width),
        }
    }

    fn union(a: Option<Self>, b: Option<Self>) -> Option<Self> {
        match (a, b) {
            (Some(x), Some(y)) => Some(Self {
                lo: x.lo.min(y.lo),
                end: x.end.max(y.end),
            }),
            (x, None) | (None, x) => x,
        }
    }

    fn overlaps(self, other: Self) -> bool {
        self.lo < other.end && other.lo < self.end
    }
}

/// KSEG0 view of RDRAM including the Expansion Pak window; a word read here
/// through a constant address names a global, never a register-relative slot.
const KSEG0_RDRAM_GLOBALS: std::ops::Range<u32> = 0x8000_0000..0x8080_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CalleeSummary {
    /// True if the callee (or any nested callee it invokes) may store outside
    /// its own frame `[callee_sp, 0x10)` via a pointer not proven to be a
    /// non-negative `CallerPtr`/`GlobalPtr` or `Const` global address.
    may_clobber_caller_frame: bool,
    /// Bitmask (`bit 0..3` for `$a0..$a3`) of incoming arguments that the callee
    /// (or a nested callee) mutated via non-monotone arithmetic (`0x0f` if an
    /// untrackable widened pointer was mutated).
    mutated_caller_arg_mask: u8,
    /// Bitmask (`bit 0..3` for `$a0..$a3`) of incoming arguments relied upon as
    /// non-negative `CallerPtr`/`GlobalPtr` store bases.
    stored_via_caller_arg_mask: u8,
    /// Bitmask of caller-saved non-argument GPRs read before being written on
    /// all paths inside this callee (transitively).
    reads_uninit_caller_saved: u32,
    /// Bitmask of caller-saved non-argument GPRs written on EVERY return path
    /// of this callee (e.g., `$v0` returned by `__osDisableInt`/`__osPopThread`).
    must_written_caller_saved: u32,
    /// True if the callee (or any nested callee) may store a synthesized /
    /// non-thread-context value into memory.
    may_write_crafted_mem: bool,
    /// True if the callee (or any nested callee) may store an unproven
    /// non-`Const` value to memory (blocking `GlobalPtr`/`loaded_ptr_regs`
    /// laundering).
    may_write_unproven_ptr: bool,
    /// True if the callee (or any nested callee) may store ANY non-`Const`
    /// value (even from `safe_mem_regs`, `$gp`, `$s*`, or clean loads) to any
    /// destination outside its strictly private stack frame (`end <= 0`).
    may_store_nonconst_nonprivate: bool,
    /// True if the callee (or any nested callee) writes a non-safe value to COP0.
    may_taint_cop0: bool,
    /// True if the callee (or any nested callee) writes a non-safe value to
    /// COP1/COP2 or executes FP compute.
    may_taint_cop1: bool,
    /// Bitmask (`bit 0..3` for `$a0..$a3`) of incoming argument registers that
    /// the callee (or a nested callee) may store directly to memory.
    stored_arg_mask: u8,
    /// Bitmask (`bit 0..3` for `$a0..$a3`) of incoming arguments that are ONLY
    /// stored via `sw` at a single proven small struct offset (`0 <= imm < 0x40`,
    /// such as `__osEnqueueThread`'s `sw $a0, 8($a1)` for `t->queue`) onto an
    /// unmodified incoming pointer register (`$a0..$a3`).
    stored_arg_small_field_only: u8,
    /// Bitmask (`bit 0..3`) per incoming stored argument `k` (`0..4`) of
    /// incoming pointer registers used as the store base for
    /// `stored_arg_small_field_only` stores.
    stored_arg_base_mask: [u8; 4],
    /// True if every return path leaves `$v0` holding a clean memory-loaded or
    /// zero value (and `may_write_crafted_mem` is false).
    returns_clean_loaded_v0: bool,
    /// `Some(arg_mask)` iff every return path leaves `$v0` holding a proven
    /// unmutated `CallerPtr(m, 0)` / `GlobalPtr(m, 0)` (such as `__osPopThread`
    /// returning `*queue`), where `arg_mask` is the union of contributing
    /// incoming `$a0..$a3` bits (`0` if loaded purely from a `Const` global).
    returned_v0_ptr_arg_mask: Option<u8>,
    /// Global words read as `GlobalPtr` only under the running-thread trust
    /// (see [`CalleeState::thread_global_trust`]), transitively.
    trusted_global_words: Option<GlobalWordSpan>,
    /// Constant-address global bytes that may have received a non-`Const`
    /// value (a possible published stack address), transitively.
    nonconst_const_stores: Option<GlobalWordSpan>,
    /// A trusted global word may have received a non-`Const` value inside
    /// the verified callee tree.
    thread_global_trust_violated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CalleeState {
    regs: [CalleeVal; 32],
    /// Aligned 4-byte slots in the callee's active frame and (when
    /// `allow_caller_ptr` is enabled) the o32 incoming arg save area `< 0x10`.
    own_frame: BTreeMap<i32, CalleeVal>,
    sp_escaped: bool,
    allow_caller_ptr: bool,
    /// Set if any instruction mutates a `CallerPtr` or `GlobalPtr` via a
    /// negative offset or non-comparison/non-copy arithmetic; clears
    /// `own_frame` across subsequent nested calls.
    caller_ptr_mutated: bool,
    /// Bitmask (`bit 0..3` for `$a0..$a3`) of incoming arguments whose
    /// `CallerPtr`/`GlobalPtr` derivation was mutated via non-monotone ops.
    mutated_caller_arg_mask: u8,
    /// Bitmask of GPRs that held `CallerPtr`/`GlobalPtr` on at least one edge
    /// before widening to `Unknown` on a join; cleared on overwrite, and triggers
    /// `caller_ptr_mutated` if read by a non-comparison/non-copy pointer op.
    maybe_ptr_regs: u32,
    /// Monotone summary flag: true once any store outside `[callee_sp, 0x10)`
    /// uses an unproven base or negative offset on `CallerPtr`/`GlobalPtr`.
    may_clobber_caller_frame: bool,
    /// Bitmask (`bit 0..3` for `$a0..$a3`) of incoming arguments relied upon as
    /// non-negative `CallerPtr`/`GlobalPtr` store bases.
    stored_via_caller_arg_mask: u8,
    /// Must-written bitmask of `CALLER_SAVED_NON_ARG_MASK` registers.
    written_caller_saved: u32,
    /// May-read bitmask of `CALLER_SAVED_NON_ARG_MASK` registers read before
    /// being written on all paths.
    reads_uninit_caller_saved: u32,
    /// Must-be-safe-for-thread-context GPRs (initial `$zero`/`$s0..$s7`/`$gp`/
    /// `$sp`/`$fp`/`$ra`, clean `lw`/`ld` loads, or untainted `mfc0`/`cfc1`).
    safe_mem_regs: u32,
    /// Must-have-been-loaded (or `$zero`) GPRs for `returns_clean_loaded_v0`.
    clean_loaded_regs: u32,
    /// Must-have-been-loaded unmodified words from non-stack memory while
    /// `!sp_escaped && !caller_ptr_mutated` (cannot alias `[callee_sp, 0)` even
    /// after storing constants like `&__osRunQueue` to memory).
    loaded_ptr_regs: u32,
    /// Must-bitmask of GPRs holding an unmodified word loaded from memory while
    /// `unproven_ptr_write == UnprovenWrite::None` (so storing it back to memory,
    /// e.g. `osRecvMesg`'s `*msg = mq->msg[mq->first]` after `Const` thread-state
    /// writes, cannot launder a computed pointer).
    unproven_clean_load_regs: u32,
    /// Must-provenance of incoming arguments per GPR: `Some(mask)` iff EVERY
    /// path reaching this point holds an unmodified incoming `$a{k}` with bit
    /// `k` in `mask`; `None` if any path may hold a non-argument value.
    initial_arg_mask: [Option<u8>; 32],
    /// Incoming argument bits (`0..4` for `$a0..$a3`) stored to memory.
    stored_arg_mask: u8,
    /// Incoming argument bits (`0..4`) stored outside a small struct-header
    /// field (`sw` at `0 <= imm < 0x40` onto an unmodified incoming pointer).
    stored_arg_wide_mask: u8,
    /// Incoming argument pointer bases (`0..4`) per stored arg `k` (`0..4`).
    stored_arg_base_mask: [u8; 4],
    /// True once any store writes a non-safe/crafted value to memory.
    may_write_crafted_mem: bool,
    /// Tracks stores of unproven non-`Const` values to non-private memory.
    unproven_ptr_write: UnprovenWrite,
    /// True once any non-`Const` store targets memory outside `OwnFramePrivate`.
    may_store_nonconst_nonprivate: bool,
    /// True once a non-safe GPR is moved into COP0.
    cop0_tainted: bool,
    /// True once a non-safe GPR is moved into COP1/2 or FP compute executes.
    cop_data_tainted: bool,
    /// Set only while verifying the recognized `osStartThread` under the
    /// recognized `osRecvMesg`. There, a word loaded from a constant KSEG0
    /// RDRAM address stays `GlobalPtr` after an unproven thread-queue write
    /// (`__osEnqueueThread`'s `pred->next = t`). This trusts the libultra
    /// invariant that the running `OSThread` is never inside the DMA
    /// wrapper's freshly pushed frame; the words read are recorded in
    /// `trusted_global_words`, and the wrapper must prove it never stored a
    /// stack address that could reach them.
    thread_global_trust: bool,
    trusted_global_words: Option<GlobalWordSpan>,
    /// Constant-address global bytes that received a non-`Const` value.
    nonconst_const_stores: Option<GlobalWordSpan>,
    thread_global_trust_violated: bool,
}

impl CalleeState {
    fn entry(allow_caller_ptr: bool) -> Self {
        let mut regs = [CalleeVal::Unknown; 32];
        regs[0] = CalleeVal::Const(0);
        if allow_caller_ptr {
            for k in 0..4usize {
                regs[4 + k] = CalleeVal::CallerPtr(1u8 << k, 0);
            }
        }
        for reg in 16..=23 {
            regs[reg] = CalleeVal::Initial(reg as u8);
        }
        regs[29] = CalleeVal::Sp(0);
        regs[30] = CalleeVal::Initial(30);
        regs[31] = CalleeVal::Initial(31);
        let mut initial_arg_mask = [None; 32];
        for k in 0..4usize {
            initial_arg_mask[4 + k] = Some(1u8 << k);
        }
        let safe_mem_regs = (1u32 << 0)
            | (0xffu32 << 16)
            | (1u32 << 28)
            | (1u32 << 29)
            | (1u32 << 30)
            | (1u32 << 31);
        Self {
            regs,
            own_frame: BTreeMap::new(),
            sp_escaped: false,
            allow_caller_ptr,
            caller_ptr_mutated: false,
            mutated_caller_arg_mask: 0,
            maybe_ptr_regs: 0,
            may_clobber_caller_frame: false,
            stored_via_caller_arg_mask: 0,
            written_caller_saved: 0,
            reads_uninit_caller_saved: 0,
            safe_mem_regs,
            clean_loaded_regs: 1u32 << 0,
            loaded_ptr_regs: 0,
            unproven_clean_load_regs: 1u32 << 0,
            initial_arg_mask,
            stored_arg_mask: 0,
            stored_arg_wide_mask: 0,
            stored_arg_base_mask: [0u8; 4],
            may_write_crafted_mem: false,
            unproven_ptr_write: UnprovenWrite::None,
            may_store_nonconst_nonprivate: false,
            cop0_tainted: false,
            cop_data_tainted: false,
            thread_global_trust: false,
            trusted_global_words: None,
            nonconst_const_stores: None,
            thread_global_trust_violated: false,
        }
    }

    fn set_reg(&mut self, reg: usize, value: CalleeVal) {
        if reg == 0 {
            return;
        }
        if reg != 29 && matches!(value, CalleeVal::Sp(_)) {
            self.sp_escaped = true;
        }
        self.regs[reg] = value;
        let bit = 1u32 << reg;
        self.written_caller_saved |= bit & CALLER_SAVED_NON_ARG_MASK;
        self.safe_mem_regs &= !bit;
        self.clean_loaded_regs &= !bit;
        self.loaded_ptr_regs &= !bit;
        self.unproven_clean_load_regs &= !bit;
        self.maybe_ptr_regs &= !bit;
        self.initial_arg_mask[reg] = None;
    }

    fn note_mem_store_value(
        &mut self,
        val_reg: usize,
        is_cop_store: bool,
        small_field_base_arg: Option<u8>,
        store_target: CalleeStoreTarget,
    ) {
        if store_target != CalleeStoreTarget::OwnFramePrivate
            && (is_cop_store || (val_reg != 0 && !matches!(self.regs[val_reg], CalleeVal::Const(_))))
        {
            self.may_store_nonconst_nonprivate = true;
        }
        let record_unproven_ptr = |this: &mut Self| {
            let effect = match store_target {
                CalleeStoreTarget::OwnFramePrivate | CalleeStoreTarget::ArgSaveArea => {
                    UnprovenWrite::None
                }
                CalleeStoreTarget::CallerPtrWord { arg_mask, off, imm }
                    if arg_mask.count_ones() == 1 && imm >= 0 =>
                {
                    if let Some(eff) = i32::try_from(off)
                        .ok()
                        .and_then(|o| o.checked_add(imm))
                        .filter(|e| e.rem_euclid(4) == 0)
                    {
                        UnprovenWrite::SingleCallerBase {
                            arg_mask,
                            min_off: eff,
                            max_off: eff,
                        }
                    } else {
                        UnprovenWrite::Poisoned
                    }
                }
                _ => UnprovenWrite::Poisoned,
            };
            this.unproven_ptr_write = this.unproven_ptr_write.join(effect);
        };
        if is_cop_store {
            if self.cop_data_tainted {
                self.may_write_crafted_mem = true;
                record_unproven_ptr(self);
            }
            return;
        }
        if val_reg == 0 {
            return;
        }
        let bit = 1u32 << val_reg;
        if (self.safe_mem_regs & bit) != 0 {
            return;
        }
        if let Some(arg_bits) = self.initial_arg_mask[val_reg] {
            self.stored_arg_mask |= arg_bits;
            if let Some(base_bits) = small_field_base_arg {
                for k in 0..4usize {
                    if (arg_bits & (1u8 << k)) != 0 {
                        self.stored_arg_base_mask[k] |= base_bits;
                    }
                }
            } else {
                self.stored_arg_wide_mask |= arg_bits;
            }
        } else {
            self.may_write_crafted_mem = true;
            if !matches!(self.regs[val_reg], CalleeVal::Const(_))
                && (self.unproven_clean_load_regs & bit) == 0
            {
                record_unproven_ptr(self);
            }
        }
    }

    fn join(&self, other: &Self) -> Self {
        let mut regs = [CalleeVal::Bottom; 32];
        let mut maybe_ptr_regs = self.maybe_ptr_regs | other.maybe_ptr_regs;
        let mut lost_frame_ptr = false;
        for (idx, slot) in regs.iter_mut().enumerate() {
            let merged = self.regs[idx].join(other.regs[idx]);
            if idx != 0
                && (matches!(
                    self.regs[idx],
                    CalleeVal::CallerPtr(_, _) | CalleeVal::GlobalPtr(_, _)
                ) || matches!(
                    other.regs[idx],
                    CalleeVal::CallerPtr(_, _) | CalleeVal::GlobalPtr(_, _)
                ))
                && !matches!(
                    merged,
                    CalleeVal::CallerPtr(_, _) | CalleeVal::GlobalPtr(_, _)
                )
            {
                maybe_ptr_regs |= 1u32 << idx;
            }
            *slot = merged;
        }
        regs[0] = CalleeVal::Const(0);
        maybe_ptr_regs &= !1u32;
        let mut own_frame = BTreeMap::new();
        for (&offset, &left) in &self.own_frame {
            if let Some(&right) = other.own_frame.get(&offset) {
                let merged = left.join(right);
                if (matches!(
                    left,
                    CalleeVal::CallerPtr(_, _) | CalleeVal::GlobalPtr(_, _)
                ) || matches!(
                    right,
                    CalleeVal::CallerPtr(_, _) | CalleeVal::GlobalPtr(_, _)
                )) && !matches!(
                    merged,
                    CalleeVal::CallerPtr(_, _) | CalleeVal::GlobalPtr(_, _)
                ) {
                    lost_frame_ptr = true;
                }
                if merged != CalleeVal::Unknown {
                    own_frame.insert(offset, merged);
                }
            } else if matches!(
                left,
                CalleeVal::CallerPtr(_, _) | CalleeVal::GlobalPtr(_, _)
            ) {
                lost_frame_ptr = true;
            }
        }
        for (&offset, &right) in &other.own_frame {
            if !self.own_frame.contains_key(&offset)
                && matches!(
                    right,
                    CalleeVal::CallerPtr(_, _) | CalleeVal::GlobalPtr(_, _)
                )
            {
                lost_frame_ptr = true;
            }
        }
        let mut initial_arg_mask = [None; 32];
        for (idx, slot) in initial_arg_mask.iter_mut().enumerate() {
            *slot = match (self.initial_arg_mask[idx], other.initial_arg_mask[idx]) {
                (Some(a), Some(b)) => Some(a | b),
                _ => None,
            };
        }
        let mut stored_arg_base_mask = [0u8; 4];
        for (k, slot) in stored_arg_base_mask.iter_mut().enumerate() {
            *slot = self.stored_arg_base_mask[k] | other.stored_arg_base_mask[k];
        }
        Self {
            regs,
            own_frame,
            sp_escaped: self.sp_escaped || other.sp_escaped,
            allow_caller_ptr: self.allow_caller_ptr && other.allow_caller_ptr,
            caller_ptr_mutated: self.caller_ptr_mutated
                || other.caller_ptr_mutated
                || lost_frame_ptr,
            mutated_caller_arg_mask: self.mutated_caller_arg_mask
                | other.mutated_caller_arg_mask
                | if lost_frame_ptr { 0x0f } else { 0 },
            maybe_ptr_regs,
            may_clobber_caller_frame: self.may_clobber_caller_frame
                || other.may_clobber_caller_frame,
            stored_via_caller_arg_mask: self.stored_via_caller_arg_mask
                | other.stored_via_caller_arg_mask,
            written_caller_saved: self.written_caller_saved & other.written_caller_saved,
            reads_uninit_caller_saved: self.reads_uninit_caller_saved
                | other.reads_uninit_caller_saved,
            safe_mem_regs: (self.safe_mem_regs & other.safe_mem_regs) | 1u32,
            clean_loaded_regs: (self.clean_loaded_regs & other.clean_loaded_regs) | 1u32,
            loaded_ptr_regs: self.loaded_ptr_regs & other.loaded_ptr_regs,
            unproven_clean_load_regs: (self.unproven_clean_load_regs
                & other.unproven_clean_load_regs)
                | 1u32,
            initial_arg_mask,
            stored_arg_mask: self.stored_arg_mask | other.stored_arg_mask,
            stored_arg_wide_mask: self.stored_arg_wide_mask | other.stored_arg_wide_mask,
            stored_arg_base_mask,
            may_write_crafted_mem: self.may_write_crafted_mem || other.may_write_crafted_mem,
            unproven_ptr_write: self.unproven_ptr_write.join(other.unproven_ptr_write),
            may_store_nonconst_nonprivate: self.may_store_nonconst_nonprivate
                || other.may_store_nonconst_nonprivate,
            cop0_tainted: self.cop0_tainted || other.cop0_tainted,
            cop_data_tainted: self.cop_data_tainted || other.cop_data_tainted,
            thread_global_trust: self.thread_global_trust && other.thread_global_trust,
            trusted_global_words: GlobalWordSpan::union(
                self.trusted_global_words,
                other.trusted_global_words,
            ),
            nonconst_const_stores: GlobalWordSpan::union(
                self.nonconst_const_stores,
                other.nonconst_const_stores,
            ),
            thread_global_trust_violated: self.thread_global_trust_violated
                || other.thread_global_trust_violated,
        }
    }

    /// Whether a `lw` from constant address `addr` may stay `GlobalPtr`
    /// despite an unproven pointer write (see `thread_global_trust`).
    fn admits_thread_global_load(&self, addr: u32) -> bool {
        let word = GlobalWordSpan::bytes(addr, 4);
        self.thread_global_trust
            && !self.sp_escaped
            && addr.is_multiple_of(4)
            && KSEG0_RDRAM_GLOBALS.contains(&addr)
            && !self.nonconst_const_stores.is_some_and(|s| s.overlaps(word))
    }

    /// Record a store of a possibly non-`Const` value (`value_is_gpr_const`
    /// false; COP stores always count) to constant address `base + imm`.
    fn note_const_address_store(&mut self, base: u32, imm: i32, width: u32, value_is_gpr_const: bool) {
        if value_is_gpr_const {
            return;
        }
        let addr = base.wrapping_add(imm as u32);
        let span = GlobalWordSpan::bytes(addr & !3, (addr & 3) + width);
        self.nonconst_const_stores = GlobalWordSpan::union(self.nonconst_const_stores, Some(span));
        if self.trusted_global_words.is_some_and(|t| t.overlaps(span)) {
            self.thread_global_trust_violated = true;
        }
    }

    fn invalidate_own_frame_range(&mut self, start: i32, byte_len: i32) {
        let Some(end) = start.checked_add(byte_len) else {
            self.own_frame.clear();
            return;
        };
        self.own_frame
            .retain(|&slot, _| slot + 4 <= start || slot >= end);
    }

    /// Reject any direct stack store reaching the caller's preserved locals
    /// (`slot + width > 0x10`). Stores to `[0, 0x10)` are within MIPS o32's
    /// callee incoming argument save area (already clobbered by `clobber_call(0x10)`).
    fn check_and_apply_store(
        &mut self,
        base: CalleeVal,
        imm: i32,
        align_mask: i32,
        width: i32,
        val_reg: usize,
        is_cop_store: bool,
    ) -> bool {
        match base {
            CalleeVal::Sp(sp) => {
                let Some(raw) = sp.checked_add(imm) else {
                    return false;
                };
                let start = raw & align_mask;
                let Some(end) = start.checked_add(width) else {
                    return false;
                };
                if end > 0x10 {
                    return false;
                }
                self.invalidate_own_frame_range(start, width);
                let target = if end <= 0 {
                    CalleeStoreTarget::OwnFramePrivate
                } else {
                    CalleeStoreTarget::ArgSaveArea
                };
                self.note_mem_store_value(val_reg, is_cop_store, None, target);
                true
            }
            CalleeVal::Const(c) => {
                let value_is_gpr_const =
                    !is_cop_store && matches!(self.regs[val_reg], CalleeVal::Const(_));
                self.note_const_address_store(c, imm, width as u32, value_is_gpr_const);
                self.note_mem_store_value(val_reg, is_cop_store, None, CalleeStoreTarget::Other);
                true
            }
            CalleeVal::CallerPtr(arg_mask, off) | CalleeVal::GlobalPtr(arg_mask, off)
                if imm >= 0 && off.saturating_add(imm as u32) <= 0x7fff =>
            {
                if self.sp_escaped {
                    return false;
                }
                self.stored_via_caller_arg_mask |= arg_mask;
                if let CalleeVal::Sp(sp) = self.regs[29] {
                    self.own_frame.retain(|&slot, _| slot >= sp && slot < 0x10);
                } else {
                    self.own_frame.clear();
                }
                let target = match base {
                    CalleeVal::CallerPtr(m, o) if width == 4 && align_mask == !0 => {
                        CalleeStoreTarget::CallerPtrWord {
                            arg_mask: m,
                            off: o,
                            imm,
                        }
                    }
                    _ => CalleeStoreTarget::Other,
                };
                self.note_mem_store_value(val_reg, is_cop_store, None, target);
                true
            }
            _ => {
                if self.sp_escaped {
                    return false;
                }
                self.may_clobber_caller_frame = true;
                self.own_frame.clear();
                self.note_mem_store_value(val_reg, is_cop_store, None, CalleeStoreTarget::Other);
                true
            }
        }
    }

    fn clobber_nested_call(&mut self, nested: Option<CalleeSummary>) {
        // Check nested summary preconditions against the live argument state
        // BEFORE clobbering caller-saved registers.
        let mut returned_v0_ptr: Option<u8> = None;
        if let Some(summary) = nested {
            if summary.may_clobber_caller_frame {
                self.may_clobber_caller_frame = true;
            }
            for k in 0..4usize {
                if (summary.mutated_caller_arg_mask & (1u8 << k)) != 0 {
                    let arg_reg = 4 + k;
                    match self.regs[arg_reg] {
                        CalleeVal::CallerPtr(m, _) | CalleeVal::GlobalPtr(m, _) => {
                            self.caller_ptr_mutated = true;
                            self.mutated_caller_arg_mask |= m;
                            self.may_clobber_caller_frame = true;
                        }
                        _ if (self.maybe_ptr_regs & (1u32 << arg_reg)) != 0 => {
                            self.caller_ptr_mutated = true;
                            self.mutated_caller_arg_mask |= 0x0f;
                            self.may_clobber_caller_frame = true;
                        }
                        _ => {}
                    }
                }
            }
            if summary.may_write_crafted_mem {
                self.may_write_crafted_mem = true;
            }
            if summary.may_write_unproven_ptr {
                self.unproven_ptr_write = UnprovenWrite::Poisoned;
            }
            if summary.may_store_nonconst_nonprivate {
                self.may_store_nonconst_nonprivate = true;
            }
            if summary.may_taint_cop0 {
                self.cop0_tainted = true;
            }
            if summary.may_taint_cop1 {
                self.cop_data_tainted = true;
            }
            self.reads_uninit_caller_saved |=
                summary.reads_uninit_caller_saved & !self.written_caller_saved;
            if (summary.reads_uninit_caller_saved & self.maybe_ptr_regs) != 0 {
                self.caller_ptr_mutated = true;
                self.mutated_caller_arg_mask |= 0x0f;
                self.may_clobber_caller_frame = true;
            }
            let mut uninit_bits = summary.reads_uninit_caller_saved;
            while uninit_bits != 0 {
                let r = uninit_bits.trailing_zeros() as usize;
                uninit_bits &= uninit_bits - 1;
                if let CalleeVal::CallerPtr(m, _) | CalleeVal::GlobalPtr(m, _) = self.regs[r] {
                    self.caller_ptr_mutated = true;
                    self.mutated_caller_arg_mask |= m;
                    self.may_clobber_caller_frame = true;
                }
            }
            if let Some(ret_arg_mask) = summary.returned_v0_ptr_arg_mask {
                if self.allow_caller_ptr
                    && !self.caller_ptr_mutated
                    && !summary.may_write_unproven_ptr
                {
                    let mut mapped_mask = 0u8;
                    let mut all_valid = true;
                    if ret_arg_mask == 0 && self.unproven_ptr_write != UnprovenWrite::None {
                        all_valid = false;
                    }
                    for k in 0..4usize {
                        if (ret_arg_mask & (1u8 << k)) != 0 {
                            let arg_val = self.regs[4 + k];
                            if !self.unproven_ptr_write.is_load_disjoint(arg_val, 0) {
                                all_valid = false;
                                break;
                            }
                            match arg_val {
                                CalleeVal::CallerPtr(m, _) | CalleeVal::GlobalPtr(m, _) => {
                                    mapped_mask |= m;
                                }
                                CalleeVal::Const(_) => {}
                                _ if !self.sp_escaped
                                    && (self.loaded_ptr_regs & (1u32 << (4 + k))) != 0 => {}
                                _ => {
                                    all_valid = false;
                                }
                            }
                        }
                    }
                    if all_valid {
                        returned_v0_ptr = Some(mapped_mask);
                    }
                }
            }
            for k in 0..4usize {
                if (summary.stored_via_caller_arg_mask & (1u8 << k)) != 0 {
                    match self.regs[4 + k] {
                        CalleeVal::CallerPtr(m, _) | CalleeVal::GlobalPtr(m, _)
                            if !self.caller_ptr_mutated =>
                        {
                            self.stored_via_caller_arg_mask |= m;
                        }
                        CalleeVal::Const(_) if !self.caller_ptr_mutated => {}
                        _ if !self.caller_ptr_mutated
                            && !self.sp_escaped
                            && (self.loaded_ptr_regs & (1u32 << (4 + k))) != 0 => {}
                        _ => {
                            self.may_clobber_caller_frame = true;
                        }
                    }
                }
                if (summary.stored_arg_mask & (1u8 << k)) != 0 {
                    self.note_mem_store_value(4 + k, false, None, CalleeStoreTarget::Other);
                }
            }
            self.written_caller_saved |= summary.must_written_caller_saved;
            self.nonconst_const_stores =
                GlobalWordSpan::union(self.nonconst_const_stores, summary.nonconst_const_stores);
            self.trusted_global_words =
                GlobalWordSpan::union(self.trusted_global_words, summary.trusted_global_words);
            self.thread_global_trust_violated |= summary.thread_global_trust_violated
                || self.trusted_global_words.is_some_and(|t| {
                    self.nonconst_const_stores.is_some_and(|c| c.overlaps(t))
                });
        }
        // Clobber every register not proven preserved across verified callees
        // (`$s0..$s7` = 16..=23, `$sp` = 29, `$fp` = 30), including `$k0`, `$k1`, `$gp`, `$ra`.
        for reg in [
            1usize, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 24, 25, 26, 27, 28, 31,
        ] {
            if matches!(
                self.regs[reg],
                CalleeVal::CallerPtr(_, _) | CalleeVal::GlobalPtr(_, _)
            ) {
                self.maybe_ptr_regs |= 1u32 << reg;
            }
            self.regs[reg] = CalleeVal::Unknown;
            let bit = 1u32 << reg;
            self.safe_mem_regs &= !bit;
            self.clean_loaded_regs &= !bit;
            self.loaded_ptr_regs &= !bit;
            self.unproven_clean_load_regs &= !bit;
            self.initial_arg_mask[reg] = None;
        }
        if let Some(m) = returned_v0_ptr {
            self.regs[2] = CalleeVal::GlobalPtr(m, 0);
            self.maybe_ptr_regs &= !(1u32 << 2);
            self.unproven_clean_load_regs |= 1u32 << 2;
        }
        if let Some(summary) = nested {
            if !self.may_write_crafted_mem && summary.returns_clean_loaded_v0 {
                self.safe_mem_regs |= 1u32 << 2;
                self.clean_loaded_regs |= 1u32 << 2;
            }
        }
        let nested_clobbers_frame = nested.is_some_and(|s| s.may_clobber_caller_frame);
        if self.caller_ptr_mutated {
            self.may_clobber_caller_frame = true;
        }
        if self.sp_escaped
            || self.caller_ptr_mutated
            || self.may_clobber_caller_frame
            || nested_clobbers_frame
        {
            self.own_frame.clear();
            return;
        }
        if let CalleeVal::Sp(sp) = self.regs[29] {
            if let Some(preserved_floor) = sp.checked_add(0x10) {
                self.own_frame.retain(|&offset, _| offset >= preserved_floor);
            } else {
                self.own_frame.clear();
            }
        } else {
            self.own_frame.clear();
        }
    }

    fn callee_saved_restored(&self) -> bool {
        if self.regs[29] != CalleeVal::Sp(0) || self.regs[30] != CalleeVal::Initial(30) {
            return false;
        }
        (16usize..=23).all(|r| self.regs[r] == CalleeVal::Initial(r as u8))
    }
}

fn exec_callee_word(state: &mut CalleeState, word: u32) -> bool {
    let op = word >> 26;
    let rs = ((word >> 21) & 0x1f) as usize;
    let rt = ((word >> 16) & 0x1f) as usize;
    let rd = ((word >> 11) & 0x1f) as usize;
    let imm = (word & 0xffff) as i16 as i32;
    let uimm = word & 0xffff;

    let read_gprs = word_read_gprs(word);
    state.reads_uninit_caller_saved |=
        read_gprs & CALLER_SAVED_NON_ARG_MASK & !state.written_caller_saved;

    // A MIPS o32 callee may only read incoming callee-saved `$s0..$s7`/`$fp`
    // (`CalleeVal::Initial(16..=23 | 30)`) to save them to its own stack frame.
    // Reading an incoming callee-saved register in arithmetic or non-frame
    // stores could manipulate an escaped wrapper stack pointer held in `$s*`.
    let mut check_saved = read_gprs;
    while check_saved != 0 {
        let r = check_saved.trailing_zeros() as usize;
        check_saved &= check_saved - 1;
        if matches!(state.regs[r], CalleeVal::Initial(reg) if matches!(reg, 16..=23 | 30)) {
            let save_width = if op == 0x3f { 8 } else { 4 };
            let is_own_frame_save = matches!(op, 0x2b | 0x3f)
                && matches!(
                    state.regs[rs],
                    CalleeVal::Sp(sp)
                        if sp
                            .checked_add(imm)
                            .and_then(|start| start.checked_add(save_width))
                            .is_some_and(|end| end <= 0)
                )
                && rt == r
                && rs != r;
            if !is_own_frame_save {
                state.caller_ptr_mutated = true;
                state.mutated_caller_arg_mask |= 0x0f;
            }
        }
    }

    let is_mem_op = matches!(op, 0x20..=0x3f);
    let is_branch_or_jump = matches!(op, 0x01..=0x07 | 0x14..=0x17);
    if !is_mem_op && !is_branch_or_jump {
        let escaped = match op {
            0x00 => {
                let funct = word & 0x3f;
                let updates_sp_only = rd == 29
                    && matches!(funct, 0x20 | 0x21 | 0x22 | 0x23 | 0x2c | 0x2d | 0x2e | 0x2f);
                !updates_sp_only
                    && (matches!(state.regs[rs], CalleeVal::Sp(_))
                        || matches!(state.regs[rt], CalleeVal::Sp(_)))
            }
            0x08 | 0x09 | 0x18 | 0x19 => rt != 29 && matches!(state.regs[rs], CalleeVal::Sp(_)),
            0x10..=0x13 => {
                // Only `mtc*`/`dmtc*`/`ctc*` read GPR `rt`; FP arithmetic uses
                // bits 20:16 as an FPR number (`$f29`), not `$sp`.
                matches!((word >> 21) & 0x1f, 0x04 | 0x05 | 0x06)
                    && matches!(state.regs[rt], CalleeVal::Sp(_))
            }
            _ => matches!(state.regs[rs], CalleeVal::Sp(_)),
        };
        if escaped {
            state.sp_escaped = true;
        }
    }
    if matches!(op, 0x28..=0x2e | 0x38 | 0x3c | 0x3f)
        && matches!(state.regs[rt], CalleeVal::Sp(_))
    {
        state.sp_escaped = true;
    }

    // Any stack-pointer escape inside a verified helper (into another GPR,
    // HI/LO, coprocessor, or memory) is rejected outright so a callee can
    // neither write caller locals through an unknown alias nor return `$sp`
    // to its parent/wrapper.
    if state.sp_escaped {
        return false;
    }

    // Track any non-monotone mutation of a `CallerPtr` or `GlobalPtr` (negative
    // offset or pointer-producing ALU) so a callee cannot craft a
    // below-caller-`$sp` pointer and pass it into a nested helper. Pure
    // comparisons (`slt`/`sltu`/`slti`/`sltiu`) yield `0`/`1`, never a pointer.
    if state.allow_caller_ptr {
        let is_ptr =
            |v: CalleeVal| matches!(v, CalleeVal::CallerPtr(_, _) | CalleeVal::GlobalPtr(_, _));
        let is_maybe_ptr = |r: usize| r != 0 && (state.maybe_ptr_regs & (1u32 << r)) != 0;
        let ptr_off = |v: CalleeVal| match v {
            CalleeVal::CallerPtr(_, off) | CalleeVal::GlobalPtr(_, off) => Some(off),
            _ => None,
        };
        let ptr_arg_mask = |r: usize| -> u8 {
            match state.regs[r] {
                CalleeVal::CallerPtr(m, _) | CalleeVal::GlobalPtr(m, _) => m,
                _ if is_maybe_ptr(r) => 0x0f,
                _ => 0,
            }
        };
        let mutated_mask = match op {
            0x00 => {
                let funct = word & 0x3f;
                let safe_copy =
                    matches!(funct, 0x21 | 0x25 | 0x2d) && (rs == 0 || rt == 0);
                let is_cmp = matches!(funct, 0x2a | 0x2b);
                if !safe_copy && !is_cmp {
                    ptr_arg_mask(rs) | ptr_arg_mask(rt)
                } else {
                    0
                }
            }
            0x08 | 0x09 => {
                if ptr_off(state.regs[rs]).is_some_and(|off| {
                    imm < 0 || off.checked_add(imm as u32).is_none_or(|s| s > 0x7fff)
                }) || (is_maybe_ptr(rs) && imm < 0)
                {
                    ptr_arg_mask(rs)
                } else {
                    0
                }
            }
            0x01..=0x07 | 0x0a | 0x0b | 0x0f | 0x14..=0x17 => 0,
            0x10..=0x13 => {
                // COP instructions encode the sub-opcode in bits 25:21 (`rs`),
                // NOT a GPR; only `mtc*`/`dmtc*`/`ctc*` read GPR `rt`.
                if matches!((word >> 21) & 0x1f, 0x04 | 0x05 | 0x06) {
                    ptr_arg_mask(rt)
                } else {
                    0
                }
            }
            0x20..=0x27 | 0x30 | 0x34 | 0x37 => 0,
            0x28..=0x2e | 0x38 | 0x39 | 0x3a | 0x3c | 0x3d | 0x3e | 0x3f => {
                if imm < 0 {
                    ptr_arg_mask(rs)
                } else {
                    0
                }
            }
            _ => ptr_arg_mask(rs),
        };
        let reads_caller_ptr = match op {
            0x00 => {
                let funct = word & 0x3f;
                let safe_copy =
                    matches!(funct, 0x21 | 0x25 | 0x2d) && (rs == 0 || rt == 0);
                let is_cmp = matches!(funct, 0x2a | 0x2b);
                !safe_copy
                    && !is_cmp
                    && (is_ptr(state.regs[rs])
                        || is_ptr(state.regs[rt])
                        || is_maybe_ptr(rs)
                        || is_maybe_ptr(rt))
            }
            0x08 | 0x09 => {
                ptr_off(state.regs[rs]).is_some_and(|off| {
                    imm < 0 || off.checked_add(imm as u32).is_none_or(|s| s > 0x7fff)
                }) || (is_maybe_ptr(rs) && imm < 0)
            }
            0x01..=0x07 | 0x0a | 0x0b | 0x0f | 0x14..=0x17 => false,
            0x10..=0x13 => {
                matches!((word >> 21) & 0x1f, 0x04 | 0x05 | 0x06)
                    && (is_ptr(state.regs[rt]) || is_maybe_ptr(rt))
            }
            0x20..=0x27 | 0x30 | 0x34 | 0x37 => false,
            0x28..=0x2e | 0x38 | 0x39 | 0x3a | 0x3c | 0x3d | 0x3e | 0x3f => {
                (is_ptr(state.regs[rs]) || is_maybe_ptr(rs)) && imm < 0
            }
            _ => is_ptr(state.regs[rs]) || is_maybe_ptr(rs),
        };
        if reads_caller_ptr {
            state.caller_ptr_mutated = true;
            state.mutated_caller_arg_mask |= mutated_mask;
        }
    }

    let copy_meta = |state: &mut CalleeState, dst: usize, src: usize| {
        if dst == 0 {
            return;
        }
        let sbit = 1u32 << src;
        let dbit = 1u32 << dst;
        if (state.safe_mem_regs & sbit) != 0 {
            state.safe_mem_regs |= dbit;
        } else {
            state.safe_mem_regs &= !dbit;
        }
        if (state.clean_loaded_regs & sbit) != 0 {
            state.clean_loaded_regs |= dbit;
        } else {
            state.clean_loaded_regs &= !dbit;
        }
        if (state.loaded_ptr_regs & sbit) != 0 {
            state.loaded_ptr_regs |= dbit;
        } else {
            state.loaded_ptr_regs &= !dbit;
        }
        if (state.unproven_clean_load_regs & sbit) != 0 {
            state.unproven_clean_load_regs |= dbit;
        } else {
            state.unproven_clean_load_regs &= !dbit;
        }
        if (state.maybe_ptr_regs & sbit) != 0 {
            state.maybe_ptr_regs |= dbit;
        } else {
            state.maybe_ptr_regs &= !dbit;
        }
        state.initial_arg_mask[dst] = state.initial_arg_mask[src];
    };

    match op {
        0x00 => {
            let funct = word & 0x3f;
            match funct {
                0x21 | 0x25 | 0x2d => {
                    if rs == 0 {
                        let val = state.regs[rt];
                        state.set_reg(rd, val);
                        copy_meta(state, rd, rt);
                    } else if rt == 0 {
                        let val = state.regs[rs];
                        state.set_reg(rd, val);
                        copy_meta(state, rd, rs);
                    } else {
                        let value = if funct == 0x21 {
                            match (state.regs[rs], state.regs[rt]) {
                                (CalleeVal::Const(x), CalleeVal::Const(y)) => {
                                    CalleeVal::Const(x.wrapping_add(y))
                                }
                                _ => CalleeVal::Unknown,
                            }
                        } else if funct == 0x25 {
                            match (state.regs[rs], state.regs[rt]) {
                                (CalleeVal::Const(x), CalleeVal::Const(y)) => {
                                    CalleeVal::Const(x | y)
                                }
                                _ => CalleeVal::Unknown,
                            }
                        } else {
                            CalleeVal::Unknown
                        };
                        state.set_reg(rd, value);
                    }
                }
                0x08 | 0x0f | 0x11 | 0x13 | 0x18..=0x1f | 0x30..=0x37 => {}
                _ => state.set_reg(rd, CalleeVal::Unknown),
            }
        }
        0x08 | 0x09 => {
            if imm == 0 {
                let val = state.regs[rs];
                state.set_reg(rt, val);
                copy_meta(state, rt, rs);
            } else {
                let value = match state.regs[rs] {
                    CalleeVal::Sp(sp) => sp
                        .checked_add(imm)
                        .map_or(CalleeVal::Unknown, CalleeVal::Sp),
                    CalleeVal::CallerPtr(arg_mask, off) if imm > 0 => off
                        .checked_add(imm as u32)
                        .filter(|&sum| sum <= 0x7fff)
                        .map_or(CalleeVal::Unknown, |sum| {
                            CalleeVal::CallerPtr(arg_mask, sum)
                        }),
                    CalleeVal::GlobalPtr(arg_mask, off) if imm > 0 => off
                        .checked_add(imm as u32)
                        .filter(|&sum| sum <= 0x7fff)
                        .map_or(CalleeVal::Unknown, |sum| {
                            CalleeVal::GlobalPtr(arg_mask, sum)
                        }),
                    CalleeVal::Const(c) => CalleeVal::Const(c.wrapping_add(imm as u32)),
                    _ => CalleeVal::Unknown,
                };
                state.set_reg(rt, value);
            }
        }
        0x0d => {
            if uimm == 0 {
                let val = state.regs[rs];
                state.set_reg(rt, val);
                copy_meta(state, rt, rs);
            } else {
                let value = match state.regs[rs] {
                    CalleeVal::Const(c) => CalleeVal::Const(c | uimm),
                    _ => CalleeVal::Unknown,
                };
                state.set_reg(rt, value);
            }
        }
        0x0f => state.set_reg(rt, CalleeVal::Const(uimm << 16)),
        0x23 => {
            // lw: read tracked slots in `[callee_sp, 0x10)` (own frame + o32
            // incoming arg save area); loads from constant globals or unproven-
            // clean pointers yield `GlobalPtr(0)` when `allow_caller_ptr` is active.
            let frame_limit = if state.allow_caller_ptr { 0x10 } else { 0 };
            let disjoint_from_unproven = state
                .unproven_ptr_write
                .is_load_disjoint(state.regs[rs], imm);
            let trusted_thread_global = match state.regs[rs] {
                CalleeVal::Const(c) if !disjoint_from_unproven => {
                    let addr = c.wrapping_add(imm as u32);
                    state.admits_thread_global_load(addr).then_some(addr)
                }
                _ => None,
            };
            let value = match state.regs[rs] {
                CalleeVal::Sp(sp) => sp
                    .checked_add(imm)
                    .filter(|&slot| slot < frame_limit && slot.rem_euclid(4) == 0)
                    .and_then(|slot| state.own_frame.get(&slot).copied())
                    .unwrap_or(CalleeVal::Unknown),
                CalleeVal::Const(_)
                    if state.allow_caller_ptr
                        && !state.caller_ptr_mutated
                        && (disjoint_from_unproven || trusted_thread_global.is_some()) =>
                {
                    if let Some(addr) = trusted_thread_global {
                        state.trusted_global_words = GlobalWordSpan::union(
                            state.trusted_global_words,
                            Some(GlobalWordSpan::bytes(addr, 4)),
                        );
                    }
                    CalleeVal::GlobalPtr(0, 0)
                }
                CalleeVal::CallerPtr(arg_mask, _) | CalleeVal::GlobalPtr(arg_mask, _)
                    if state.allow_caller_ptr
                        && !state.caller_ptr_mutated
                        && disjoint_from_unproven
                        && imm == 0 =>
                {
                    CalleeVal::GlobalPtr(arg_mask, 0)
                }
                _ => CalleeVal::Unknown,
            };
            let loaded_from_non_stack = matches!(
                state.regs[rs],
                CalleeVal::Const(_)
                    | CalleeVal::CallerPtr(_, _)
                    | CalleeVal::GlobalPtr(_, _)
            ) && imm >= 0;
            state.set_reg(rt, value);
            if rt != 0 && !state.may_write_crafted_mem {
                state.safe_mem_regs |= 1u32 << rt;
                state.clean_loaded_regs |= 1u32 << rt;
            }
            if rt != 0 && state.unproven_ptr_write == UnprovenWrite::None {
                state.unproven_clean_load_regs |= 1u32 << rt;
            }
            if rt != 0
                && loaded_from_non_stack
                && disjoint_from_unproven
                && state.allow_caller_ptr
                && !state.sp_escaped
                && !state.caller_ptr_mutated
            {
                state.loaded_ptr_regs |= 1u32 << rt;
            }
        }
        0x2b => {
            // sw
            if matches!(state.regs[rt], CalleeVal::Sp(_)) {
                state.sp_escaped = true;
            }
            let base = state.regs[rs];
            match base {
                CalleeVal::Sp(sp) => {
                    let Some(slot) = sp.checked_add(imm) else {
                        return false;
                    };
                    let Some(end) = slot.checked_add(4) else {
                        return false;
                    };
                    if end > 0x10 {
                        return false;
                    }
                    if slot < 0x10 && slot.rem_euclid(4) == 0 {
                        let val = state.regs[rt];
                        if val == CalleeVal::Unknown {
                            state.own_frame.remove(&slot);
                        } else {
                            state.own_frame.insert(slot, val);
                        }
                    } else {
                        state.invalidate_own_frame_range(slot, 4);
                    }
                    let target = if end <= 0 {
                        CalleeStoreTarget::OwnFramePrivate
                    } else {
                        CalleeStoreTarget::ArgSaveArea
                    };
                    state.note_mem_store_value(rt, false, None, target);
                }
                CalleeVal::Const(c) => {
                    let value_is_gpr_const = matches!(state.regs[rt], CalleeVal::Const(_));
                    state.note_const_address_store(c, imm, 4, value_is_gpr_const);
                    state.note_mem_store_value(rt, false, None, CalleeStoreTarget::Other);
                }
                CalleeVal::CallerPtr(arg_mask, off) | CalleeVal::GlobalPtr(arg_mask, off)
                    if imm >= 0 && off.saturating_add(imm as u32) <= 0x7fff =>
                {
                    if state.sp_escaped {
                        return false;
                    }
                    state.stored_via_caller_arg_mask |= arg_mask;
                    if let CalleeVal::Sp(sp) = state.regs[29] {
                        state.own_frame.retain(|&slot, _| slot >= sp && slot < 0x10);
                    } else {
                        state.own_frame.clear();
                    }
                    let small_field_base = if off == 0 && (0..0x40).contains(&imm) {
                        state.initial_arg_mask[rs]
                    } else {
                        None
                    };
                    let target = match base {
                        CalleeVal::CallerPtr(m, o) => CalleeStoreTarget::CallerPtrWord {
                            arg_mask: m,
                            off: o,
                            imm,
                        },
                        _ => CalleeStoreTarget::Other,
                    };
                    state.note_mem_store_value(rt, false, small_field_base, target);
                }
                _ => {
                    if state.sp_escaped {
                        return false;
                    }
                    state.may_clobber_caller_frame = true;
                    state.own_frame.clear();
                    state.note_mem_store_value(rt, false, None, CalleeStoreTarget::Other);
                }
            }
        }
        0x28 => return state.check_and_apply_store(state.regs[rs], imm, !0, 1, rt, false),
        0x29 => return state.check_and_apply_store(state.regs[rs], imm, !0, 2, rt, false),
        0x3f => {
            if matches!(state.regs[rt], CalleeVal::Sp(_)) {
                state.sp_escaped = true;
            }
            return state.check_and_apply_store(state.regs[rs], imm, !0, 8, rt, false);
        }
        0x2a | 0x2e => return state.check_and_apply_store(state.regs[rs], imm, !3, 4, rt, false),
        0x2c | 0x2d => {
            if matches!(state.regs[rt], CalleeVal::Sp(_)) {
                state.sp_escaped = true;
            }
            return state.check_and_apply_store(state.regs[rs], imm, !7, 8, rt, false);
        }
        0x38 => {
            if !state.check_and_apply_store(state.regs[rs], imm, !0, 4, rt, false) {
                return false;
            }
            state.set_reg(rt, CalleeVal::Unknown);
        }
        0x3c => {
            if !state.check_and_apply_store(state.regs[rs], imm, !0, 8, rt, false) {
                return false;
            }
            state.set_reg(rt, CalleeVal::Unknown);
        }
        0x39 | 0x3a => return state.check_and_apply_store(state.regs[rs], imm, !0, 4, rt, true),
        0x3d | 0x3e => return state.check_and_apply_store(state.regs[rs], imm, !0, 8, rt, true),
        0x37 => {
            state.set_reg(rt, CalleeVal::Unknown);
            if rt != 0 && !state.may_write_crafted_mem {
                state.safe_mem_regs |= 1u32 << rt;
                state.clean_loaded_regs |= 1u32 << rt;
            }
        }
        0x31 | 0x32 | 0x35 | 0x36 => {
            if state.may_write_crafted_mem {
                state.cop_data_tainted = true;
            }
        }
        0x0a | 0x0b | 0x0c | 0x0e | 0x18..=0x27 | 0x30 | 0x34 => {
            state.set_reg(rt, CalleeVal::Unknown);
        }
        0x10..=0x13 => {
            let sub = (word >> 21) & 0x1f;
            // Prohibit returning helpers from modifying COP0 EPC ($14), so a
            // nested call can never invalidate a yield primitive's EPC proof.
            if op == 0x10 && matches!(sub, 0x04 | 0x05) && rd == 14 {
                return false;
            }
            if matches!(sub, 0x00 | 0x01 | 0x02) {
                state.set_reg(rt, CalleeVal::Unknown);
                if rt != 0
                    && ((op == 0x10 && !state.cop0_tainted)
                        || (op == 0x11 && !state.cop_data_tainted && !state.may_write_crafted_mem))
                {
                    state.safe_mem_regs |= 1u32 << rt;
                }
            } else if op == 0x10
                && matches!(sub, 0x04 | 0x05 | 0x06)
                && (state.safe_mem_regs & (1u32 << rt)) == 0
            {
                state.cop0_tainted = true;
            } else if matches!(op, 0x11 | 0x12)
                && ((matches!(sub, 0x04 | 0x05 | 0x06)
                    && (state.safe_mem_regs & (1u32 << rt)) == 0)
                    || sub >= 0x10)
            {
                state.cop_data_tainted = true;
            }
        }
        _ => {}
    }
    !state.sp_escaped
}

fn va_in_ranges(va: u32, ranges: &[(u32, u32)]) -> bool {
    ranges.iter().any(|&(start, end)| va >= start && va < end)
}

fn word_writes_gpr(word: u32, reg: usize) -> bool {
    if reg == 0 {
        return false;
    }
    let op = word >> 26;
    let rt = ((word >> 16) & 0x1f) as usize;
    let rd = ((word >> 11) & 0x1f) as usize;
    match op {
        0x00 => {
            let funct = word & 0x3f;
            match funct {
                0x08 | 0x0c | 0x0d | 0x0f | 0x11 | 0x13 | 0x18..=0x1f | 0x30..=0x37 => false,
                _ => rd == reg,
            }
        }
        0x01 => matches!(rt, 0x10..=0x13) && reg == 31,
        0x03 => reg == 31,
        0x02 | 0x04..=0x07 | 0x14..=0x17 | 0x28..=0x2f | 0x31..=0x33 | 0x35..=0x36 | 0x39..=0x3b
        | 0x3d..=0x3f => false,
        0x08..=0x0f | 0x18..=0x27 | 0x30 | 0x34 | 0x37 | 0x38 | 0x3c => rt == reg,
        0x10..=0x13 => matches!((word >> 21) & 0x1f, 0x00 | 0x01 | 0x02) && rt == reg,
        _ => true,
    }
}

/// Tracks narrow halfword (`sh`) writes of non-context constants (such as
/// `__osDispatchThread`'s `OS_STATE_RUNNING` write `sh $t0, 0x10($k0)`) so a
/// subsequent `lw`/`ld` of `context.pc` from a provably disjoint positive
/// offset on the exact same base register remains clean for `mtc0 EPC`, while
/// any overlapping or multi-base halfword write poisons EPC provenance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShPoison {
    None,
    /// Only halfword writes on registers provably equal to one base pointer
    /// (`base_regs` bitmask) at offsets within `[min_off, max_off]`.
    /// When the base pointer was previously stored to a known global slot
    /// (`saved_global`, e.g. `sw $k0, __osRunningThread`) and the `sh` wrote a
    /// tiny thread-state enum (`0..=15`), reloading `lw $k0, saved_global`
    /// restores `$k0` into `base_regs` even if `$k0` was temporarily reused as
    /// a scratch register in between.
    SingleBase {
        base_regs: u32,
        saved_global: Option<u32>,
        min_off: i32,
        max_off: i32,
    },
    Poisoned,
}

impl ShPoison {
    fn join(self, other: Self) -> Self {
        match (self, other) {
            (ShPoison::None, x) | (x, ShPoison::None) => x,
            (
                ShPoison::SingleBase {
                    base_regs: r1,
                    saved_global: g1,
                    min_off: a1,
                    max_off: b1,
                },
                ShPoison::SingleBase {
                    base_regs: r2,
                    saved_global: g2,
                    min_off: a2,
                    max_off: b2,
                },
            ) => {
                let regs = r1 & r2;
                let glob = if g1 == g2 { g1 } else { None };
                if regs != 0 || glob.is_some() {
                    ShPoison::SingleBase {
                        base_regs: regs,
                        saved_global: glob,
                        min_off: a1.min(a2),
                        max_off: b1.max(b2),
                    }
                } else {
                    ShPoison::Poisoned
                }
            }
            _ => ShPoison::Poisoned,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct YieldSpState {
    /// Registers directly derived from `$sp` (never allowed as store base or
    /// moved into HI/LO/COP).
    sp_direct: u32,
    /// Registers loaded from memory after a `$sp`-derived register was stored
    /// to memory (never allowed as store base, so `sw $sp; lw $t1; sw ($t1)`
    /// is rejected, while restoring `sr`/`hi`/`lo` into COP0/HI/LO is allowed).
    sp_reloaded: u32,
    /// Registers that may hold an incoming caller pointer (`$a0..$a3`) at a
    /// non-negative offset; negative-offset stores or decrements are rejected.
    caller_arg_tainted: u32,
    /// Must-have-been-loaded clean registers (set by `lw`/`ld` when EPC memory
    /// is unpoisoned, preserved by copy, intersected on join) required for
    /// `mtc0/dmtc0 EPC ($14)`.
    loaded_regs: u32,
    /// Subset of `loaded_regs` loaded from a struct offset `>= 0x40` (e.g.
    /// `OSThread.context.pc` at `0x11c = 284`), strictly disjoint from
    /// small header fields `< 0x40` (e.g. `OSThread.queue` at `0x08`).
    loaded_high_off_regs: u32,
    /// Must-be-safe-for-thread-context GPRs (initial `$zero`/`$s0..$s7`/`$gp`/
    /// `$sp`/`$fp`/`$ra`, clean `lw`/`ld`, or `mfc0`/`cfc1` status). Storing
    /// any register outside this mask poisons EPC provenance (except a
    /// single-base disjoint `sh`, `cop0_sr_regs`, or `rcp_mask_regs`).
    safe_store_regs: u32,
    /// Must-have-upper-16-bits-zero GPRs (e.g. `andi`, `srl >= 16`, `lbu`/`lhu`,
    /// or `MI_INTR_MASK` reads) used to prove `or`/`and` with `COP0 Status`
    /// cannot alter upper address bits.
    low16_mask_regs: u32,
    /// Must-be-COP0-Status (`mfc0 $12`) values modified only in bits 15..0 via
    /// `ori`/`andi`/`and`/`or` with `low16_mask_regs` (retains COP0 Status
    /// upper 16 bits, never a synthesized KSEG0 code address).
    cop0_sr_regs: u32,
    /// Must-be-6-bit-RCP-mask (`0..=0x3f`) values (from `MI_INTR_MASK_REG`
    /// `0xa430_000c` or `andi <= 0x3f`, preserved by `and`/`or` of 6-bit masks).
    rcp_mask_regs: u32,
    /// Tracks a single `(base_reg, offset)` word where a `cop0_sr_regs` value
    /// was saved (e.g. `sw $t0, 280($a1)` in `__osEnqueueAndYield`), invalidated
    /// on writes to `base_reg`, stores to any other base, or overlapping stores.
    sr_saved_slot: Option<(u8, i32)>,
    /// Tracks a single known global word address where a cleanly-loaded thread
    /// pointer was saved (e.g. `sw $k0, __osRunningThread`) along with the
    /// bitmask of registers holding that pointer.
    ptr_saved_global: Option<(u32, u32)>,
    sp_stored: bool,
    /// True once any unsafe value has been stored to memory (preventing
    /// store-then-reload forging of `mtc0 EPC`).
    epc_poisoned: bool,
    /// True once a non-safe GPR is moved into COP0.
    cop0_tainted: bool,
    /// True once a non-safe GPR is moved into COP1/2 or FP compute executes.
    cop_data_tainted: bool,
    sh_poison: ShPoison,
    /// Must-fact: true iff every path to this point cleanly wrote `EPC ($14)`
    /// from a `loaded_regs` value (rejects bare `eret`).
    epc_loaded_clean: bool,
    /// Must-fact: true iff every `mtc0 EPC` on all paths loaded from offset `>= 0x40`.
    epc_loaded_high_off: bool,
    /// Incoming argument provenance (`bit k` for `$a{k}` = regs 4..=7) so
    /// storing an unmodified incoming queue pointer (such as `__osEnqueueThread`
    /// writing `t->queue = $a0`) is validated against the caller's `CalleeVal`
    /// (`CallerPtr`/`GlobalPtr`/`Const(0)`) at the `osRecvMesg` call site.
    entry_arg_mask: [u8; 32],
    /// Incoming argument bits (`0..4`) stored directly or at wide/arbitrary
    /// offsets by this yield primitive or its nested callees.
    stored_entry_args: u8,
    /// Incoming argument bits (`0..4`) stored ONLY via a nested helper's
    /// small-struct-header field (`0 <= imm < 0x40` on an unshifted loaded pointer).
    stored_entry_args_small_field: u8,
    /// Constant 32-bit addresses formed via `lui` + `addiu`/`ori` (used solely
    /// to recognize KSEG1 hardware MMIO stores like `MI_INTR_MASK_REG` at
    /// `0xa430_000c`, which cannot overwrite RDRAM thread-context memory).
    const_vals: [Option<u32>; 32],
    /// Must-equal register copy equivalence classes (`copy_of[r]` always has
    /// bit `r` set), used so `move $k0, $v0; sh $t0, 0x10($v0); ld $v0, ...`
    /// keeps `$k0` recognized as the same base pointer for disjoint `lw $k1, 0x11c($k0)`.
    copy_of: [u32; 32],
}

impl YieldSpState {
    fn entry() -> Self {
        let safe_store_regs = (1u32 << 0)
            | (0xffu32 << 16)
            | (1u32 << 28)
            | (1u32 << 29)
            | (1u32 << 30)
            | (1u32 << 31);
        let mut const_vals = [None; 32];
        const_vals[0] = Some(0);
        let mut entry_arg_mask = [0u8; 32];
        for k in 0..4usize {
            entry_arg_mask[4 + k] = 1u8 << k;
        }
        let mut copy_of = [0u32; 32];
        for (idx, mask) in copy_of.iter_mut().enumerate() {
            *mask = 1u32 << idx;
        }
        Self {
            sp_direct: 1u32 << 29,
            sp_reloaded: 0,
            caller_arg_tainted: (1u32 << 4) | (1u32 << 5) | (1u32 << 6) | (1u32 << 7),
            loaded_regs: 0,
            loaded_high_off_regs: 0,
            safe_store_regs,
            low16_mask_regs: 1u32 << 0,
            cop0_sr_regs: 0,
            rcp_mask_regs: 1u32 << 0,
            sr_saved_slot: None,
            ptr_saved_global: None,
            sp_stored: false,
            epc_poisoned: false,
            cop0_tainted: false,
            cop_data_tainted: false,
            sh_poison: ShPoison::None,
            epc_loaded_clean: false,
            epc_loaded_high_off: false,
            entry_arg_mask,
            stored_entry_args: 0,
            stored_entry_args_small_field: 0,
            const_vals,
            copy_of,
        }
    }

    fn join(self, other: Self) -> Self {
        let sh_poison = self.sh_poison.join(other.sh_poison);
        let epc_poisoned =
            self.epc_poisoned || other.epc_poisoned || sh_poison == ShPoison::Poisoned;
        let mut const_vals = [None; 32];
        for (idx, slot) in const_vals.iter_mut().enumerate() {
            if self.const_vals[idx] == other.const_vals[idx] {
                *slot = self.const_vals[idx];
            }
        }
        const_vals[0] = Some(0);
        let mut entry_arg_mask = [0u8; 32];
        for (idx, slot) in entry_arg_mask.iter_mut().enumerate() {
            if self.entry_arg_mask[idx] == other.entry_arg_mask[idx] {
                *slot = self.entry_arg_mask[idx];
            }
        }
        let mut copy_of = [0u32; 32];
        for (idx, slot) in copy_of.iter_mut().enumerate() {
            *slot = (self.copy_of[idx] & other.copy_of[idx]) | (1u32 << idx);
        }
        Self {
            sp_direct: self.sp_direct | other.sp_direct,
            sp_reloaded: self.sp_reloaded | other.sp_reloaded,
            caller_arg_tainted: self.caller_arg_tainted | other.caller_arg_tainted,
            loaded_regs: self.loaded_regs & other.loaded_regs,
            loaded_high_off_regs: self.loaded_high_off_regs & other.loaded_high_off_regs,
            safe_store_regs: (self.safe_store_regs & other.safe_store_regs) | 1u32,
            low16_mask_regs: (self.low16_mask_regs & other.low16_mask_regs) | 1u32,
            cop0_sr_regs: self.cop0_sr_regs & other.cop0_sr_regs,
            rcp_mask_regs: (self.rcp_mask_regs & other.rcp_mask_regs) | 1u32,
            sr_saved_slot: if self.sr_saved_slot == other.sr_saved_slot {
                self.sr_saved_slot
            } else {
                None
            },
            ptr_saved_global: match (self.ptr_saved_global, other.ptr_saved_global) {
                (Some((g1, m1)), Some((g2, m2))) if g1 == g2 && (m1 & m2) != 0 => {
                    Some((g1, m1 & m2))
                }
                _ => None,
            },
            sp_stored: self.sp_stored || other.sp_stored,
            epc_poisoned,
            cop0_tainted: self.cop0_tainted || other.cop0_tainted,
            cop_data_tainted: self.cop_data_tainted || other.cop_data_tainted,
            sh_poison,
            epc_loaded_clean: self.epc_loaded_clean && other.epc_loaded_clean,
            epc_loaded_high_off: self.epc_loaded_high_off && other.epc_loaded_high_off,
            entry_arg_mask,
            stored_entry_args: self.stored_entry_args | other.stored_entry_args,
            stored_entry_args_small_field: self.stored_entry_args_small_field
                | other.stored_entry_args_small_field,
            const_vals,
            copy_of,
        }
    }

    fn detach_copy(&mut self, reg: usize) {
        if reg == 0 {
            return;
        }
        let bit = 1u32 << reg;
        let old_group = self.copy_of[reg];
        if old_group != bit {
            let remaining = old_group & !bit;
            let mut bits = remaining;
            while bits != 0 {
                let b = bits.trailing_zeros() as usize;
                self.copy_of[b] = remaining;
                bits &= bits - 1;
            }
            self.copy_of[reg] = bit;
        }
    }

    fn record_copy(&mut self, dst: usize, src: usize) {
        if dst == 0 || dst == src {
            return;
        }
        self.detach_copy(dst);
        let dbit = 1u32 << dst;
        let group = self.copy_of[src] | dbit;
        let mut bits = group;
        while bits != 0 {
            let b = bits.trailing_zeros() as usize;
            self.copy_of[b] = group;
            bits &= bits - 1;
        }
        if let ShPoison::SingleBase { base_regs, .. } = &mut self.sh_poison {
            if (*base_regs & (1u32 << src)) != 0 {
                *base_regs |= dbit;
            }
        }
        if let Some((_, ptr_regs)) = &mut self.ptr_saved_global {
            if (*ptr_regs & (1u32 << src)) != 0 {
                *ptr_regs |= dbit;
            }
        }
    }

    fn invalidate_sh_base(&mut self, reg: usize) {
        if reg == 0 {
            return;
        }
        self.detach_copy(reg);
        if let ShPoison::SingleBase {
            base_regs,
            saved_global,
            ..
        } = &mut self.sh_poison
        {
            *base_regs &= !(1u32 << reg);
            if *base_regs == 0 && saved_global.is_none() {
                self.sh_poison = ShPoison::Poisoned;
                self.epc_poisoned = true;
            }
        }
        if let Some((_, ptr_regs)) = &mut self.ptr_saved_global {
            *ptr_regs &= !(1u32 << reg);
            if *ptr_regs == 0 {
                self.ptr_saved_global = None;
            }
        }
        if let Some((sr_base, _)) = self.sr_saved_slot {
            if sr_base as usize == reg {
                self.sr_saved_slot = None;
            }
        }
    }

    fn is_load_clean_for_epc(&self, base_reg: usize, imm: i32, width: i32) -> bool {
        if self.epc_poisoned {
            return false;
        }
        match self.sh_poison {
            ShPoison::None => true,
            ShPoison::SingleBase {
                base_regs,
                min_off,
                max_off,
                ..
            } => {
                base_reg != 0
                    && (base_regs & (1u32 << base_reg)) != 0
                    && imm >= 0
                    && imm <= 0x7ff8
                    && (imm + width <= min_off || imm >= max_off + 2)
            }
            ShPoison::Poisoned => false,
        }
    }
}

fn step_yield_sp_state(state: &mut YieldSpState, word: u32) -> bool {
    let op = word >> 26;
    let rs = ((word >> 21) & 0x1f) as usize;
    let rt = ((word >> 16) & 0x1f) as usize;
    let rd = ((word >> 11) & 0x1f) as usize;
    let imm = (word & 0xffff) as i16 as i32;
    let bit = |r: usize| -> u32 {
        if r == 0 {
            0
        } else {
            1u32 << r
        }
    };
    let has = |mask: u32, r: usize| -> bool { r != 0 && (mask & (1u32 << r)) != 0 };

    // Reject ANY store whose base register may hold a `$sp`-derived or
    // post-store reloaded pointer (or negative offset on an incoming caller
    // pointer) so a yield primitive cannot overwrite caller stack locals.
    if matches!(
        op,
        0x28..=0x2e | 0x38 | 0x39 | 0x3a | 0x3c | 0x3d | 0x3e | 0x3f
    ) {
        if has(state.sp_direct | state.sp_reloaded, rs) {
            return false;
        }
        if has(state.caller_arg_tainted, rs) && imm < 0 {
            return false;
        }
        let is_cop_store = matches!(op, 0x39 | 0x3a | 0x3d | 0x3e);
        if !is_cop_store && has(state.sp_direct | state.sp_reloaded, rt) {
            state.sp_stored = true;
        }
        let store_const_addr = state.const_vals[rs].map(|base| base.wrapping_add(imm as u32));
        let is_kseg1_hw_mmio =
            store_const_addr.is_some_and(|eff| (0xa400_0000..0xa500_0000).contains(&eff));
        let store_width = match op {
            0x28 => 1,
            0x29 => 2,
            0x2c | 0x2d | 0x3c | 0x3d | 0x3e | 0x3f => 8,
            _ => 4,
        };
        if op == 0x2b
            && !is_kseg1_hw_mmio
            && store_const_addr.is_some()
            && rt != 0
            && has(state.loaded_regs, rt)
            && state.const_vals[rt].is_none()
        {
            let glob = store_const_addr.unwrap();
            state.ptr_saved_global = Some((glob, state.copy_of[rt]));
            let mut poison_sh = false;
            if let ShPoison::SingleBase {
                base_regs,
                saved_global,
                ..
            } = &mut state.sh_poison
            {
                let overlaps_saved = saved_global.is_some_and(|g| {
                    match (glob.checked_add(4), g.checked_add(4)) {
                        (Some(end_a), Some(end_g)) => !(end_a <= g || glob >= end_g),
                        _ => true,
                    }
                });
                if (*base_regs & state.copy_of[rt]) != 0 {
                    if saved_global.is_none() || overlaps_saved {
                        *saved_global = Some(glob);
                    }
                } else if overlaps_saved {
                    *saved_global = None;
                    if *base_regs == 0 {
                        poison_sh = true;
                    }
                }
            }
            if poison_sh {
                state.sh_poison = ShPoison::Poisoned;
                state.epc_poisoned = true;
            }
        } else if !is_kseg1_hw_mmio {
            let store_disjoint_from_word = |glob_addr: u32| -> bool {
                let Some(a) = store_const_addr else {
                    return false;
                };
                let align_mask = match op {
                    0x2a | 0x2e => !3u32,
                    0x2c | 0x2d => !7u32,
                    _ => !0u32,
                };
                let start = a & align_mask;
                let Some(end) = start.checked_add(store_width as u32) else {
                    return false;
                };
                let Some(glob_end) = glob_addr.checked_add(4) else {
                    return false;
                };
                end <= glob_addr || start >= glob_end
            };
            if let Some((glob_addr, _)) = state.ptr_saved_global {
                let disjoint_global = store_disjoint_from_word(glob_addr);
                let is_tiny_sh_on_same_ptr = op == 0x29
                    && state.const_vals[rt].is_some_and(|v| v <= 0x000f)
                    && state
                        .ptr_saved_global
                        .is_some_and(|(_, m)| (m & state.copy_of[rs]) != 0);
                if !disjoint_global && !is_tiny_sh_on_same_ptr {
                    state.ptr_saved_global = None;
                }
            }
            if let ShPoison::SingleBase {
                base_regs,
                saved_global,
                ..
            } = &mut state.sh_poison
            {
                if let Some(glob_addr) = *saved_global {
                    let disjoint_global = store_disjoint_from_word(glob_addr);
                    let is_same_base_tiny_sh = op == 0x29
                        && (*base_regs & state.copy_of[rs]) != 0
                        && state.const_vals[rt].is_some_and(|v| v <= 0x000f);
                    if !disjoint_global && !is_same_base_tiny_sh {
                        *saved_global = None;
                        if *base_regs == 0 {
                            state.sh_poison = ShPoison::Poisoned;
                            state.epc_poisoned = true;
                        }
                    }
                }
            }
        }
        let is_cop0_sr_word_store = op == 0x2b
            && !is_kseg1_hw_mmio
            && rs != 0
            && (0..=0x7ff8).contains(&imm)
            && has(state.cop0_sr_regs, rt);
        if is_cop0_sr_word_store {
            state.sr_saved_slot = Some((rs as u8, imm));
        } else if !is_kseg1_hw_mmio {
            if let Some((sr_base, sr_off)) = state.sr_saved_slot {
                let disjoint_same_base = rs == sr_base as usize
                    && (0..=0x7ff8).contains(&imm)
                    && (imm + store_width <= sr_off || imm >= sr_off + 4);
                if !disjoint_same_base {
                    state.sr_saved_slot = None;
                }
            }
        }
        if is_cop_store {
            if state.cop_data_tainted && !is_kseg1_hw_mmio {
                state.epc_poisoned = true;
                state.sh_poison = ShPoison::Poisoned;
            }
        } else if !is_kseg1_hw_mmio
            && rt != 0
            && !has(state.safe_store_regs | state.cop0_sr_regs | state.rcp_mask_regs, rt)
        {
            if state.entry_arg_mask[rt] != 0 {
                state.stored_entry_args |= state.entry_arg_mask[rt];
            } else if op == 0x29 && !state.epc_poisoned && rs != 0 && (0..=0x7ffd).contains(&imm) {
                let saved_global = if state.const_vals[rt].is_some_and(|v| v <= 0x000f) {
                    state
                        .ptr_saved_global
                        .filter(|&(_, m)| (m & state.copy_of[rs]) != 0)
                        .map(|(g, _)| g)
                } else {
                    None
                };
                state.sh_poison = state.sh_poison.join(ShPoison::SingleBase {
                    base_regs: state.copy_of[rs],
                    saved_global,
                    min_off: imm,
                    max_off: imm,
                });
                if state.sh_poison == ShPoison::Poisoned {
                    state.epc_poisoned = true;
                }
            } else {
                state.epc_poisoned = true;
                state.sh_poison = ShPoison::Poisoned;
            }
        }
        // `sc`/`scd` write 0/1 to `rt` (never `$sp`-derived).
        if matches!(op, 0x38 | 0x3c) {
            state.sp_direct &= !bit(rt);
            state.sp_reloaded &= !bit(rt);
            state.caller_arg_tainted &= !bit(rt);
            state.loaded_regs &= !bit(rt);
            state.loaded_high_off_regs &= !bit(rt);
            state.safe_store_regs &= !bit(rt);
            state.low16_mask_regs |= bit(rt);
            state.cop0_sr_regs &= !bit(rt);
            state.rcp_mask_regs |= bit(rt);
            if rt != 0 {
                state.const_vals[rt] = None;
                state.entry_arg_mask[rt] = 0;
            }
            state.invalidate_sh_base(rt);
        }
        return true;
    }

    match op {
        0x00 => {
            let funct = word & 0x3f;
            if matches!(funct, 0x11 | 0x13) {
                // `mthi`/`mtlo`: reject moving directly `$sp`-derived values into HI/LO.
                if has(state.sp_direct, rs) {
                    return false;
                }
            } else if matches!(funct, 0x18..=0x1f) {
                // `mult`/`div`/`dmult`/`ddiv`: reject directly `$sp`-derived operands into HI/LO.
                if has(state.sp_direct, rs) || has(state.sp_direct, rt) {
                    return false;
                }
            } else if rd != 0 {
                let propagate = |mask: u32| match funct {
                    0x00 | 0x02 | 0x03 | 0x38 | 0x3a | 0x3b | 0x3c | 0x3e | 0x3f => has(mask, rt),
                    0x04 | 0x06 | 0x07 | 0x14 | 0x16 | 0x17 | 0x20..=0x27 | 0x2c..=0x2f => {
                        has(mask, rs) || has(mask, rt)
                    }
                    _ => false,
                };
                let is_pure_copy = matches!(funct, 0x21 | 0x25 | 0x2d) && (rs == 0 || rt == 0);
                let copy_src = if rs == 0 { rt } else { rs };
                let arg_mutated = !is_pure_copy && propagate(state.caller_arg_tainted);
                if propagate(state.sp_direct) || arg_mutated {
                    state.sp_direct |= bit(rd);
                } else {
                    state.sp_direct &= !bit(rd);
                }
                if propagate(state.sp_reloaded)
                    || (state.sp_stored && matches!(funct, 0x10 | 0x12))
                {
                    state.sp_reloaded |= bit(rd);
                } else {
                    state.sp_reloaded &= !bit(rd);
                }
                if is_pure_copy && has(state.caller_arg_tainted, copy_src) {
                    state.caller_arg_tainted |= bit(rd);
                } else {
                    state.caller_arg_tainted &= !bit(rd);
                }
                if is_pure_copy && has(state.loaded_regs, copy_src) {
                    state.loaded_regs |= bit(rd);
                } else {
                    state.loaded_regs &= !bit(rd);
                }
                if is_pure_copy && has(state.loaded_high_off_regs, copy_src) {
                    state.loaded_high_off_regs |= bit(rd);
                } else {
                    state.loaded_high_off_regs &= !bit(rd);
                }
                // Permit `and`/`srl` (used by `__osEnqueueAndYield` to mask
                // saved `sr`/`rcp` interrupt-mask words) on safe values without
                // poisoning EPC provenance; neither can synthesize upper address bits.
                let safe_mask_op = (funct == 0x24
                    && (rs == 0 || has(state.safe_store_regs, rs))
                    && (rt == 0 || has(state.safe_store_regs, rt)))
                    || (funct == 0x02 && (rt == 0 || has(state.safe_store_regs, rt)));
                if (is_pure_copy && (copy_src == 0 || has(state.safe_store_regs, copy_src)))
                    || safe_mask_op
                {
                    state.safe_store_regs |= bit(rd);
                } else {
                    state.safe_store_regs &= !bit(rd);
                }
                let sa = (word >> 6) & 0x1f;
                let rs_low16 = rs == 0 || has(state.low16_mask_regs, rs);
                let rt_low16 = rt == 0 || has(state.low16_mask_regs, rt);
                let is_low16 = (is_pure_copy && (copy_src == 0 || has(state.low16_mask_regs, copy_src)))
                    || (funct == 0x02 && (sa >= 16 || rt_low16))
                    || (funct == 0x24 && (rs_low16 || rt_low16))
                    || (matches!(funct, 0x25 | 0x26) && rs_low16 && rt_low16);
                if is_low16 {
                    state.low16_mask_regs |= bit(rd);
                } else {
                    state.low16_mask_regs &= !bit(rd);
                }
                let rs_sr = has(state.cop0_sr_regs, rs);
                let rt_sr = has(state.cop0_sr_regs, rt);
                let is_cop0_sr = (is_pure_copy && has(state.cop0_sr_regs, copy_src))
                    || (matches!(funct, 0x25 | 0x26)
                        && ((rs_sr && rt_low16) || (rt_sr && rs_low16) || (rs_sr && rt_sr)))
                    || (funct == 0x24 && (rs_sr || rt_sr));
                if is_cop0_sr {
                    state.cop0_sr_regs |= bit(rd);
                } else {
                    state.cop0_sr_regs &= !bit(rd);
                }
                let rs_rcp = rs == 0 || has(state.rcp_mask_regs, rs);
                let rt_rcp = rt == 0 || has(state.rcp_mask_regs, rt);
                let is_rcp = (is_pure_copy && (copy_src == 0 || has(state.rcp_mask_regs, copy_src)))
                    || (funct == 0x24 && (rs_rcp || rt_rcp))
                    || (funct == 0x25 && rs_rcp && rt_rcp)
                    || (funct == 0x02 && (sa >= 26 || rt_rcp));
                if is_rcp {
                    state.rcp_mask_regs |= bit(rd);
                } else {
                    state.rcp_mask_regs &= !bit(rd);
                }
                state.const_vals[rd] = if is_pure_copy {
                    state.const_vals[copy_src]
                } else {
                    None
                };
                state.entry_arg_mask[rd] = if is_pure_copy {
                    state.entry_arg_mask[copy_src]
                } else {
                    0
                };
                if is_pure_copy {
                    if rd != copy_src {
                        state.invalidate_sh_base(rd);
                        state.record_copy(rd, copy_src);
                    }
                } else {
                    state.invalidate_sh_base(rd);
                }
            }
        }
        0x08 | 0x09 | 0x0c | 0x0d | 0x0e | 0x18 | 0x19 => {
            if rt != 0 {
                let uimm = word & 0xffff;
                let is_pure_copy = (matches!(op, 0x08 | 0x09 | 0x18 | 0x19) && imm == 0)
                    || (op == 0x0d && uimm == 0);
                let is_non_neg_ptr_add = matches!(op, 0x08 | 0x09) && imm >= 0;
                let arg_mutated =
                    has(state.caller_arg_tainted, rs) && !is_pure_copy && !is_non_neg_ptr_add;
                if has(state.sp_direct, rs) || arg_mutated {
                    state.sp_direct |= bit(rt);
                } else {
                    state.sp_direct &= !bit(rt);
                }
                if has(state.sp_reloaded, rs) {
                    state.sp_reloaded |= bit(rt);
                } else {
                    state.sp_reloaded &= !bit(rt);
                }
                if has(state.caller_arg_tainted, rs) && (is_pure_copy || is_non_neg_ptr_add) {
                    state.caller_arg_tainted |= bit(rt);
                } else {
                    state.caller_arg_tainted &= !bit(rt);
                }
                if is_pure_copy && has(state.loaded_regs, rs) {
                    state.loaded_regs |= bit(rt);
                } else {
                    state.loaded_regs &= !bit(rt);
                }
                if is_pure_copy && has(state.loaded_high_off_regs, rs) {
                    state.loaded_high_off_regs |= bit(rt);
                } else {
                    state.loaded_high_off_regs &= !bit(rt);
                }
                // `ori $t, $s, 1` sets SR_IE (bit 0) on `mfc0 Status` in
                // `__osEnqueueAndYield`; bit 0 cannot form an aligned MIPS PC.
                let safe_sr_ie_or = op == 0x0d && uimm == 1 && has(state.safe_store_regs, rs);
                if (is_pure_copy && (rs == 0 || has(state.safe_store_regs, rs))) || safe_sr_ie_or {
                    state.safe_store_regs |= bit(rt);
                } else {
                    state.safe_store_regs &= !bit(rt);
                }
                let rs_low16 = rs == 0 || has(state.low16_mask_regs, rs);
                let is_low16 = op == 0x0c
                    || (matches!(op, 0x0d | 0x0e) && rs_low16)
                    || (is_pure_copy && rs_low16);
                if is_low16 {
                    state.low16_mask_regs |= bit(rt);
                } else {
                    state.low16_mask_regs &= !bit(rt);
                }
                let is_cop0_sr = has(state.cop0_sr_regs, rs)
                    && (is_pure_copy || matches!(op, 0x0d | 0x0e));
                if is_cop0_sr {
                    state.cop0_sr_regs |= bit(rt);
                } else {
                    state.cop0_sr_regs &= !bit(rt);
                }
                let rs_rcp = rs == 0 || has(state.rcp_mask_regs, rs);
                let is_rcp = (op == 0x0c && (uimm <= 0x3f || rs_rcp))
                    || (op == 0x0d && rs_rcp && uimm <= 0x3f)
                    || (is_pure_copy && rs_rcp);
                if is_rcp {
                    state.rcp_mask_regs |= bit(rt);
                } else {
                    state.rcp_mask_regs &= !bit(rt);
                }
                state.const_vals[rt] = match op {
                    0x08 | 0x09 => state.const_vals[rs].map(|c| c.wrapping_add(imm as u32)),
                    0x0d => state.const_vals[rs].map(|c| c | uimm),
                    _ => None,
                };
                state.entry_arg_mask[rt] = if is_pure_copy {
                    state.entry_arg_mask[rs]
                } else {
                    0
                };
                if is_pure_copy {
                    if rt != rs {
                        state.invalidate_sh_base(rt);
                        state.record_copy(rt, rs);
                    }
                } else {
                    state.invalidate_sh_base(rt);
                }
            }
        }
        0x0a | 0x0b | 0x0f => {
            state.sp_direct &= !bit(rt);
            state.sp_reloaded &= !bit(rt);
            state.caller_arg_tainted &= !bit(rt);
            state.loaded_regs &= !bit(rt);
            state.loaded_high_off_regs &= !bit(rt);
            state.safe_store_regs &= !bit(rt);
            state.cop0_sr_regs &= !bit(rt);
            if matches!(op, 0x0a | 0x0b) {
                state.low16_mask_regs |= bit(rt);
                state.rcp_mask_regs |= bit(rt);
            } else {
                state.low16_mask_regs &= !bit(rt);
                state.rcp_mask_regs &= !bit(rt);
            }
            if rt != 0 {
                state.const_vals[rt] = if op == 0x0f {
                    Some((word & 0xffff) << 16)
                } else {
                    None
                };
                state.entry_arg_mask[rt] = 0;
            }
            state.invalidate_sh_base(rt);
        }
        // Partial loads (`ldl`/`ldr`/`lwl`/`lwr`) merge with the existing
        // destination register, so they must preserve `sp_direct`,
        // `sp_reloaded`, and `caller_arg_tainted` may-taint while clearing
        // must-facts (`loaded_regs`, `safe_store_regs`).
        0x1a | 0x1b | 0x22 | 0x26 => {
            if state.sp_stored {
                state.sp_reloaded |= bit(rt);
            }
            state.loaded_regs &= !bit(rt);
            state.loaded_high_off_regs &= !bit(rt);
            state.safe_store_regs &= !bit(rt);
            state.low16_mask_regs &= !bit(rt);
            state.cop0_sr_regs &= !bit(rt);
            state.rcp_mask_regs &= !bit(rt);
            if rt != 0 {
                state.const_vals[rt] = None;
                state.entry_arg_mask[rt] = 0;
            }
            state.invalidate_sh_base(rt);
        }
        // Full-register loads (`lb`/`lh`/`lw`/`lbu`/`lhu`/`lwu`/`ll`/`lld`/`ld`).
        0x20 | 0x21 | 0x23 | 0x24 | 0x25 | 0x27 | 0x30 | 0x34 | 0x37 => {
            let load_width = if op == 0x37 { 8 } else { 4 };
            let mmio_eff = state.const_vals[rs].map(|base| base.wrapping_add(imm as u32));
            let from_hw_mmio = mmio_eff.is_some_and(|eff| (0xa400_0000..0xa500_0000).contains(&eff));
            let from_mi_intr_mask = mmio_eff == Some(0xa430_000c);
            let clean_epc_load = matches!(op, 0x23 | 0x37)
                && !from_hw_mmio
                && state.is_load_clean_for_epc(rs, imm, load_width);
            state.sp_direct &= !bit(rt);
            state.caller_arg_tainted &= !bit(rt);
            let from_sr_saved = op == 0x23
                && !state.epc_poisoned
                && state.sr_saved_slot == Some((rs as u8, imm));
            if from_sr_saved {
                state.cop0_sr_regs |= bit(rt);
            } else {
                state.cop0_sr_regs &= !bit(rt);
            }
            if state.sp_stored {
                state.sp_reloaded |= bit(rt);
            } else {
                state.sp_reloaded &= !bit(rt);
            }
            if clean_epc_load {
                state.loaded_regs |= bit(rt);
                if imm >= 0x40 {
                    state.loaded_high_off_regs |= bit(rt);
                } else {
                    state.loaded_high_off_regs &= !bit(rt);
                }
                state.safe_store_regs |= bit(rt);
            } else {
                state.loaded_regs &= !bit(rt);
                state.loaded_high_off_regs &= !bit(rt);
                if from_hw_mmio {
                    state.safe_store_regs |= bit(rt);
                } else {
                    state.safe_store_regs &= !bit(rt);
                }
            }
            if matches!(op, 0x24 | 0x25) || from_mi_intr_mask {
                state.low16_mask_regs |= bit(rt);
            } else {
                state.low16_mask_regs &= !bit(rt);
            }
            if from_mi_intr_mask {
                state.rcp_mask_regs |= bit(rt);
            } else {
                state.rcp_mask_regs &= !bit(rt);
            }
            let load_const_addr = state.const_vals[rs].map(|base| base.wrapping_add(imm as u32));
            let reloads_sh_global = op == 0x23
                && !state.epc_poisoned
                && rt != 0
                && load_const_addr.is_some()
                && matches!(
                    state.sh_poison,
                    ShPoison::SingleBase {
                        saved_global: Some(g),
                        ..
                    } if Some(g) == load_const_addr
                );
            if rt != 0 {
                state.const_vals[rt] = None;
                state.entry_arg_mask[rt] = 0;
            }
            state.invalidate_sh_base(rt);
            if reloads_sh_global {
                if let ShPoison::SingleBase { base_regs, .. } = &mut state.sh_poison {
                    *base_regs |= bit(rt);
                }
            } else if op == 0x23
                && !from_hw_mmio
                && clean_epc_load
                && rt != 0
                && load_const_addr.is_some()
                && state.sh_poison == ShPoison::None
            {
                state.ptr_saved_global = Some((load_const_addr.unwrap(), bit(rt)));
            }
        }
        0x31 | 0x32 | 0x35 | 0x36 => {
            if state.epc_poisoned {
                state.cop_data_tainted = true;
            }
        }
        0x10..=0x13 => {
            let sub = (word >> 21) & 0x1f;
            if matches!(sub, 0x04 | 0x05 | 0x06) && has(state.sp_direct, rt) {
                return false;
            }
            if op == 0x10
                && matches!(sub, 0x04 | 0x05 | 0x06)
                && !has(state.safe_store_regs | state.cop0_sr_regs, rt)
            {
                state.cop0_tainted = true;
            }
            if matches!(op, 0x11 | 0x12)
                && ((matches!(sub, 0x04 | 0x05 | 0x06)
                    && (state.safe_store_regs & (1u32 << rt)) == 0)
                    || sub >= 0x10)
            {
                state.cop_data_tainted = true;
            }
            // Reject `mtc0`/`dmtc0` writing `EPC` ($14) unless loaded cleanly
            // from unpoisoned thread context.
            if op == 0x10 && matches!(sub, 0x04 | 0x05) && rd == 14 {
                if !has(state.loaded_regs, rt) {
                    return false;
                }
                state.epc_loaded_clean = true;
                state.epc_loaded_high_off = has(state.loaded_high_off_regs, rt);
            }
            if matches!(sub, 0x00 | 0x01 | 0x02) {
                state.sp_direct &= !bit(rt);
                state.caller_arg_tainted &= !bit(rt);
                state.loaded_regs &= !bit(rt);
                state.loaded_high_off_regs &= !bit(rt);
                state.low16_mask_regs &= !bit(rt);
                state.rcp_mask_regs &= !bit(rt);
                if op == 0x10 && sub == 0x00 && rd == 12 && !state.cop0_tainted {
                    state.cop0_sr_regs |= bit(rt);
                } else {
                    state.cop0_sr_regs &= !bit(rt);
                }
                if (op == 0x10 && !state.cop0_tainted)
                    || (op == 0x11 && !state.cop_data_tainted && !state.epc_poisoned)
                {
                    state.safe_store_regs |= bit(rt);
                } else {
                    state.safe_store_regs &= !bit(rt);
                }
                if state.sp_stored {
                    state.sp_reloaded |= bit(rt);
                } else {
                    state.sp_reloaded &= !bit(rt);
                }
                if rt != 0 {
                    state.const_vals[rt] = None;
                    state.entry_arg_mask[rt] = 0;
                }
                state.invalidate_sh_base(rt);
            }
        }
        _ => {}
    }
    true
}

/// Verify an internal libultra scheduler yield/dispatch primitive (such as
/// `__osEnqueueAndYield` -> `__osDispatchThread`) invoked exclusively from a
/// CFG-and-dataflow-verified `osRecvMesg` (or its verified `osStartThread`
/// callee).
///
/// Proves that the primitive:
/// - never overlaps `wrapper_ranges` or reaches `os_pi_start_dma` / sibling DMA;
/// - never executes traps, indirect jumps (`jr`, including `jr $ra`), `jalr`,
///   branch-and-link, or prohibited delay slots;
/// - exits strictly via CP0 `eret` (at least one reachable `eret`, zero `jr $ra`);
/// - never stores through `$sp` or any register derived from `$sp`; and
/// - calls only nested helpers that pass strict [`verify_returning_callee`].
#[allow(clippy::too_many_arguments)]
fn verify_scheduler_yield_primitive(
    words: &[u32],
    image_va_start: u32,
    callee_va: u32,
    os_pi_start_dma: u32,
    context: DmaWrapperContext,
    wrapper_ranges: &[(u32, u32)],
    depth: usize,
    active_stack: &mut BTreeSet<u32>,
) -> Option<(u8, u8)> {
    if callee_va == os_pi_start_dma || va_in_ranges(callee_va, wrapper_ranges) {
        return None;
    }
    if depth > MAX_CALLEE_DEPTH || !active_stack.insert(callee_va) {
        return None;
    }

    let result = (|| -> Option<(u8, u8)> {
        let entry_idx = target_word_index(callee_va, image_va_start, words.len())?;
        let mut worklist = VecDeque::from([entry_idx]);
        let mut leaders = BTreeSet::from([entry_idx]);
        let mut raw_blocks = BTreeMap::<usize, (usize, WrapTerm)>::new();
        let mut nested_calls = BTreeSet::new();
        let mut saw_eret = false;

        while let Some(start) = worklist.pop_front() {
            if raw_blocks.contains_key(&start) {
                continue;
            }
            if raw_blocks.len() >= MAX_CALLEE_BLOCKS {
                return None;
            }
            let mut cursor = start;
            loop {
                if cursor >= words.len() {
                    return None;
                }
                let pc = image_va_start.wrapping_add((cursor as u32).wrapping_mul(4));
                if va_in_ranges(pc, wrapper_ranges) {
                    return None;
                }
                let word = words[cursor];
                let decoded = decode(word);
                if matches!(decoded, Instruction::Eret) {
                    saw_eret = true;
                    raw_blocks.insert(start, (cursor + 1, WrapTerm::Return));
                    break;
                }
                if is_non_eret_trap_instruction(&decoded) {
                    return None;
                }
                let term = match classify_control(word) {
                    ControlOp::Plain => {
                        cursor += 1;
                        if leaders.contains(&cursor) {
                            Some((cursor, WrapTerm::Fallthrough(cursor)))
                        } else {
                            None
                        }
                    }
                    ControlOp::Eret
                    | ControlOp::Trap
                    | ControlOp::Invalid { .. }
                    | ControlOp::Jalr { .. }
                    | ControlOp::Jr { .. } => {
                        return None;
                    }
                    ControlOp::J { target } => {
                        let &delay = words.get(cursor + 1)?;
                        if va_in_ranges(pc.wrapping_add(4), wrapper_ranges)
                            || !is_valid_delay_slot(delay)
                        {
                            return None;
                        }
                        let target_va = ((pc.wrapping_add(4)) & 0xf000_0000) | (target << 2);
                        if va_in_ranges(target_va, wrapper_ranges) {
                            return None;
                        }
                        let target_idx =
                            target_word_index(target_va, image_va_start, words.len())?;
                        Some((cursor + 2, WrapTerm::Jump(target_idx)))
                    }
                    ControlOp::UnconditionalBranch { target } => {
                        let &delay = words.get(cursor + 1)?;
                        if va_in_ranges(pc.wrapping_add(4), wrapper_ranges)
                            || !is_valid_delay_slot(delay)
                        {
                            return None;
                        }
                        let target_va = pc.wrapping_add(4).wrapping_add(target.wrapping_mul(4));
                        if va_in_ranges(target_va, wrapper_ranges) {
                            return None;
                        }
                        let target_idx =
                            target_word_index(target_va, image_va_start, words.len())?;
                        Some((cursor + 2, WrapTerm::Jump(target_idx)))
                    }
                    ControlOp::UntakenBranch { likely, link } => {
                        if likely || link {
                            return None;
                        }
                        let &delay = words.get(cursor + 1)?;
                        if va_in_ranges(pc.wrapping_add(4), wrapper_ranges)
                            || !is_valid_delay_slot(delay)
                        {
                            return None;
                        }
                        let fallthrough_idx = cursor + 2;
                        if fallthrough_idx >= words.len() {
                            return None;
                        }
                        Some((cursor + 2, WrapTerm::Jump(fallthrough_idx)))
                    }
                    ControlOp::Branch { target, link } | ControlOp::BranchLikely { target, link } => {
                        if link {
                            return None;
                        }
                        let likely = matches!(classify_control(word), ControlOp::BranchLikely { .. });
                        let &delay = words.get(cursor + 1)?;
                        if va_in_ranges(pc.wrapping_add(4), wrapper_ranges)
                            || !is_valid_delay_slot(delay)
                        {
                            return None;
                        }
                        let target_va = pc.wrapping_add(4).wrapping_add(target.wrapping_mul(4));
                        if va_in_ranges(target_va, wrapper_ranges) {
                            return None;
                        }
                        let target_idx =
                            target_word_index(target_va, image_va_start, words.len())?;
                        let fallthrough_idx = cursor + 2;
                        if fallthrough_idx >= words.len() {
                            return None;
                        }
                        Some((
                            cursor + 2,
                            WrapTerm::Branch {
                                target: target_idx,
                                fallthrough: fallthrough_idx,
                                likely,
                            },
                        ))
                    }
                    ControlOp::Jal { target } => {
                        let &delay = words.get(cursor + 1)?;
                        if va_in_ranges(pc.wrapping_add(4), wrapper_ranges)
                            || !is_valid_delay_slot(delay)
                        {
                            return None;
                        }
                        let target_va = ((pc.wrapping_add(4)) & 0xf000_0000) | (target << 2);
                        if target_va == os_pi_start_dma || va_in_ranges(target_va, wrapper_ranges) {
                            return None;
                        }
                        let next_idx = cursor + 2;
                        if next_idx >= words.len() {
                            return None;
                        }
                        nested_calls.insert(target_va);
                        Some((
                            cursor + 2,
                            WrapTerm::Call {
                                target_va,
                                next: next_idx,
                            },
                        ))
                    }
                };
                if let Some((end, term)) = term {
                    match &term {
                        WrapTerm::Fallthrough(next)
                        | WrapTerm::Jump(next)
                        | WrapTerm::Call { next, .. } => {
                            if leaders.insert(*next) {
                                worklist.push_back(*next);
                            }
                        }
                        WrapTerm::Branch {
                            target,
                            fallthrough,
                            ..
                        } => {
                            if leaders.insert(*target) {
                                worklist.push_back(*target);
                            }
                            if leaders.insert(*fallthrough) {
                                worklist.push_back(*fallthrough);
                            }
                        }
                        WrapTerm::Return | WrapTerm::AbortTrap => {}
                    }
                    raw_blocks.insert(start, (end, term));
                    break;
                }
            }
        }

        if !saw_eret {
            return None;
        }
        // Every helper called by the yield primitive (e.g. `__osEnqueueThread`,
        // `__osPopThread`) must pass strict returning-callee verification with
        // scheduler yield relaxation disabled.
        let mut nested_summaries = BTreeMap::<u32, CalleeSummary>::new();
        for &nested in &nested_calls {
            let summary = verify_returning_callee(
                words,
                image_va_start,
                nested,
                os_pi_start_dma,
                context,
                false,
                true,
                wrapper_ranges,
                depth + 1,
                active_stack,
            )?;
            if summary.may_clobber_caller_frame {
                return None;
            }
            nested_summaries.insert(nested, summary);
        }

        // Split interior leaders and run monotone `$sp`-derivation fixpoint.
        let mut blocks = Vec::new();
        let mut by_start = BTreeMap::new();
        for (&start, (end, term)) in &raw_blocks {
            if let Some(&split) = leaders.range((start + 1)..*end).next() {
                if !matches!(term, WrapTerm::Fallthrough(_) | WrapTerm::Return) && split == end - 1
                {
                    return None;
                }
                let block_idx = blocks.len();
                by_start.insert(start, block_idx);
                blocks.push(WrapBlock {
                    start,
                    end: split,
                    term: WrapTerm::Fallthrough(split),
                });
                if !raw_blocks.contains_key(&split) {
                    let mut cur = split;
                    while let Some(&next_split) = leaders.range((cur + 1)..*end).next() {
                        if !matches!(term, WrapTerm::Fallthrough(_) | WrapTerm::Return)
                            && next_split == end - 1
                        {
                            return None;
                        }
                        let idx = blocks.len();
                        by_start.insert(cur, idx);
                        blocks.push(WrapBlock {
                            start: cur,
                            end: next_split,
                            term: WrapTerm::Fallthrough(next_split),
                        });
                        cur = next_split;
                    }
                    let idx = blocks.len();
                    by_start.insert(cur, idx);
                    blocks.push(WrapBlock {
                        start: cur,
                        end: *end,
                        term: term.clone(),
                    });
                }
            } else {
                let block_idx = blocks.len();
                by_start.insert(start, block_idx);
                blocks.push(WrapBlock {
                    start,
                    end: *end,
                    term: term.clone(),
                });
            }
        }

        let &entry_block = by_start.get(&entry_idx)?;
        const CALLER_SAVED_MASK: u32 = (1u32 << 1)
            | (1u32 << 2)
            | (1u32 << 3)
            | (1u32 << 4)
            | (1u32 << 5)
            | (1u32 << 6)
            | (1u32 << 7)
            | (1u32 << 8)
            | (1u32 << 9)
            | (1u32 << 10)
            | (1u32 << 11)
            | (1u32 << 12)
            | (1u32 << 13)
            | (1u32 << 14)
            | (1u32 << 15)
            | (1u32 << 24)
            | (1u32 << 25)
            | (1u32 << 26)
            | (1u32 << 27)
            | (1u32 << 28)
            | (1u32 << 31);
        let mut incoming: Vec<Option<YieldSpState>> = vec![None; blocks.len()];
        incoming[entry_block] = Some(YieldSpState::entry());
        let mut q = BTreeSet::from([entry_block]);
        let mut verified_erets = BTreeMap::<usize, (u8, u8, bool)>::new();
        let mut steps = 0usize;
        let propagate = |succ_start: usize,
                         out_state: YieldSpState,
                         by_start: &BTreeMap<usize, usize>,
                         incoming: &mut [Option<YieldSpState>],
                         q: &mut BTreeSet<usize>|
         -> bool {
            let Some(&succ) = by_start.get(&succ_start) else {
                return false;
            };
            let merged = match incoming[succ] {
                Some(prev) => prev.join(out_state),
                None => out_state,
            };
            if incoming[succ] != Some(merged) {
                incoming[succ] = Some(merged);
                q.insert(succ);
            }
            true
        };

        while let Some(block_idx) = q.pop_first() {
            steps += 1;
            if steps > MAX_FIXPOINT_STEPS {
                return None;
            }
            let mut sp_state = incoming[block_idx].expect("queued block has state");
            let block = &blocks[block_idx];
            match &block.term {
                WrapTerm::Fallthrough(next) => {
                    for &word in &words[block.start..block.end] {
                        if !step_yield_sp_state(&mut sp_state, word) {
                            return None;
                        }
                    }
                    if !propagate(*next, sp_state, &by_start, &mut incoming, &mut q) {
                        return None;
                    }
                }
                WrapTerm::Jump(next) => {
                    for &word in &words[block.start..block.end - 2] {
                        if !step_yield_sp_state(&mut sp_state, word) {
                            return None;
                        }
                    }
                    if !step_yield_sp_state(&mut sp_state, words[block.end - 1]) {
                        return None;
                    }
                    if !propagate(*next, sp_state, &by_start, &mut incoming, &mut q) {
                        return None;
                    }
                }
                WrapTerm::Branch {
                    target,
                    fallthrough,
                    likely,
                } => {
                    for &word in &words[block.start..block.end - 2] {
                        if !step_yield_sp_state(&mut sp_state, word) {
                            return None;
                        }
                    }
                    let mut taken = sp_state;
                    let mut fall = sp_state;
                    if !step_yield_sp_state(&mut taken, words[block.end - 1]) {
                        return None;
                    }
                    if !*likely && !step_yield_sp_state(&mut fall, words[block.end - 1]) {
                        return None;
                    }
                    if !propagate(*target, taken, &by_start, &mut incoming, &mut q)
                        || !propagate(*fallthrough, fall, &by_start, &mut incoming, &mut q)
                    {
                        return None;
                    }
                }
                WrapTerm::Call { target_va, next } => {
                    for &word in &words[block.start..block.end - 2] {
                        if !step_yield_sp_state(&mut sp_state, word) {
                            return None;
                        }
                    }
                    // Reject any `jal` delay slot that writes `$ra` (GPR 31),
                    // which would redirect the callee's return past `next`.
                    if word_writes_gpr(words[block.end - 1], 31) {
                        return None;
                    }
                    sp_state.sp_direct &= !(1u32 << 31);
                    sp_state.sp_reloaded &= !(1u32 << 31);
                    sp_state.caller_arg_tainted &= !(1u32 << 31);
                    sp_state.loaded_regs &= !(1u32 << 31);
                    sp_state.loaded_high_off_regs &= !(1u32 << 31);
                    sp_state.safe_store_regs &= !(1u32 << 31);
                    sp_state.low16_mask_regs &= !(1u32 << 31);
                    sp_state.cop0_sr_regs &= !(1u32 << 31);
                    sp_state.rcp_mask_regs &= !(1u32 << 31);
                    sp_state.const_vals[31] = None;
                    sp_state.entry_arg_mask[31] = 0;
                    sp_state.invalidate_sh_base(31);
                    if !step_yield_sp_state(&mut sp_state, words[block.end - 1]) {
                        return None;
                    }
                    // Reject passing any `$sp`-derived register (other than `$sp`
                    // itself) or any post-store reloaded argument or callee-saved
                    // register (`$s0..$s7`, `$fp`) into a nested callee.
                    const ARG_MASK: u32 = (1u32 << 4) | (1u32 << 5) | (1u32 << 6) | (1u32 << 7);
                    const CALLEE_SAVED_MASK: u32 = (0xffu32 << 16) | (1u32 << 30);
                    if (sp_state.sp_direct & !(1u32 << 29)) != 0
                        || (sp_state.sp_reloaded & (ARG_MASK | CALLEE_SAVED_MASK)) != 0
                    {
                        return None;
                    }
                    let summary = nested_summaries.get(target_va).copied();
                    if let Some(s) = summary {
                        if (u32::from(s.mutated_caller_arg_mask) << 4) & sp_state.caller_arg_tainted
                            != 0
                        {
                            return None;
                        }
                        if (s.reads_uninit_caller_saved
                            & (sp_state.sp_direct
                                | sp_state.sp_reloaded
                                | sp_state.caller_arg_tainted))
                            != 0
                        {
                            return None;
                        }
                        if s.may_taint_cop0 {
                            sp_state.cop0_tainted = true;
                        }
                        if s.may_taint_cop1 {
                            sp_state.cop_data_tainted = true;
                        }
                    }
                    let mut arg_poison = summary.is_some_and(|s| s.may_write_crafted_mem);
                    if let Some(s) = summary {
                        for k in 0..4usize {
                            if (s.stored_arg_mask & (1u8 << k)) != 0
                                && (sp_state.safe_store_regs & (1u32 << (4 + k))) == 0
                            {
                                let entry_bits = sp_state.entry_arg_mask[4 + k];
                                if entry_bits != 0 {
                                    let base_mask = s.stored_arg_base_mask[k];
                                    let bases_are_unshifted_loaded = base_mask != 0
                                        && (0..4usize).all(|b| {
                                            (base_mask & (1u8 << b)) == 0
                                                || ((sp_state.loaded_regs & (1u32 << (4 + b))) != 0
                                                    && sp_state.const_vals[4 + b].is_none())
                                        });
                                    if (s.stored_arg_small_field_only & (1u8 << k)) != 0
                                        && bases_are_unshifted_loaded
                                    {
                                        sp_state.stored_entry_args_small_field |= entry_bits;
                                    } else {
                                        sp_state.stored_entry_args |= entry_bits;
                                    }
                                } else {
                                    arg_poison = true;
                                }
                            }
                        }
                    }
                    if arg_poison {
                        sp_state.epc_poisoned = true;
                        sp_state.sh_poison = ShPoison::Poisoned;
                    }
                    if let ShPoison::SingleBase {
                        base_regs,
                        saved_global,
                        ..
                    } = &mut sp_state.sh_poison
                    {
                        *base_regs &= !CALLER_SAVED_MASK;
                        *saved_global = None;
                        if *base_regs == 0 {
                            sp_state.sh_poison = ShPoison::Poisoned;
                            sp_state.epc_poisoned = true;
                        }
                    }
                    sp_state.ptr_saved_global = None;
                    // Preserve `sp_direct`, `sp_reloaded`, and `caller_arg_tainted`
                    // may-taint across calls (o32 does not guarantee callees
                    // overwrite caller-saved registers), and conservatively widen
                    // `caller_arg_tainted` across caller-saved registers so a
                    // helper copying an incoming arg into `$t0..$t9`/`$v0` cannot
                    // drop taint; clear only must-facts.
                    if sp_state.caller_arg_tainted != 0 {
                        sp_state.caller_arg_tainted |= CALLER_SAVED_MASK;
                    }
                    sp_state.loaded_regs &= !CALLER_SAVED_MASK;
                    sp_state.loaded_high_off_regs &= !CALLER_SAVED_MASK;
                    sp_state.safe_store_regs =
                        (sp_state.safe_store_regs & !CALLER_SAVED_MASK) | 1u32;
                    sp_state.low16_mask_regs =
                        (sp_state.low16_mask_regs & !CALLER_SAVED_MASK) | 1u32;
                    sp_state.cop0_sr_regs &= !CALLER_SAVED_MASK;
                    sp_state.rcp_mask_regs = (sp_state.rcp_mask_regs & !CALLER_SAVED_MASK) | 1u32;
                    sp_state.sr_saved_slot = None;
                    for reg in 1usize..32 {
                        if (CALLER_SAVED_MASK & (1u32 << reg)) != 0 {
                            sp_state.detach_copy(reg);
                            sp_state.const_vals[reg] = None;
                            sp_state.entry_arg_mask[reg] = 0;
                        }
                    }
                    if !sp_state.epc_poisoned
                        && summary.is_some_and(|s| s.returns_clean_loaded_v0)
                    {
                        sp_state.safe_store_regs |= 1u32 << 2;
                        if sp_state.sh_poison == ShPoison::None {
                            sp_state.loaded_regs |= 1u32 << 2;
                        }
                    }
                    if !propagate(*next, sp_state, &by_start, &mut incoming, &mut q) {
                        return None;
                    }
                }
                WrapTerm::Return | WrapTerm::AbortTrap => {
                    // Terminated by `ERET` (no delay slot). Every path must
                    // establish clean `EPC ($14)` provenance before `eret`.
                    for &word in &words[block.start..block.end - 1] {
                        if !step_yield_sp_state(&mut sp_state, word) {
                            return None;
                        }
                    }
                    if !sp_state.epc_loaded_clean {
                        return None;
                    }
                    verified_erets.insert(
                        block_idx,
                        (
                            sp_state.stored_entry_args,
                            sp_state.stored_entry_args_small_field,
                            sp_state.epc_loaded_high_off,
                        ),
                    );
                }
            }
        }
        let total_erets = blocks
            .iter()
            .filter(|b| matches!(b.term, WrapTerm::Return | WrapTerm::AbortTrap))
            .count();
        if total_erets == 0 || verified_erets.len() != total_erets {
            return None;
        }
        let mut direct_stored = 0u8;
        let mut small_only = 0u8;
        let mut all_epc_high = true;
        for &(d, s, high) in verified_erets.values() {
            direct_stored |= d;
            small_only |= s;
            all_epc_high &= high;
        }
        if !all_epc_high {
            direct_stored |= small_only;
            small_only = 0;
        }
        small_only &= !direct_stored;
        Some((direct_stored, small_only))
    })();

    active_stack.remove(&callee_va);
    result
}

/// Verify that a non-DMA `jal callee_va` invoked from a wrapper candidate is a
/// well-behaved o32 callee that cannot jump/trampoline back into the wrapper,
/// call DMA, tamper with `$ra`, clobber callee-saved registers (`$s0..$s7`,
/// `$fp`, `$sp`), or overwrite the caller's preserved stack locals.
#[allow(clippy::too_many_arguments)]
fn verify_returning_callee(
    words: &[u32],
    image_va_start: u32,
    callee_va: u32,
    os_pi_start_dma: u32,
    context: DmaWrapperContext,
    allow_scheduler_yield: bool,
    allow_caller_ptr: bool,
    wrapper_ranges: &[(u32, u32)],
    depth: usize,
    active_stack: &mut BTreeSet<u32>,
) -> Option<CalleeSummary> {
    if callee_va == os_pi_start_dma || va_in_ranges(callee_va, wrapper_ranges) {
        return None;
    }
    if depth > MAX_CALLEE_DEPTH || !active_stack.insert(callee_va) {
        return None;
    }

    let result = (|| -> Option<CalleeSummary> {
        let entry_idx = target_word_index(callee_va, image_va_start, words.len())?;
        let mut worklist = VecDeque::from([entry_idx]);
        let mut leaders = BTreeSet::from([entry_idx]);
        let mut raw_blocks = BTreeMap::<usize, (usize, WrapTerm)>::new();
        let mut nested_calls = BTreeSet::new();
        let mut saw_return = false;

        let is_recognized_recv =
            depth == 0 && context.os_recv_mesg.map(|v| v.get()) == Some(callee_va);
        while let Some(start) = worklist.pop_front() {
            if raw_blocks.contains_key(&start) {
                continue;
            }
            if raw_blocks.len() >= MAX_CALLEE_BLOCKS {
                return None;
            }
            let mut cursor = start;
            loop {
                if cursor >= words.len() {
                    return None;
                }
                let pc = image_va_start.wrapping_add((cursor as u32).wrapping_mul(4));
                if va_in_ranges(pc, wrapper_ranges) {
                    return None;
                }
                let word = words[cursor];
                let decoded = decode(word);
                // IDO/GCC emits `break 6` (0x1800 = 6144, signed div overflow)
                // and `break 7` (0x1c00 = 7168, div-by-zero) inside libultra
                // `osRecvMesg`'s `(mq->first + 1) % mq->msgCount` modulo.
                // Treat those compiler divide guards as non-returning aborts
                // ONLY inside uniquely recognized `osRecvMesg`.
                if is_recognized_recv
                    && matches!(decoded, Instruction::Break { code: 0x1800 | 0x1c00 })
                {
                    raw_blocks.insert(start, (cursor + 1, WrapTerm::AbortTrap));
                    break;
                }
                if is_exception_or_trap_instruction(&decoded) {
                    return None;
                }
                let term = match classify_control(word) {
                    ControlOp::Plain => {
                        cursor += 1;
                        if leaders.contains(&cursor) {
                            Some((cursor, WrapTerm::Fallthrough(cursor)))
                        } else {
                            None
                        }
                    }
                    ControlOp::Eret
                    | ControlOp::Trap
                    | ControlOp::Invalid { .. }
                    | ControlOp::Jalr { .. } => {
                        return None;
                    }
                    ControlOp::Jr { rs } => {
                        if rs != 31 {
                            return None;
                        }
                        let &delay = words.get(cursor + 1)?;
                        let delay_pc = pc.wrapping_add(4);
                        if va_in_ranges(delay_pc, wrapper_ranges) || !is_valid_delay_slot(delay) {
                            return None;
                        }
                        saw_return = true;
                        Some((cursor + 2, WrapTerm::Return))
                    }
                    ControlOp::J { target } => {
                        let &delay = words.get(cursor + 1)?;
                        if va_in_ranges(pc.wrapping_add(4), wrapper_ranges)
                            || !is_valid_delay_slot(delay)
                        {
                            return None;
                        }
                        let target_va = ((pc.wrapping_add(4)) & 0xf000_0000) | (target << 2);
                        if va_in_ranges(target_va, wrapper_ranges) {
                            return None;
                        }
                        let target_idx =
                            target_word_index(target_va, image_va_start, words.len())?;
                        Some((cursor + 2, WrapTerm::Jump(target_idx)))
                    }
                    ControlOp::UnconditionalBranch { target } => {
                        let &delay = words.get(cursor + 1)?;
                        if va_in_ranges(pc.wrapping_add(4), wrapper_ranges)
                            || !is_valid_delay_slot(delay)
                        {
                            return None;
                        }
                        let target_va = pc.wrapping_add(4).wrapping_add(target.wrapping_mul(4));
                        if va_in_ranges(target_va, wrapper_ranges) {
                            return None;
                        }
                        let target_idx =
                            target_word_index(target_va, image_va_start, words.len())?;
                        Some((cursor + 2, WrapTerm::Jump(target_idx)))
                    }
                    ControlOp::UntakenBranch { likely, link } => {
                        if likely || link {
                            return None;
                        }
                        let &delay = words.get(cursor + 1)?;
                        if va_in_ranges(pc.wrapping_add(4), wrapper_ranges)
                            || !is_valid_delay_slot(delay)
                        {
                            return None;
                        }
                        let fallthrough_idx = cursor + 2;
                        if fallthrough_idx >= words.len() {
                            return None;
                        }
                        Some((cursor + 2, WrapTerm::Jump(fallthrough_idx)))
                    }
                    ControlOp::Branch { target, link } | ControlOp::BranchLikely { target, link } => {
                        if link {
                            return None;
                        }
                        let likely = matches!(classify_control(word), ControlOp::BranchLikely { .. });
                        let &delay = words.get(cursor + 1)?;
                        if va_in_ranges(pc.wrapping_add(4), wrapper_ranges)
                            || !is_valid_delay_slot(delay)
                        {
                            return None;
                        }
                        let target_va = pc.wrapping_add(4).wrapping_add(target.wrapping_mul(4));
                        if va_in_ranges(target_va, wrapper_ranges) {
                            return None;
                        }
                        let target_idx =
                            target_word_index(target_va, image_va_start, words.len())?;
                        let fallthrough_idx = cursor + 2;
                        if fallthrough_idx >= words.len() {
                            return None;
                        }
                        Some((
                            cursor + 2,
                            WrapTerm::Branch {
                                target: target_idx,
                                fallthrough: fallthrough_idx,
                                likely,
                            },
                        ))
                    }
                    ControlOp::Jal { target } => {
                        let &delay = words.get(cursor + 1)?;
                        if va_in_ranges(pc.wrapping_add(4), wrapper_ranges)
                            || !is_valid_delay_slot(delay)
                        {
                            return None;
                        }
                        let target_va = ((pc.wrapping_add(4)) & 0xf000_0000) | (target << 2);
                        if target_va == os_pi_start_dma || va_in_ranges(target_va, wrapper_ranges) {
                            return None;
                        }
                        let next_idx = cursor + 2;
                        if next_idx >= words.len() {
                            return None;
                        }
                        nested_calls.insert(target_va);
                        Some((
                            cursor + 2,
                            WrapTerm::Call {
                                target_va,
                                next: next_idx,
                            },
                        ))
                    }
                };
                if let Some((end, term)) = term {
                    match &term {
                        WrapTerm::Fallthrough(next)
                        | WrapTerm::Jump(next)
                        | WrapTerm::Call { next, .. } => {
                            if leaders.insert(*next) {
                                worklist.push_back(*next);
                            }
                        }
                        WrapTerm::Branch {
                            target,
                            fallthrough,
                            ..
                        } => {
                            if leaders.insert(*target) {
                                worklist.push_back(*target);
                            }
                            if leaders.insert(*fallthrough) {
                                worklist.push_back(*fallthrough);
                            }
                        }
                        WrapTerm::Return | WrapTerm::AbortTrap => {}
                    }
                    raw_blocks.insert(start, (end, term));
                    break;
                }
            }
        }

        if !saw_return {
            return None;
        }
        let child_allow_scheduler = (depth == 0
            && context.os_recv_mesg.map(|v| v.get()) == Some(callee_va))
            || (depth == 1
                && allow_scheduler_yield
                && context.os_start_thread.map(|v| v.get()) == Some(callee_va));
        let eff_allow_caller_ptr = allow_caller_ptr || child_allow_scheduler;
        let mut nested_summaries = BTreeMap::<u32, CalleeSummary>::new();
        let mut yield_stored_args = BTreeMap::<u32, (u8, u8)>::new();
        for &nested in &nested_calls {
            if let Some(summary) = verify_returning_callee(
                words,
                image_va_start,
                nested,
                os_pi_start_dma,
                context,
                child_allow_scheduler,
                eff_allow_caller_ptr,
                wrapper_ranges,
                depth + 1,
                active_stack,
            ) {
                nested_summaries.insert(nested, summary);
            } else if child_allow_scheduler {
                let stored_args = verify_scheduler_yield_primitive(
                    words,
                    image_va_start,
                    nested,
                    os_pi_start_dma,
                    context,
                    wrapper_ranges,
                    depth + 1,
                    active_stack,
                )?;
                yield_stored_args.insert(nested, stored_args);
                nested_summaries.insert(
                    nested,
                    CalleeSummary {
                        may_clobber_caller_frame: false,
                        mutated_caller_arg_mask: 0,
                        stored_via_caller_arg_mask: 0,
                        reads_uninit_caller_saved: 0,
                        must_written_caller_saved: 0,
                        may_write_crafted_mem: false,
                        may_write_unproven_ptr: false,
                        may_store_nonconst_nonprivate: true,
                        may_taint_cop0: false,
                        may_taint_cop1: false,
                        stored_arg_mask: 0,
                        stored_arg_small_field_only: 0,
                        stored_arg_base_mask: [0u8; 4],
                        returns_clean_loaded_v0: false,
                        returned_v0_ptr_arg_mask: None,
                        trusted_global_words: None,
                        nonconst_const_stores: None,
                        thread_global_trust_violated: false,
                    },
                );
            } else {
                return None;
            }
        }

        // Split interior leaders and run callee-saved / $ra preservation fixpoint.
        let mut blocks = Vec::new();
        let mut by_start = BTreeMap::new();
        for (&start, (end, term)) in &raw_blocks {
            if let Some(&split) = leaders.range((start + 1)..*end).next() {
                if !matches!(term, WrapTerm::Fallthrough(_) | WrapTerm::AbortTrap)
                    && split == end - 1
                {
                    return None;
                }
                let block_idx = blocks.len();
                by_start.insert(start, block_idx);
                blocks.push(WrapBlock {
                    start,
                    end: split,
                    term: WrapTerm::Fallthrough(split),
                });
                if !raw_blocks.contains_key(&split) {
                    let mut cur = split;
                    while let Some(&next_split) = leaders.range((cur + 1)..*end).next() {
                        if !matches!(term, WrapTerm::Fallthrough(_) | WrapTerm::AbortTrap)
                            && next_split == end - 1
                        {
                            return None;
                        }
                        let idx = blocks.len();
                        by_start.insert(cur, idx);
                        blocks.push(WrapBlock {
                            start: cur,
                            end: next_split,
                            term: WrapTerm::Fallthrough(next_split),
                        });
                        cur = next_split;
                    }
                    let idx = blocks.len();
                    by_start.insert(cur, idx);
                    blocks.push(WrapBlock {
                        start: cur,
                        end: *end,
                        term: term.clone(),
                    });
                }
            } else {
                let block_idx = blocks.len();
                by_start.insert(start, block_idx);
                blocks.push(WrapBlock {
                    start,
                    end: *end,
                    term: term.clone(),
                });
            }
        }

        let &entry_block = by_start.get(&entry_idx)?;
        let mut incoming: Vec<Option<CalleeState>> = vec![None; blocks.len()];
        let mut entry_state = CalleeState::entry(eff_allow_caller_ptr);
        entry_state.thread_global_trust = depth == 1
            && allow_scheduler_yield
            && context.os_start_thread.map(|v| v.get()) == Some(callee_va);
        incoming[entry_block] = Some(entry_state);
        let mut q = BTreeSet::from([entry_block]);
        let mut verified_returns = BTreeMap::<usize, CalleeState>::new();
        let mut abort_states = BTreeMap::<usize, CalleeState>::new();
        let mut steps = 0usize;

        let push_edge = |target_start: usize,
                             out: &CalleeState,
                             incoming: &mut [Option<CalleeState>],
                             q: &mut BTreeSet<usize>| {
            let Some(&succ_idx) = by_start.get(&target_start) else {
                return;
            };
            let next_state = match &incoming[succ_idx] {
                Some(prev) => prev.join(out),
                None => out.clone(),
            };
            if incoming[succ_idx].as_ref() != Some(&next_state) {
                incoming[succ_idx] = Some(next_state);
                q.insert(succ_idx);
            }
        };

        while let Some(block_idx) = q.pop_first() {
            steps += 1;
            if steps > MAX_FIXPOINT_STEPS {
                return None;
            }
            let block = &blocks[block_idx];
            let mut state = incoming[block_idx].clone()?;
            match &block.term {
                WrapTerm::Fallthrough(next) => {
                    for &w in &words[block.start..block.end] {
                        if !exec_callee_word(&mut state, w) {
                            return None;
                        }
                    }
                    push_edge(*next, &state, &mut incoming, &mut q);
                }
                WrapTerm::Jump(target) => {
                    for &w in &words[block.start..block.end - 2] {
                        if !exec_callee_word(&mut state, w) {
                            return None;
                        }
                    }
                    if !exec_callee_word(&mut state, words[block.end - 1]) {
                        return None;
                    }
                    push_edge(*target, &state, &mut incoming, &mut q);
                }
                WrapTerm::Branch {
                    target,
                    fallthrough,
                    likely,
                } => {
                    for &w in &words[block.start..block.end - 2] {
                        if !exec_callee_word(&mut state, w) {
                            return None;
                        }
                    }
                    state.reads_uninit_caller_saved |= word_read_gprs(words[block.end - 2])
                        & CALLER_SAVED_NON_ARG_MASK
                        & !state.written_caller_saved;
                    let mut taken = state.clone();
                    if !exec_callee_word(&mut taken, words[block.end - 1]) {
                        return None;
                    }
                    push_edge(*target, &taken, &mut incoming, &mut q);
                    let fall = if *likely { &state } else { &taken };
                    push_edge(*fallthrough, fall, &mut incoming, &mut q);
                }
                WrapTerm::Call { target_va, next } => {
                    for &w in &words[block.start..block.end - 2] {
                        if !exec_callee_word(&mut state, w) {
                            return None;
                        }
                    }
                    let return_va = image_va_start.wrapping_add((block.end as u32).wrapping_mul(4));
                    state.set_reg(31, CalleeVal::Const(return_va));
                    if !exec_callee_word(&mut state, words[block.end - 1]) {
                        return None;
                    }
                    if state.regs[31] != CalleeVal::Const(return_va)
                        || state.sp_escaped
                        || !matches!(state.regs[29], CalleeVal::Sp(s) if s <= 0)
                    {
                        return None;
                    }
                    if let Some(&(direct_stored, small_field_stored)) =
                        yield_stored_args.get(target_va)
                    {
                        let is_recognized_start_thread = depth == 1
                            && allow_scheduler_yield
                            && context.os_start_thread.map(|v| v.get()) == Some(callee_va);
                        for k in 0..4usize {
                            let bit = 1u8 << k;
                            if (direct_stored & bit) != 0
                                && !matches!(
                                    state.regs[4 + k],
                                    CalleeVal::CallerPtr(_, _)
                                        | CalleeVal::GlobalPtr(_, _)
                                        | CalleeVal::Const(0)
                                )
                            {
                                return None;
                            }
                            if (small_field_stored & bit) != 0 {
                                let ok = match state.regs[4 + k] {
                                    CalleeVal::CallerPtr(_, _)
                                    | CalleeVal::GlobalPtr(_, _)
                                    | CalleeVal::Const(0) => true,
                                    CalleeVal::Const(addr) if is_recognized_start_thread => {
                                        addr != os_pi_start_dma
                                            && !va_in_ranges(addr, wrapper_ranges)
                                    }
                                    _ => false,
                                };
                                if !ok {
                                    return None;
                                }
                            }
                        }
                    }
                    state.clobber_nested_call(nested_summaries.get(target_va).copied());
                    push_edge(*next, &state, &mut incoming, &mut q);
                }
                WrapTerm::Return => {
                    for &w in &words[block.start..block.end - 2] {
                        if !exec_callee_word(&mut state, w) {
                            return None;
                        }
                    }
                    // `jr $ra` latches `$ra` BEFORE executing its delay slot.
                    if state.regs[31] != CalleeVal::Initial(31) {
                        return None;
                    }
                    if !exec_callee_word(&mut state, words[block.end - 1]) {
                        return None;
                    }
                    if !state.callee_saved_restored() {
                        return None;
                    }
                    verified_returns.insert(block_idx, state);
                }
                WrapTerm::AbortTrap => {
                    for &w in &words[block.start..block.end - 1] {
                        if !exec_callee_word(&mut state, w) {
                            return None;
                        }
                    }
                    abort_states.insert(block_idx, state);
                }
            }
        }

        let total_returns = blocks
            .iter()
            .filter(|b| matches!(b.term, WrapTerm::Return))
            .count();
        if total_returns == 0 || verified_returns.len() != total_returns {
            return None;
        }
        let mut may_clobber_caller_frame = false;
        let mut mutated_caller_arg_mask = 0u8;
        let mut stored_via_caller_arg_mask = 0u8;
        let mut reads_uninit_caller_saved = 0u32;
        let mut must_written_caller_saved = CALLER_SAVED_NON_ARG_MASK;
        let mut may_write_crafted_mem = false;
        let mut may_write_unproven_ptr = false;
        let mut may_store_nonconst_nonprivate = false;
        let mut may_taint_cop0 = false;
        let mut may_taint_cop1 = false;
        let mut stored_arg_mask = 0u8;
        let mut stored_arg_wide_mask = 0u8;
        let mut stored_arg_base_mask = [0u8; 4];
        let mut returns_clean_loaded_v0 = true;
        let mut returned_v0_ptr_arg_mask: Option<u8> = Some(0);
        let mut trusted_global_words = None;
        let mut nonconst_const_stores = None;
        let mut thread_global_trust_violated = false;
        for st in verified_returns.values().chain(abort_states.values()) {
            trusted_global_words =
                GlobalWordSpan::union(trusted_global_words, st.trusted_global_words);
            nonconst_const_stores =
                GlobalWordSpan::union(nonconst_const_stores, st.nonconst_const_stores);
            thread_global_trust_violated |= st.thread_global_trust_violated;
        }
        thread_global_trust_violated |= trusted_global_words
            .is_some_and(|t| nonconst_const_stores.is_some_and(|c| c.overlaps(t)));
        for st in verified_returns.values() {
            may_clobber_caller_frame |= st.may_clobber_caller_frame;
            mutated_caller_arg_mask |= st.mutated_caller_arg_mask;
            stored_via_caller_arg_mask |= st.stored_via_caller_arg_mask;
            reads_uninit_caller_saved |= st.reads_uninit_caller_saved;
            must_written_caller_saved &= st.written_caller_saved;
            may_write_crafted_mem |= st.may_write_crafted_mem;
            may_write_unproven_ptr |= st.unproven_ptr_write != UnprovenWrite::None;
            may_store_nonconst_nonprivate |= st.may_store_nonconst_nonprivate;
            may_taint_cop0 |= st.cop0_tainted;
            may_taint_cop1 |= st.cop_data_tainted;
            stored_arg_mask |= st.stored_arg_mask;
            stored_arg_wide_mask |= st.stored_arg_wide_mask;
            for k in 0..4usize {
                stored_arg_base_mask[k] |= st.stored_arg_base_mask[k];
            }
            returns_clean_loaded_v0 &=
                !st.may_write_crafted_mem && (st.clean_loaded_regs & (1u32 << 2)) != 0;
            returned_v0_ptr_arg_mask = match (returned_v0_ptr_arg_mask, st.regs[2]) {
                (Some(acc), CalleeVal::CallerPtr(m, 0) | CalleeVal::GlobalPtr(m, 0))
                    if !st.caller_ptr_mutated =>
                {
                    Some(acc | m)
                }
                _ => None,
            };
        }
        for st in abort_states.values() {
            may_clobber_caller_frame |= st.may_clobber_caller_frame;
            mutated_caller_arg_mask |= st.mutated_caller_arg_mask;
            stored_via_caller_arg_mask |= st.stored_via_caller_arg_mask;
            reads_uninit_caller_saved |= st.reads_uninit_caller_saved;
            must_written_caller_saved &= st.written_caller_saved;
            may_write_crafted_mem |= st.may_write_crafted_mem;
            may_write_unproven_ptr |= st.unproven_ptr_write != UnprovenWrite::None;
            may_store_nonconst_nonprivate |= st.may_store_nonconst_nonprivate;
            may_taint_cop0 |= st.cop0_tainted;
            may_taint_cop1 |= st.cop_data_tainted;
            stored_arg_mask |= st.stored_arg_mask;
            stored_arg_wide_mask |= st.stored_arg_wide_mask;
            for k in 0..4usize {
                stored_arg_base_mask[k] |= st.stored_arg_base_mask[k];
            }
        }
        if mutated_caller_arg_mask != 0 || may_write_unproven_ptr {
            returned_v0_ptr_arg_mask = None;
        }
        let stored_arg_small_field_only = stored_arg_mask & !stored_arg_wide_mask;
        Some(CalleeSummary {
            may_clobber_caller_frame,
            mutated_caller_arg_mask,
            stored_via_caller_arg_mask,
            reads_uninit_caller_saved,
            must_written_caller_saved,
            may_write_crafted_mem,
            may_write_unproven_ptr,
            may_store_nonconst_nonprivate,
            may_taint_cop0,
            may_taint_cop1,
            stored_arg_mask,
            stored_arg_small_field_only,
            stored_arg_base_mask,
            returns_clean_loaded_v0,
            returned_v0_ptr_arg_mask,
            trusted_global_words,
            nonconst_const_stores,
            thread_global_trust_violated,
        })
    })();

    active_stack.remove(&callee_va);
    result
}

fn verify_wrapper_candidate(
    words: &[u32],
    image_va_start: u32,
    window: &[u32],
    entry_va: u32,
    os_pi_start_dma: u32,
    context: DmaWrapperContext,
) -> Option<PiStartDmaWrapper> {
    let cfg = build_wrapper_cfg(window, entry_va, os_pi_start_dma)?;
    let mut forbidden_ranges: Vec<(u32, u32)> = cfg
        .blocks
        .iter()
        .map(|b| {
            (
                entry_va.wrapping_add((b.start as u32).wrapping_mul(4)),
                entry_va.wrapping_add((b.end as u32).wrapping_mul(4)),
            )
        })
        .collect();
    // Forbid helpers from reaching `os_pi_start_dma` by ANY path (fallthrough,
    // tail `j`, branch, or `jal`).
    forbidden_ranges.push((os_pi_start_dma, os_pi_start_dma.saturating_add(4)));
    let mut active_stack = BTreeSet::new();
    let mut callee_summaries = BTreeMap::new();
    for block in &cfg.blocks {
        if let WrapTerm::Call { target_va, .. } = block.term {
            if target_va != os_pi_start_dma && !callee_summaries.contains_key(&target_va) {
                let summary = verify_returning_callee(
                    words,
                    image_va_start,
                    target_va,
                    os_pi_start_dma,
                    context,
                    false,
                    false,
                    &forbidden_ranges,
                    0,
                    &mut active_stack,
                )?;
                callee_summaries.insert(target_va, summary);
            }
        }
    }
    // Pass 1: acyclic entry iteration — guarantees zero pre-call base offsets.
    let entry_pass = run_wrapper_pass(
        &cfg,
        window,
        entry_va,
        os_pi_start_dma,
        &callee_summaries,
        false,
    )?;
    let e_state = &entry_pass.dma_call_state;
    if e_state.regs[6] != WrapVal::Const(0) {
        return None;
    }
    let WrapVal::Arg(dev_reg) = e_state.regs[7] else {
        return None;
    };
    let WrapVal::Arg(dram_reg) = e_state.stack_word(0x10) else {
        return None;
    };
    let (size_reg, size_is_end) = match e_state.stack_word(0x14) {
        WrapVal::Arg(r) | WrapVal::Chunk { reg: r, .. } => (r, false),
        WrapVal::EndMinusStart { start, end }
        | WrapVal::ChunkEndMinusStart { start, end, .. }
            if start == dev_reg =>
        {
            (end, true)
        }
        _ => return None,
    };
    if dev_reg == dram_reg || dev_reg == size_reg || dram_reg == size_reg {
        return None;
    }

    // Pass 2: full CFG fixpoint (including all branches and backedges).
    let full_pass = run_wrapper_pass(
        &cfg,
        window,
        entry_va,
        os_pi_start_dma,
        &callee_summaries,
        true,
    )?;
    let f_state = &full_pass.dma_call_state;
    if f_state.regs[6] != WrapVal::Const(0) {
        return None;
    }
    let f_dev = f_state.regs[7];
    let f_dram = f_state.stack_word(0x10);
    let f_len = f_state.stack_word(0x14);

    let expected_len_key = LenKey {
        reg: size_reg,
        start_if_end: size_is_end.then_some(dev_reg),
    };
    let expected_return_blocks = cfg
        .blocks
        .iter()
        .filter(|b| matches!(b.term, WrapTerm::Return))
        .count();
    if expected_return_blocks == 0 || full_pass.return_states.len() != expected_return_blocks {
        return None;
    }

    let in_dma_loop = !cfg.dma_loop_blocks.is_empty();
    let chunked = if in_dma_loop {
        // Chunked loop: both cursors must advance by the EXACT SAME verified
        // `min(rem, cap)` chunk step passed to `osPiStartDma`, the loop's
        // remainder feeding that clamp must be reduced on every backedge by
        // that exact same step, and EVERY return path must prove the remainder
        // reached zero (or zero input length, with at least one RemZero exit).
        let WrapVal::Cursor {
            base: d_base,
            step: dev_step,
            stepped: true,
        } = f_dev
        else {
            return None;
        };
        let WrapVal::Cursor {
            base: m_base,
            step: dram_step,
            stepped: true,
        } = f_dram
        else {
            return None;
        };
        if d_base != dev_reg || m_base != dram_reg || dev_step != dram_step {
            return None;
        }
        let (dma_step, rem_step) = if size_is_end {
            match f_len {
                WrapVal::ChunkEndMinusStart {
                    start,
                    end,
                    cap,
                    origin,
                    rem_step: Some(rem_step),
                } if start == dev_reg && end == size_reg => (
                    ChunkStep {
                        reg: end,
                        is_end: true,
                        cap,
                        origin,
                    },
                    rem_step,
                ),
                _ => return None,
            }
        } else {
            match f_len {
                WrapVal::Chunk {
                    reg,
                    cap,
                    origin,
                    rem_step: Some(rem_step),
                } if reg == size_reg => (
                    ChunkStep {
                        reg,
                        is_end: false,
                        cap,
                        origin,
                    },
                    rem_step,
                ),
                _ => return None,
            }
        };
        if dev_step != dma_step || rem_step != dma_step {
            return None;
        }
        let mut saw_rem_zero_exit = false;
        for ret_state in full_pass.return_states.values() {
            match ret_state.exit_proof {
                Some(ExhaustedProof::RemZero(k, s))
                | Some(ExhaustedProof::ZeroInputOrRemZero(k, s))
                    if k == expected_len_key && s == dma_step =>
                {
                    saw_rem_zero_exit = true;
                }
                Some(ExhaustedProof::ZeroInput(k)) if k == expected_len_key => {}
                _ => return None,
            }
        }
        if !saw_rem_zero_exit {
            return None;
        }
        true
    } else {
        // Straight-line 1-shot wrapper: no cursor advance, exact unmodified
        // size, and EVERY return path must either complete `osPiStartDma` or
        // prove zero input length.
        if f_dev != WrapVal::Arg(dev_reg) || f_dram != WrapVal::Arg(dram_reg) {
            return None;
        }
        let len_ok = if size_is_end {
            matches!(
                f_len,
                WrapVal::EndMinusStart { start, end } if start == dev_reg && end == size_reg
            )
        } else {
            f_len == WrapVal::Arg(size_reg)
        };
        if !len_ok {
            return None;
        }
        let mut saw_dma_done_exit = false;
        for ret_state in full_pass.return_states.values() {
            match ret_state.exit_proof {
                Some(ExhaustedProof::DmaDone) => {
                    saw_dma_done_exit = true;
                }
                Some(ExhaustedProof::ZeroInputOrDmaDone(k)) if k == expected_len_key => {
                    saw_dma_done_exit = true;
                }
                Some(ExhaustedProof::ZeroInput(k)) if k == expected_len_key => {}
                _ => return None,
            }
        }
        if !saw_dma_done_exit {
            return None;
        }
        false
    };

    Some(PiStartDmaWrapper {
        entry_va,
        dram_register: dram_reg,
        device_register: dev_reg,
        size_register: size_reg,
        size_is_end,
        chunked,
        nested_dma_call_pc: cfg.dma_call_pc,
        callers: Vec::new(),
        relies_on_thread_global_trust: callee_summaries
            .values()
            .any(|s: &CalleeSummary| s.trusted_global_words.is_some()),
        required_zero_arg: None,
        required_align_mask: 0,
    })
}

#[inline]
fn is_callee_saved_gpr(reg: u8) -> bool {
    matches!(reg, 16..=23 | 28 | 29 | 30)
}

#[inline]
fn is_pi_mmio_addr(addr: u32) -> bool {
    crate::hardware_address::direct_mapped_physical_address(addr)
        .is_some_and(|pa| (0x0460_0000..=0x0460_0038).contains(&pa))
}

#[inline]
fn is_pi_status_addr(addr: u32) -> bool {
    crate::hardware_address::direct_mapped_physical_address(addr) == Some(0x0460_0010)
}

/// True iff `target_va` starts a 2-instruction pure infinite hang loop
/// (`j target_va; nop` or `b target_va; nop`) that performs zero side effects
/// and can never return.
fn is_infinite_hang_target(words: &[u32], image_va_start: u32, target_va: u32) -> bool {
    let Some(idx) = target_word_index(target_va, image_va_start, words.len()) else {
        return false;
    };
    let Some(&w0) = words.get(idx) else {
        return false;
    };
    let Some(&w1) = words.get(idx + 1) else {
        return false;
    };
    if w1 != 0 {
        return false;
    }
    match classify_control(w0) {
        ControlOp::J { target } => {
            let dest = (target_va.wrapping_add(4) & 0xf000_0000) | (target << 2);
            dest == target_va
        }
        ControlOp::UnconditionalBranch { target } => {
            target_va.wrapping_add(4).wrapping_add(target.wrapping_mul(4)) == target_va
        }
        _ => false,
    }
}

/// Pure register-save leaf (`sw $r, off($a0)...; jr $ra; sw ...`): writes only
/// aligned words inside `[0, 64)` relative to `$a0`, performs zero GPR writes
/// or calls, and returns the exact byte extent `max_off + 4`.
fn is_stack_reg_save_leaf(words: &[u32]) -> Option<i32> {
    const MAX_SAVE_WORDS: usize = 16;
    let mut max_end = 0i32;
    let check_sw = |w: u32, max_end: &mut i32| -> bool {
        let op = w >> 26;
        let rs = ((w >> 21) & 0x1f) as u8;
        let rt = ((w >> 16) & 0x1f) as u8;
        let off = i32::from((w & 0xffff) as i16);
        if op == 0x2b && rs == 4 && rt != 0 && (0..=60).contains(&off) && off % 4 == 0 {
            *max_end = (*max_end).max(off + 4);
            true
        } else {
            false
        }
    };
    for (i, &word) in words.iter().take(MAX_SAVE_WORDS).enumerate() {
        if word == 0x03e0_0008 {
            let delay = *words.get(i + 1)?;
            if delay == 0 || check_sw(delay, &mut max_end) {
                return (max_end > 0).then_some(max_end);
            }
            return None;
        }
        if !matches!(classify_control(word), ControlOp::Plain) || !check_sw(word, &mut max_end) {
            return None;
        }
    }
    None
}

/// Pure register-restore leaf (`lw $r, off($a0)...; jr $ra; lw ...`): reads
/// only aligned words relative to `$a0` into non-`$sp`/non-`$ra` registers,
/// performs zero memory stores and zero calls.
fn is_stack_reg_restore_leaf(words: &[u32]) -> bool {
    const MAX_RESTORE_WORDS: usize = 16;
    let mut saw_load = false;
    let check_lw = |w: u32, saw_load: &mut bool| -> bool {
        let op = w >> 26;
        let rs = ((w >> 21) & 0x1f) as u8;
        let rt = ((w >> 16) & 0x1f) as u8;
        let off = i32::from((w & 0xffff) as i16);
        if op == 0x23
            && rs == 4
            && rt != 0
            && rt != 29
            && rt != 31
            && (0..=60).contains(&off)
            && off % 4 == 0
        {
            *saw_load = true;
            true
        } else {
            false
        }
    };
    for (i, &word) in words.iter().take(MAX_RESTORE_WORDS).enumerate() {
        if word == 0x03e0_0008 {
            return words
                .get(i + 1)
                .is_some_and(|&delay| (delay == 0 || check_lw(delay, &mut saw_load)) && saw_load);
        }
        if !matches!(classify_control(word), ControlOp::Plain) || !check_lw(word, &mut saw_load) {
            return false;
        }
    }
    false
}

/// Verify a standard libultra `osYieldThread()` helper cross-authenticated
/// against the uniquely recognized `osRecvMesg` in the same `boot` image:
/// straight-line (`<= 24` words), calling ONLY scheduler primitives already
/// called directly by `osRecvMesg` (`__osDisableInt`, `__osEnqueueAndYield`,
/// `__osRestoreInt`), writing only to its own `$sp` frame plus
/// `sh 2, 16(*__osRunningThread)` (`OS_STATE_RUNNABLE = 2`), zero PI MMIO
/// writes, and restoring `$sp == 0` at `jr $ra`.
fn is_os_yield_thread_helper(
    words: &[u32],
    image_va_start: u32,
    target_va: u32,
    os_recv_mesg_va: u32,
    os_pi_start_dma_va: u32,
) -> bool {
    const MAX_RECV_SCAN: usize = 72;
    const MAX_YIELD_WORDS: usize = 24;
    if target_va == os_pi_start_dma_va || target_va == os_recv_mesg_va {
        return false;
    }
    let Some(recv_idx) = target_word_index(os_recv_mesg_va, image_va_start, words.len()) else {
        return false;
    };
    let mut recv_callees = BTreeSet::<u32>::new();
    for (off, &w) in words[recv_idx..].iter().take(MAX_RECV_SCAN).enumerate() {
        let pc = os_recv_mesg_va.wrapping_add((off as u32).wrapping_mul(4));
        if let Some(t) = direct_jal_target(w, VirtualAddress::new(pc)) {
            if t != os_pi_start_dma_va {
                recv_callees.insert(t);
            }
        }
    }
    if recv_callees.len() < 2 {
        return false;
    }
    let Some(y_idx) = target_word_index(target_va, image_va_start, words.len()) else {
        return false;
    };
    let y_win = &words[y_idx..(y_idx + MAX_YIELD_WORDS).min(words.len())];

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum YVal {
        Unknown,
        Const(u32),
        Stack(i32),
        GlobalThreadPtr,
    }
    let mut regs = [YVal::Unknown; 32];
    regs[0] = YVal::Const(0);
    regs[29] = YVal::Stack(0);
    let mut called = BTreeSet::<u32>::new();
    let mut saw_runnable_sh = false;

    let step_y = |w: u32, regs: &mut [YVal; 32], saw_runnable_sh: &mut bool| -> bool {
        if w == 0 {
            return true;
        }
        let op = w >> 26;
        let rs = ((w >> 21) & 0x1f) as usize;
        let rt = ((w >> 16) & 0x1f) as usize;
        let rd = ((w >> 11) & 0x1f) as usize;
        let imm = i32::from((w & 0xffff) as i16);
        match op {
            0x0f => {
                if rt != 0 {
                    regs[rt] = YVal::Const((w & 0xffff) << 16);
                }
            }
            0x09 => {
                if rt != 0 {
                    regs[rt] = match regs[rs] {
                        YVal::Const(v) => YVal::Const(v.wrapping_add(imm as u32)),
                        YVal::Stack(sp) => sp.checked_add(imm).map_or(YVal::Unknown, YVal::Stack),
                        other if imm == 0 => other,
                        _ => YVal::Unknown,
                    };
                }
            }
            0x00 if matches!(w & 0x7ff, 0x21 | 0x25 | 0x2d) => {
                if rd != 0 {
                    regs[rd] = if rt == 0 {
                        regs[rs]
                    } else if rs == 0 {
                        regs[rt]
                    } else {
                        YVal::Unknown
                    };
                }
            }
            0x23 => {
                if rt != 0 {
                    regs[rt] = match regs[rs] {
                        YVal::Const(base) => {
                            let addr = base.wrapping_add(imm as u32);
                            if (0x8000_0000..0x8080_0000).contains(&addr) {
                                YVal::GlobalThreadPtr
                            } else {
                                YVal::Unknown
                            }
                        }
                        _ => YVal::Unknown,
                    };
                }
            }
            0x2b => {
                // Only stack-frame saves inside the callee's own negative frame.
                let YVal::Stack(sp) = regs[rs] else {
                    return false;
                };
                if sp.checked_add(imm).is_none_or(|slot| slot >= 0) {
                    return false;
                }
            }
            0x29 => {
                // `sh $r, 16(*__osRunningThread)` with `$r == 2` (`OS_STATE_RUNNABLE`).
                if regs[rs] == YVal::GlobalThreadPtr && regs[rt] == YVal::Const(2) && imm == 16 {
                    *saw_runnable_sh = true;
                } else {
                    return false;
                }
            }
            _ => return false,
        }
        regs[0] = YVal::Const(0);
        true
    };

    let mut i = 0usize;
    while i < y_win.len() {
        let w = y_win[i];
        let pc = target_va.wrapping_add((i as u32).wrapping_mul(4));
        if w == 0x03e0_0008 {
            let Some(&delay) = y_win.get(i + 1) else {
                return false;
            };
            if !matches!(classify_control(delay), ControlOp::Plain)
                || !step_y(delay, &mut regs, &mut saw_runnable_sh)
            {
                return false;
            }
            return regs[29] == YVal::Stack(0) && called.len() >= 2 && saw_runnable_sh;
        }
        match classify_control(w) {
            ControlOp::Plain => {
                if !step_y(w, &mut regs, &mut saw_runnable_sh) {
                    return false;
                }
                i += 1;
            }
            ControlOp::Jal { .. } => {
                let Some(&delay) = y_win.get(i + 1) else {
                    return false;
                };
                if !matches!(classify_control(delay), ControlOp::Plain)
                    || !step_y(delay, &mut regs, &mut saw_runnable_sh)
                {
                    return false;
                }
                let Some(t) = direct_jal_target(w, VirtualAddress::new(pc)) else {
                    return false;
                };
                if !recv_callees.contains(&t) {
                    return false;
                }
                called.insert(t);
                for r in 1..32u8 {
                    if !is_callee_saved_gpr(r) {
                        regs[r as usize] = YVal::Unknown;
                    }
                }
                i += 2;
            }
            _ => return false,
        }
    }
    false
}

/// Verify a straight-line 1-shot `osPiStartDma(..., OS_READ)` wrapper calling
/// a uniquely recognized `osRecvMesg` (alongside optional cache-maintenance
/// leaves, alignment-assert non-returning hang guards, caller-zero blocking
/// flag guard, and post-DMA `.bss` zero-fill tail).
fn verify_straight_pi_wrapper_with_known_recv(
    words: &[u32],
    image_va_start: u32,
    window: &[u32],
    entry_va: u32,
    os_pi_start_dma: u32,
    context: DmaWrapperContext,
) -> Option<PiStartDmaWrapper> {
    let os_recv_mesg = context.os_recv_mesg?.get();

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum SVal {
        Unknown,
        Const(u32),
        Stack(i32),
        Arg(u8),
        EndMinusStart { start: u8, end: u8 },
        EndPlusDram { end: u8, dram: u8 },
        DramEnd {
            start: Option<u8>,
            end_or_size: u8,
            dram: u8,
        },
        AlignTest { arg: u8, mask: u32 },
    }

    let mut regs = [SVal::Unknown; 32];
    regs[0] = SVal::Const(0);
    for r in 4..=7u8 {
        regs[r as usize] = SVal::Arg(r);
    }
    regs[29] = SVal::Stack(0);
    let mut stack = BTreeMap::<i32, SVal>::new();
    let mut frame_escaped = false;
    let mut unsafe_store = false;

    let step_s = |word: u32,
                  regs: &mut [SVal; 32],
                  stack: &mut BTreeMap<i32, SVal>,
                  frame_escaped: &mut bool,
                  unsafe_store: &mut bool| {
        if word == 0 {
            return;
        }
        let op = word >> 26;
        let rs = ((word >> 21) & 0x1f) as usize;
        let rt = ((word >> 16) & 0x1f) as usize;
        let rd = ((word >> 11) & 0x1f) as usize;
        let imm = i32::from((word & 0xffff) as i16);
        let uimm = word & 0xffff;
        match op {
            0x0f => {
                if rt != 0 {
                    regs[rt] = SVal::Const(uimm << 16);
                }
            }
            0x08 | 0x09 => {
                if rt != 0 {
                    if rs == 29 && rt != 29 {
                        *frame_escaped = true;
                    }
                    regs[rt] = match regs[rs] {
                        SVal::Const(c) => SVal::Const(c.wrapping_add(imm as u32)),
                        SVal::Stack(sp) => sp.checked_add(imm).map_or(SVal::Unknown, SVal::Stack),
                        other if imm == 0 => other,
                        _ => SVal::Unknown,
                    };
                }
            }
            0x0c => {
                // `andi`
                if rt != 0 {
                    regs[rt] = match regs[rs] {
                        SVal::Arg(arg) if matches!(uimm, 1 | 3 | 7 | 15) => {
                            SVal::AlignTest { arg, mask: uimm }
                        }
                        SVal::Const(c) => SVal::Const(c & uimm),
                        _ => SVal::Unknown,
                    };
                }
            }
            0x0d => {
                if rt != 0 {
                    regs[rt] = match regs[rs] {
                        SVal::Const(c) => SVal::Const(c | uimm),
                        other if uimm == 0 => other,
                        _ => SVal::Unknown,
                    };
                }
            }
            0x00 if matches!(word & 0x7ff, 0x21 | 0x25 | 0x2d) => {
                if rd != 0 {
                    if (rs == 29 || rt == 29) && rd != 29 {
                        *frame_escaped = true;
                    }
                    let a = regs[rs];
                    let b = regs[rt];
                    regs[rd] = if rt == 0 {
                        a
                    } else if rs == 0 {
                        b
                    } else if (word & 0x3f) == 0x21 {
                        match (a, b) {
                            (SVal::Const(x), SVal::Const(y)) => SVal::Const(x.wrapping_add(y)),
                            (SVal::Arg(x), SVal::Arg(y)) if x != y => {
                                SVal::EndPlusDram { end: x, dram: y }
                            }
                            (SVal::Arg(dram), SVal::EndMinusStart { start, end })
                            | (SVal::EndMinusStart { start, end }, SVal::Arg(dram))
                                if dram != start && dram != end =>
                            {
                                SVal::DramEnd {
                                    start: Some(start),
                                    end_or_size: end,
                                    dram,
                                }
                            }
                            _ => SVal::Unknown,
                        }
                    } else {
                        SVal::Unknown
                    };
                }
            }
            0x00 if (word & 0x7ff) == 0x23 => {
                // `subu`
                if rd != 0 {
                    regs[rd] = match (regs[rs], regs[rt]) {
                        (SVal::Const(x), SVal::Const(y)) => SVal::Const(x.wrapping_sub(y)),
                        (SVal::Arg(end), SVal::Arg(start)) if end != start => {
                            SVal::EndMinusStart { start, end }
                        }
                        (SVal::EndPlusDram { end, dram }, SVal::Arg(start))
                            if start != end && start != dram =>
                        {
                            SVal::DramEnd {
                                start: Some(start),
                                end_or_size: end,
                                dram,
                            }
                        }
                        _ => SVal::Unknown,
                    };
                }
            }
            0x23 => {
                if rt != 0 {
                    regs[rt] = match regs[rs] {
                        SVal::Stack(sp) => sp
                            .checked_add(imm)
                            .and_then(|slot| stack.get(&slot).copied())
                            .unwrap_or(SVal::Unknown),
                        _ => SVal::Unknown,
                    };
                }
            }
            0x2b => {
                if rt == 29 || matches!(regs[rt], SVal::Stack(_)) {
                    *frame_escaped = true;
                }
                match regs[rs] {
                    SVal::Stack(sp) => {
                        if let Some(slot) = sp.checked_add(imm) {
                            if slot % 4 == 0 {
                                stack.insert(slot, regs[rt]);
                            } else {
                                *unsafe_store = true;
                            }
                        } else {
                            *unsafe_store = true;
                        }
                    }
                    SVal::Const(base) => {
                        let addr = base.wrapping_add(imm as u32);
                        if rt == 29 || matches!(regs[rt], SVal::Stack(_)) {
                            *unsafe_store = true;
                        } else if is_pi_mmio_addr(addr)
                            && !(is_pi_status_addr(addr) && regs[rt] == SVal::Const(2))
                        {
                            *unsafe_store = true;
                        }
                    }
                    _ => {
                        *unsafe_store = true;
                    }
                }
            }
            0x28 | 0x29 | 0x2a | 0x2c | 0x2d | 0x2e | 0x38..=0x3f => {
                match regs[rs] {
                    SVal::Stack(sp) => {
                        if let Some(slot) = sp.checked_add(imm) {
                            stack.retain(|&s, _| s + 4 <= (slot & !7) || s >= (slot & !7) + 8);
                        } else {
                            *unsafe_store = true;
                        }
                    }
                    SVal::Const(base) => {
                        let addr = base.wrapping_add(imm as u32);
                        if is_pi_mmio_addr(addr) {
                            *unsafe_store = true;
                        }
                    }
                    _ => {
                        *unsafe_store = true;
                    }
                }
                if let Some(dst) = crate::pi_dma::epi_wrappers::written_gpr_pub(word) {
                    regs[dst as usize] = SVal::Unknown;
                }
            }
            _ => {
                if let Some(dst) = crate::pi_dma::epi_wrappers::written_gpr_pub(word) {
                    regs[dst as usize] = SVal::Unknown;
                }
            }
        }
        regs[0] = SVal::Const(0);
    };

    #[derive(Clone, Copy)]
    struct DmaObs {
        call_pc: u32,
        dev_reg: u8,
        dram_reg: u8,
        size_reg: u8,
        size_is_end: bool,
    }
    let mut dma_obs: Option<DmaObs> = None;
    let mut saw_recv = false;
    let mut saw_bss_tail = false;
    let mut required_zero_arg: Option<u8> = None;
    let mut align_checks: Vec<(u8, u32)> = Vec::new();
    let mut i = 0usize;

    while i < window.len() {
        let word = window[i];
        let pc = entry_va.wrapping_add((i as u32).wrapping_mul(4));
        if word == 0x03e0_0008 {
            let delay = *window.get(i + 1)?;
            if !is_valid_delay_slot(delay) {
                return None;
            }
            step_s(
                delay,
                &mut regs,
                &mut stack,
                &mut frame_escaped,
                &mut unsafe_store,
            );
            if unsafe_store || regs[29] != SVal::Stack(0) || !saw_recv {
                return None;
            }
            let obs = dma_obs?;
            if let Some(z) = required_zero_arg {
                if z == obs.dev_reg || z == obs.dram_reg || z == obs.size_reg {
                    return None;
                }
            }
            let mut required_align_mask = 0u32;
            for (arg, mask) in align_checks {
                if arg != obs.dev_reg && arg != obs.dram_reg && arg != obs.size_reg {
                    return None;
                }
                required_align_mask |= mask;
            }
            // Plain 3-arg `(dev, dram, size)` wrappers are verified exclusively
            // by `verify_wrapper_candidate` (with full `osRecvMesg` / thread-trust
            // verification); this fallback only admits extended W4-1a shapes.
            if !obs.size_is_end
                && !saw_bss_tail
                && required_zero_arg.is_none()
                && required_align_mask == 0
            {
                return None;
            }
            return Some(PiStartDmaWrapper {
                entry_va,
                dram_register: obs.dram_reg,
                device_register: obs.dev_reg,
                size_register: obs.size_reg,
                size_is_end: obs.size_is_end,
                chunked: false,
                nested_dma_call_pc: obs.call_pc,
                callers: Vec::new(),
                relies_on_thread_global_trust: false,
                required_zero_arg,
                required_align_mask,
            });
        }
        match classify_control(word) {
            ControlOp::Plain => {
                step_s(
                    word,
                    &mut regs,
                    &mut stack,
                    &mut frame_escaped,
                    &mut unsafe_store,
                );
                if unsafe_store {
                    return None;
                }
                i += 1;
            }
            ControlOp::Jal { .. } => {
                let delay = *window.get(i + 1)?;
                if !is_valid_delay_slot(delay) {
                    return None;
                }
                let target = direct_jal_target(word, VirtualAddress::new(pc))?;
                step_s(
                    delay,
                    &mut regs,
                    &mut stack,
                    &mut frame_escaped,
                    &mut unsafe_store,
                );
                if unsafe_store {
                    return None;
                }
                if target == os_pi_start_dma {
                    if dma_obs.is_some() {
                        return None;
                    }
                    if regs[6] != SVal::Const(0) {
                        return None;
                    }
                    let SVal::Arg(dev_reg) = regs[7] else {
                        return None;
                    };
                    let SVal::Stack(sp) = regs[29] else {
                        return None;
                    };
                    let SVal::Arg(dram_reg) = stack.get(&sp.checked_add(0x10)?).copied()? else {
                        return None;
                    };
                    let (size_reg, size_is_end) = match stack.get(&sp.checked_add(0x14)?).copied()?
                    {
                        SVal::Arg(sz) => (sz, false),
                        SVal::EndMinusStart { start, end } if start == dev_reg => (end, true),
                        _ => return None,
                    };
                    if dev_reg == dram_reg || dev_reg == size_reg || dram_reg == size_reg {
                        return None;
                    }
                    dma_obs = Some(DmaObs {
                        call_pc: pc,
                        dev_reg,
                        dram_reg,
                        size_reg,
                        size_is_end,
                    });
                } else if target == os_recv_mesg && dma_obs.is_some() && !saw_recv {
                    if regs[6] != SVal::Const(1) {
                        return None;
                    }
                    saw_recv = true;
                } else {
                    let helper_idx = target_word_index(target, image_va_start, words.len())?;
                    let helper_slice = words.get(helper_idx..)?;
                    let ok_helper =
                        crate::pi_dma::epi_wrappers::is_cache_maintenance_leaf(helper_slice)
                            || (dma_obs.is_some() && saw_recv && is_zero_fill_leaf(helper_slice));
                    if !ok_helper {
                        return None;
                    }
                }
                for r in 1..32u8 {
                    if !is_callee_saved_gpr(r) {
                        regs[r as usize] = SVal::Unknown;
                    }
                }
                if frame_escaped {
                    stack.clear();
                } else if let SVal::Stack(sp) = regs[29] {
                    let arg_area = if target == os_pi_start_dma { 0x1c } else { 0x10 };
                    if let Some(floor) = sp.checked_add(arg_area) {
                        stack.retain(|&slot, _| slot >= floor);
                    } else {
                        stack.clear();
                    }
                } else {
                    stack.clear();
                }
                i += 2;
            }
            ControlOp::J { target } => {
                let delay = *window.get(i + 1)?;
                if !is_valid_delay_slot(delay) {
                    return None;
                }
                let target_va = (pc.wrapping_add(4) & 0xf000_0000) | (target << 2);
                let target_idx = target_word_index(target_va, entry_va, window.len())?;
                if target_idx <= i + 1 {
                    return None;
                }
                step_s(
                    delay,
                    &mut regs,
                    &mut stack,
                    &mut frame_escaped,
                    &mut unsafe_store,
                );
                if unsafe_store {
                    return None;
                }
                i = target_idx;
            }
            ControlOp::UnconditionalBranch { target } => {
                let delay = *window.get(i + 1)?;
                if !is_valid_delay_slot(delay) {
                    return None;
                }
                let target_va = pc.wrapping_add(4).wrapping_add(target.wrapping_mul(4));
                let target_idx = target_word_index(target_va, entry_va, window.len())?;
                if target_idx <= i + 1 {
                    return None;
                }
                step_s(
                    delay,
                    &mut regs,
                    &mut stack,
                    &mut frame_escaped,
                    &mut unsafe_store,
                );
                if unsafe_store {
                    return None;
                }
                i = target_idx;
            }
            ControlOp::Branch { target, link: false } => {
                let delay = *window.get(i + 1)?;
                if !is_valid_delay_slot(delay) {
                    return None;
                }
                let target_va = pc.wrapping_add(4).wrapping_add(target.wrapping_mul(4));
                let target_idx = target_word_index(target_va, entry_va, window.len())?;
                if target_idx <= i + 1 {
                    return None;
                }
                let op = word >> 26;
                let rs = ((word >> 21) & 0x1f) as usize;
                let rt = ((word >> 16) & 0x1f) as usize;
                let tested_zero_reg = if rt == 0 && rs != 0 {
                    Some(rs)
                } else if rs == 0 && rt != 0 {
                    Some(rt)
                } else {
                    None
                };

                // Guard 1: Pre-DMA alignment assert (`beq $align_test, $0, ok`
                // where the fallthrough calls a pure non-returning infinite hang).
                if dma_obs.is_none() && op == 0x04 {
                    if let Some(tr) = tested_zero_reg {
                        if let SVal::AlignTest { arg, mask } = regs[tr] {
                            let mut found_hang = false;
                            let mut k = i + 2;
                            while k < target_idx {
                                let w = window[k];
                                let kpc = entry_va.wrapping_add((k as u32).wrapping_mul(4));
                                match classify_control(w) {
                                    ControlOp::Plain => {
                                        let wop = w >> 26;
                                        if matches!(
                                            wop,
                                            0x28..=0x2e | 0x38..=0x3f
                                        ) {
                                            break;
                                        }
                                        k += 1;
                                    }
                                    ControlOp::Jal { .. } => {
                                        let Some(t) = direct_jal_target(w, VirtualAddress::new(kpc))
                                        else {
                                            break;
                                        };
                                        if k + 1 < target_idx
                                            && is_valid_delay_slot(window[k + 1])
                                            && is_infinite_hang_target(words, image_va_start, t)
                                        {
                                            found_hang = true;
                                        }
                                        break;
                                    }
                                    _ => break,
                                }
                            }
                            if found_hang {
                                align_checks.push((arg, mask));
                                step_s(
                                    delay,
                                    &mut regs,
                                    &mut stack,
                                    &mut frame_escaped,
                                    &mut unsafe_store,
                                );
                                if unsafe_store {
                                    return None;
                                }
                                i = target_idx;
                                continue;
                            }
                        }
                    }
                }

                // Guard 2: Post-DMA caller-zero blocking `osRecvMesg` guard
                // (`bne $flag_arg, $0, noblock_path` -> require caller flag == 0).
                if dma_obs.is_some() && !saw_recv && op == 0x05 {
                    if let Some(tr) = tested_zero_reg {
                        if let SVal::Arg(flag_arg) = regs[tr] {
                            if required_zero_arg.is_none() || required_zero_arg == Some(flag_arg) {
                                required_zero_arg = Some(flag_arg);
                                step_s(
                                    delay,
                                    &mut regs,
                                    &mut stack,
                                    &mut frame_escaped,
                                    &mut unsafe_store,
                                );
                                if unsafe_store {
                                    return None;
                                }
                                i += 2;
                                continue;
                            }
                        }
                    }
                }

                // Guard 3: Post-DMA, post-osRecvMesg inline `.bss` zero-fill tail
                // (`beq $cmp, $0, epilogue` skipping a pure `$zero`-store loop
                // whose cursor starts at `dram + size` and advances positively).
                if let (Some(obs), true, 0x04) = (dma_obs, saw_recv, op) {
                    let expected_end = if obs.size_is_end {
                        SVal::DramEnd {
                            start: Some(obs.dev_reg),
                            end_or_size: obs.size_reg,
                            dram: obs.dram_reg,
                        }
                    } else {
                        SVal::DramEnd {
                            start: None,
                            end_or_size: obs.size_reg,
                            dram: obs.dram_reg,
                        }
                    };
                    let cursor_reg = (1..32u8)
                        .find(|&r| !is_callee_saved_gpr(r) && regs[r as usize] == expected_end);
                    if let Some(cur_r) = cursor_reg {
                        let allowed_dst = |r: u8| matches!(r, 0..=15 | 24..=25);
                        let mut saw_zero_store = false;
                        let mut saw_backedge = false;
                        let mut stride = 0i32;
                        let mut ok_loop = true;
                        for k in (i + 1)..target_idx {
                            let w = window[k];
                            if w == 0 {
                                continue;
                            }
                            let wop = w >> 26;
                            let wrs = ((w >> 21) & 0x1f) as u8;
                            let wrt = ((w >> 16) & 0x1f) as u8;
                            let wrd = ((w >> 11) & 0x1f) as u8;
                            let wimm = i32::from((w & 0xffff) as i16);
                            match classify_control(w) {
                                ControlOp::Plain => match wop {
                                    0x00 => {
                                        let funct = w & 0x3f;
                                        if !allowed_dst(wrd)
                                            || wrd == cur_r
                                            || !matches!(
                                                funct,
                                                0x00 | 0x02
                                                    | 0x03
                                                    | 0x20..=0x27
                                                    | 0x2a
                                                    | 0x2b
                                            )
                                        {
                                            ok_loop = false;
                                            break;
                                        }
                                    }
                                    0x08 | 0x09 => {
                                        if !allowed_dst(wrt) {
                                            ok_loop = false;
                                            break;
                                        }
                                        if wrt == cur_r {
                                            if wrs == cur_r
                                                && matches!(wimm, 1 | 2 | 4 | 8)
                                                && (stride == 0 || stride == wimm)
                                            {
                                                stride = wimm;
                                            } else {
                                                ok_loop = false;
                                                break;
                                            }
                                        }
                                    }
                                    0x0a..=0x0f => {
                                        if !allowed_dst(wrt) || wrt == cur_r {
                                            ok_loop = false;
                                            break;
                                        }
                                    }
                                    0x28 | 0x29 | 0x2b | 0x3f => {
                                        let min_off = if stride > 0 { -stride } else { 0 };
                                        if wrt == 0 && wrs == cur_r && wimm >= min_off && wimm <= 8
                                        {
                                            saw_zero_store = true;
                                        } else {
                                            ok_loop = false;
                                            break;
                                        }
                                    }
                                    _ => {
                                        ok_loop = false;
                                        break;
                                    }
                                },
                                ControlOp::Branch { target: bt, link: false }
                                    if !saw_backedge =>
                                {
                                    let kpc = entry_va.wrapping_add((k as u32).wrapping_mul(4));
                                    let bt_va =
                                        kpc.wrapping_add(4).wrapping_add(bt.wrapping_mul(4));
                                    let Some(bt_idx) =
                                        target_word_index(bt_va, entry_va, window.len())
                                    else {
                                        ok_loop = false;
                                        break;
                                    };
                                    if bt_idx > i && bt_idx <= k && k + 2 == target_idx {
                                        saw_backedge = true;
                                    } else {
                                        ok_loop = false;
                                        break;
                                    }
                                }
                                _ => {
                                    ok_loop = false;
                                    break;
                                }
                            }
                        }
                        if ok_loop && saw_zero_store && saw_backedge && stride > 0 {
                            saw_bss_tail = true;
                            for r in 1..32u8 {
                                if !is_callee_saved_gpr(r) {
                                    regs[r as usize] = SVal::Unknown;
                                }
                            }
                            i = target_idx;
                            continue;
                        }
                    }
                }
                return None;
            }
            _ => return None,
        }
    }
    None
}

/// Verify a single-loop chunked `osPiStartDma(..., OS_READ)` wrapper (both
/// min-clamp single-loop wrappers and two-phase fixed-chunk + remainder wrappers,
/// supporting both `$s`-register and IDO `-O0` stack-spilled cursors) with the
/// same R3-hardened inductive backedge proof discipline as
/// `epi_wrappers::verify_chunked_epi_level1_wrapper`.
fn verify_chunked_pi_wrapper(
    words: &[u32],
    image_va_start: u32,
    window: &[u32],
    entry_va: u32,
    os_pi_start_dma: u32,
    context: DmaWrapperContext,
) -> Option<PiStartDmaWrapper> {
    verify_chunked_pi_min_clamp_loop(
        words,
        image_va_start,
        window,
        entry_va,
        os_pi_start_dma,
        context,
    )
    .or_else(|| {
        verify_chunked_pi_fixed_plus_rem_loop(
            words,
            image_va_start,
            window,
            entry_va,
            os_pi_start_dma,
            context,
        )
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CVal {
    Unknown,
    Const(u32),
    Stack(i32),
    Arg(u8),
    /// Masked single-argument flag (`andi $r, $arg, mask`) for pre-loop zero guard.
    FlagArg(u8),
    /// Alignment check (`andi $r, $arg, mask`) for pre-loop aligned fast path.
    AlignTest { arg: u8, mask: u32 },
    /// Word loaded directly from a constant KSEG0 RDRAM global address
    /// (`0x8000_0000..0x8080_0000`), independent of wrapper arguments, used
    /// strictly for pre-loop non-returning error-latch hang guards.
    GlobalFlag,
    /// `rem < bound` boolean from `slti`/`sltiu`/`sltu`. `reduced` records
    /// whether the compared operand was already `ReducedRem` (required at
    /// loop backedges so a pre-decrement compare cannot satisfy the next iter).
    LtCapPlusOne {
        size_reg: u8,
        cap: u32,
        bound: u32,
        reduced: bool,
    },
    /// Verified `min(rem, cap)` chunk size.
    Chunk { size_reg: u8, cap: u32 },
    /// Cursor (`dev` or `dram`) advanced once by `chunk` (or fixed `cap`).
    AdvancedCursor { base_reg: u8, cap: u32 },
    /// Remainder reduced once by `chunk` (or fixed `cap`).
    ReducedRem { size_reg: u8, cap: u32 },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Holder {
    Reg(u8),
    Stack(i32),
}

fn read_holder(regs: &[CVal; 32], stack: &BTreeMap<i32, CVal>, h: Holder) -> CVal {
    match h {
        Holder::Reg(r) => regs[r as usize],
        Holder::Stack(slot) => stack.get(&slot).copied().unwrap_or(CVal::Unknown),
    }
}

/// Step one plain instruction for chunked `osPiStartDma` verification.
/// Returns `false` (fail-closed) on any disallowed PI MMIO store or unknown-base
/// memory store. Outside Phase 1, `non_stack_store_seen` is pinned `true` so
/// `CVal::GlobalFlag` is never minted past the prologue.
fn step_chunked_pi_word(
    word: u32,
    regs: &mut [CVal; 32],
    stack: &mut BTreeMap<i32, CVal>,
    allow_fixed_cap_step: Option<u32>,
    allow_sp_escape: bool,
    sp_escaped: &mut bool,
) -> bool {
    let mut non_stack_store_seen = true;
    step_chunked_pi_word_with_store_latch(
        word,
        regs,
        stack,
        allow_fixed_cap_step,
        allow_sp_escape,
        sp_escaped,
        &mut non_stack_store_seen,
    )
}

fn step_chunked_pi_word_with_store_latch(
    word: u32,
    regs: &mut [CVal; 32],
    stack: &mut BTreeMap<i32, CVal>,
    allow_fixed_cap_step: Option<u32>,
    allow_sp_escape: bool,
    sp_escaped: &mut bool,
    non_stack_store_seen: &mut bool,
) -> bool {
    if word == 0 {
        return true;
    }
    let op = word >> 26;
    let rs = ((word >> 21) & 0x1f) as usize;
    let rt = ((word >> 16) & 0x1f) as usize;
    let rd = ((word >> 11) & 0x1f) as usize;
    let imm = i32::from((word & 0xffff) as i16);
    let uimm = word & 0xffff;

    match op {
        0x0f => {
            if rt != 0 {
                regs[rt] = CVal::Const(uimm << 16);
            }
        }
        0x08 | 0x09 => {
            if rt != 0 {
                if rs == 29 && rt != 29 && !allow_sp_escape {
                    *sp_escaped = true;
                }
                regs[rt] = match regs[rs] {
                    CVal::Const(c) => CVal::Const(c.wrapping_add(imm as u32)),
                    CVal::Stack(sp) => sp.checked_add(imm).map_or(CVal::Unknown, CVal::Stack),
                    other if imm == 0 => other,
                    _ => CVal::Unknown,
                };
            }
        }
        0x0a | 0x0b => {
            // `slti` / `sltiu`
            if rt != 0 {
                regs[rt] = if imm > 0 {
                    let bound = imm as u32;
                    let reduced = matches!(regs[rs], CVal::ReducedRem { .. });
                    match regs[rs] {
                        CVal::Arg(size_reg) | CVal::ReducedRem { size_reg, .. }
                            if bound > 1
                                && bound - 1 <= MAX_CHUNK_CAP_BYTES
                                && (bound - 1).is_multiple_of(4) =>
                        {
                            CVal::LtCapPlusOne {
                                size_reg,
                                cap: bound - 1,
                                bound,
                                reduced,
                            }
                        }
                        _ => CVal::Unknown,
                    }
                } else {
                    CVal::Unknown
                };
            }
        }
        0x0c => {
            // `andi`
            if rt != 0 {
                regs[rt] = match regs[rs] {
                    CVal::Arg(arg) if matches!(uimm, 1 | 3 | 7 | 15) => {
                        CVal::AlignTest { arg, mask: uimm }
                    }
                    CVal::Arg(arg) if uimm != 0 => CVal::FlagArg(arg),
                    CVal::Const(c) => CVal::Const(c & uimm),
                    _ => CVal::Unknown,
                };
            }
        }
        0x0d => {
            if rt != 0 {
                regs[rt] = match regs[rs] {
                    CVal::Const(c) => CVal::Const(c | uimm),
                    other if uimm == 0 => other,
                    _ => CVal::Unknown,
                };
            }
        }
        0x00 if matches!(word & 0x7ff, 0x21 | 0x25 | 0x2d) => {
            if rd != 0 {
                if (rs == 29 || rt == 29) && rd != 29 && !allow_sp_escape {
                    *sp_escaped = true;
                }
                let a = regs[rs];
                let b = regs[rt];
                regs[rd] = if rt == 0 {
                    a
                } else if rs == 0 {
                    b
                } else if (word & 0x3f) == 0x21 {
                    match (a, b) {
                        (CVal::Const(x), CVal::Const(y)) => CVal::Const(x.wrapping_add(y)),
                        (CVal::Arg(base_reg), CVal::Chunk { cap, .. })
                        | (CVal::Chunk { cap, .. }, CVal::Arg(base_reg)) => {
                            CVal::AdvancedCursor { base_reg, cap }
                        }
                        (CVal::Arg(base_reg), CVal::Const(c))
                        | (CVal::Const(c), CVal::Arg(base_reg))
                            if allow_fixed_cap_step == Some(c) =>
                        {
                            CVal::AdvancedCursor { base_reg, cap: c }
                        }
                        (CVal::Arg(size_reg), CVal::Const(neg))
                        | (CVal::Const(neg), CVal::Arg(size_reg))
                            if allow_fixed_cap_step.is_some_and(|c| neg == c.wrapping_neg()) =>
                        {
                            CVal::ReducedRem {
                                size_reg,
                                cap: allow_fixed_cap_step.unwrap(),
                            }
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
            if rd != 0 {
                regs[rd] = match (regs[rs], regs[rt]) {
                    (CVal::Arg(size_reg), CVal::Chunk { size_reg: c_sz, cap })
                        if size_reg == c_sz =>
                    {
                        CVal::ReducedRem { size_reg, cap }
                    }
                    (CVal::Arg(size_reg), CVal::Const(c)) if allow_fixed_cap_step == Some(c) => {
                        CVal::ReducedRem { size_reg, cap: c }
                    }
                    _ => CVal::Unknown,
                };
            }
        }
        0x00 if (word & 0x7ff) == 0x2b => {
            // `sltu`
            let reduced = matches!(regs[rs], CVal::ReducedRem { .. });
            if rd != 0 {
                regs[rd] = match (regs[rs], regs[rt]) {
                    (CVal::Arg(size_reg) | CVal::ReducedRem { size_reg, .. }, CVal::Const(bound)) => {
                        if bound > 1
                            && bound - 1 <= MAX_CHUNK_CAP_BYTES
                            && (bound - 1).is_multiple_of(4)
                        {
                            CVal::LtCapPlusOne {
                                size_reg,
                                cap: bound - 1,
                                bound,
                                reduced,
                            }
                        } else if bound > 0
                            && bound <= MAX_CHUNK_CAP_BYTES
                            && bound.is_multiple_of(4)
                        {
                            CVal::LtCapPlusOne {
                                size_reg,
                                cap: bound,
                                bound,
                                reduced,
                            }
                        } else {
                            CVal::Unknown
                        }
                    }
                    _ => CVal::Unknown,
                };
            }
        }
        0x23 => {
            if rt != 0 {
                regs[rt] = match regs[rs] {
                    CVal::Stack(sp) => sp
                        .checked_add(imm)
                        .and_then(|slot| stack.get(&slot).copied())
                        .unwrap_or(CVal::Unknown),
                    CVal::Const(base) => {
                        let addr = base.wrapping_add(imm as u32);
                        if !*non_stack_store_seen && (0x8000_0000..0x8080_0000).contains(&addr) {
                            CVal::GlobalFlag
                        } else {
                            CVal::Unknown
                        }
                    }
                    _ => CVal::Unknown,
                };
            }
        }
        0x2b => {
            if rt == 29 || (!allow_sp_escape && matches!(regs[rt], CVal::Stack(_))) {
                *sp_escaped = true;
            }
            match regs[rs] {
                CVal::Stack(sp) => {
                    let Some(slot) = sp.checked_add(imm) else {
                        return false;
                    };
                    if slot % 4 != 0 {
                        return false;
                    }
                    stack.insert(slot, regs[rt]);
                }
                CVal::Const(base) => {
                    *non_stack_store_seen = true;
                    let addr = base.wrapping_add(imm as u32);
                    if rt == 29 || matches!(regs[rt], CVal::Stack(_)) {
                        return false;
                    }
                    if is_pi_mmio_addr(addr)
                        && !(is_pi_status_addr(addr) && regs[rt] == CVal::Const(2))
                    {
                        return false;
                    }
                }
                _ => {
                    *non_stack_store_seen = true;
                    return false;
                }
            }
        }
        0x28 | 0x29 | 0x2a | 0x2c | 0x2d | 0x2e | 0x38..=0x3f => {
            match regs[rs] {
                CVal::Stack(sp) => {
                    let Some(slot) = sp.checked_add(imm) else {
                        return false;
                    };
                    stack.retain(|&s, _| s + 4 <= (slot & !7) || s >= (slot & !7) + 8);
                }
                CVal::Const(base) => {
                    *non_stack_store_seen = true;
                    let addr = base.wrapping_add(imm as u32);
                    if is_pi_mmio_addr(addr) {
                        return false;
                    }
                }
                _ => {
                    *non_stack_store_seen = true;
                    return false;
                }
            }
            if let Some(dst) = crate::pi_dma::epi_wrappers::written_gpr_pub(word) {
                regs[dst as usize] = CVal::Unknown;
            }
        }
        0x2f => {
            *non_stack_store_seen = true;
        }
        _ => {
            if let Some(dst) = crate::pi_dma::epi_wrappers::written_gpr_pub(word) {
                regs[dst as usize] = CVal::Unknown;
            }
        }
    }
    regs[0] = CVal::Const(0);
    true
}

/// Check if `[start..end)` is a pure read-only global spin-wait block ending at
/// `branch_idx` (`lui/addiu/lw` only, writing only temporaries, zero stores/calls).
fn is_readonly_spin_wait_body(window: &[u32], start: usize, branch_idx: usize) -> bool {
    if start >= branch_idx || branch_idx - start > 4 {
        return false;
    }
    for &w in &window[start..branch_idx] {
        if w == 0 {
            continue;
        }
        if !matches!(classify_control(w), ControlOp::Plain) {
            return false;
        }
        let op = w >> 26;
        let rt = ((w >> 16) & 0x1f) as u8;
        if !matches!(op, 0x0f | 0x09 | 0x23) || is_callee_saved_gpr(rt) {
            return false;
        }
    }
    true
}

/// Check if `[start..end)` is an inescapable non-returning hang region (no
/// `jr $ra`, no branch/jump escaping outside `[start..end)`, ending in a
/// self-loop `j`/`b` inside `[start..end)` or a `jal` to `is_infinite_hang_target`).
fn is_nonreturning_hang_region(
    words: &[u32],
    image_va_start: u32,
    window: &[u32],
    entry_va: u32,
    start: usize,
    end: usize,
) -> bool {
    if start >= end || end > window.len() {
        return false;
    }
    let mut k = start;
    while k < end {
        let w = window[k];
        let pc = entry_va.wrapping_add((k as u32).wrapping_mul(4));
        match classify_control(w) {
            ControlOp::Plain => {
                k += 1;
            }
            ControlOp::Jal { .. } => {
                let Some(t) = direct_jal_target(w, VirtualAddress::new(pc)) else {
                    return false;
                };
                if k + 1 >= end || !is_valid_delay_slot(window[k + 1]) {
                    return false;
                }
                if is_infinite_hang_target(words, image_va_start, t) {
                    return true;
                }
                k += 2;
            }
            ControlOp::J { target } => {
                if k + 1 >= end || !is_valid_delay_slot(window[k + 1]) {
                    return false;
                }
                let dest_va = (pc.wrapping_add(4) & 0xf000_0000) | (target << 2);
                let Some(dest_idx) = target_word_index(dest_va, entry_va, window.len()) else {
                    return false;
                };
                return dest_idx >= start && dest_idx <= k && k + 2 == end;
            }
            ControlOp::UnconditionalBranch { target } => {
                if k + 1 >= end || !is_valid_delay_slot(window[k + 1]) {
                    return false;
                }
                let dest_va = pc.wrapping_add(4).wrapping_add(target.wrapping_mul(4));
                let Some(dest_idx) = target_word_index(dest_va, entry_va, window.len()) else {
                    return false;
                };
                return dest_idx >= start && dest_idx <= k && k + 2 == end;
            }
            _ => return false,
        }
    }
    false
}

fn verify_chunked_pi_min_clamp_loop(
    words: &[u32],
    image_va_start: u32,
    window: &[u32],
    entry_va: u32,
    os_pi_start_dma: u32,
    context: DmaWrapperContext,
) -> Option<PiStartDmaWrapper> {
    let os_recv_mesg = context.os_recv_mesg?.get();

    let mut regs = [CVal::Unknown; 32];
    regs[0] = CVal::Const(0);
    for r in 4..=7u8 {
        regs[r as usize] = CVal::Arg(r);
    }
    regs[29] = CVal::Stack(0);
    let mut stack = BTreeMap::<i32, CVal>::new();
    let mut sp_escaped = false;
    let mut non_stack_store_seen = false;
    let mut required_zero_arg: Option<u8> = None;
    let mut align_checks: Vec<(u8, u32)> = Vec::new();

    // Phase 1: walk prologue until the loop's zero-length guard
    // `beq $rem, $zero, exit_idx` (permitting pre-loop cache/save leaves,
    // read-only spin-waits, non-returning hang guards, alignment fast-path
    // guards, and caller-zero flag skip guards).
    let mut i = 0usize;
    let mut exit_idx: Option<usize> = None;
    let mut size_arg_reg: Option<u8> = None;
    let mut rem_holder: Option<Holder> = None;
    let mut entry_slti_reg: Option<u8> = None;
    let mut entry_delay_word: u32 = 0;
    let mut early_zero_args: Vec<u8> = Vec::new();

    while i < window.len() {
        let word = window[i];
        let pc = entry_va.wrapping_add((i as u32).wrapping_mul(4));
        match classify_control(word) {
            ControlOp::Plain => {
                if !step_chunked_pi_word_with_store_latch(
                    word,
                    &mut regs,
                    &mut stack,
                    None,
                    true,
                    &mut sp_escaped,
                    &mut non_stack_store_seen,
                ) {
                    return None;
                }
                i += 1;
            }
            ControlOp::Jal { .. } => {
                let delay = *window.get(i + 1)?;
                if !is_valid_delay_slot(delay) {
                    return None;
                }
                let target = direct_jal_target(word, VirtualAddress::new(pc))?;
                if !step_chunked_pi_word_with_store_latch(
                    delay,
                    &mut regs,
                    &mut stack,
                    None,
                    true,
                    &mut sp_escaped,
                    &mut non_stack_store_seen,
                ) {
                    return None;
                }
                non_stack_store_seen = true;
                let helper_idx = target_word_index(target, image_va_start, words.len())?;
                let helper_slice = words.get(helper_idx..)?;
                if crate::pi_dma::epi_wrappers::is_cache_maintenance_leaf(helper_slice) {
                    // Preserves stack slots above caller arg area.
                    if let CVal::Stack(sp) = regs[29] {
                        let floor = sp.checked_add(0x10)?;
                        stack.retain(|&slot, _| slot >= floor);
                    } else {
                        stack.clear();
                    }
                } else if let Some(save_len) = is_stack_reg_save_leaf(helper_slice) {
                    let CVal::Stack(buf_off) = regs[4] else {
                        return None;
                    };
                    let buf_end = buf_off.checked_add(save_len)?;
                    stack.retain(|&slot, _| slot + 4 <= buf_off || slot >= buf_end);
                } else {
                    return None;
                }
                for r in 1..32u8 {
                    if !is_callee_saved_gpr(r) {
                        regs[r as usize] = CVal::Unknown;
                    }
                }
                i += 2;
            }
            ControlOp::Branch { target, link: false }
            | ControlOp::BranchLikely { target, link: false } => {
                let likely = matches!(classify_control(word), ControlOp::BranchLikely { .. });
                let delay = *window.get(i + 1)?;
                if !is_valid_delay_slot(delay) {
                    return None;
                }
                let target_va = pc.wrapping_add(4).wrapping_add(target.wrapping_mul(4));
                let target_idx = target_word_index(target_va, entry_va, window.len())?;
                let op = word >> 26;
                let rs = ((word >> 21) & 0x1f) as usize;
                let rt = ((word >> 16) & 0x1f) as usize;

                // Pre-loop read-only global spin-wait (`beq`/`bne` back <= 3 words).
                if !likely && target_idx < i && is_readonly_spin_wait_body(window, target_idx, i) {
                    if !step_chunked_pi_word_with_store_latch(
                        delay,
                        &mut regs,
                        &mut stack,
                        None,
                        true,
                        &mut sp_escaped,
                        &mut non_stack_store_seen,
                    ) {
                        return None;
                    }
                    i += 2;
                    continue;
                }

                if target_idx <= i + 1 {
                    return None;
                }
                let tested_zero = if rt == 0 && rs != 0 {
                    Some(rs as u8)
                } else if rs == 0 && rt != 0 {
                    Some(rt as u8)
                } else {
                    None
                };

                // Alignment fast-path guard (`bne`/`bnel $align_test, $0, slow_path`).
                if matches!(op, 0x05 | 0x15) {
                    if let Some(tr) = tested_zero {
                        if let CVal::AlignTest { arg, mask } = regs[tr as usize] {
                            align_checks.push((arg, mask));
                            if !likely
                                && !step_chunked_pi_word_with_store_latch(
                                    delay,
                                    &mut regs,
                                    &mut stack,
                                    None,
                                    true,
                                    &mut sp_escaped,
                                    &mut non_stack_store_seen,
                                )
                            {
                                return None;
                            }
                            i += 2;
                            continue;
                        }
                    }
                }

                if likely {
                    return None;
                }

                // Pre-loop non-returning hang guard (`beq`/`bne` skipping hang region).
                if matches!(op, 0x04 | 0x05)
                    && is_nonreturning_hang_region(
                        words,
                        image_va_start,
                        window,
                        entry_va,
                        i + 2,
                        target_idx,
                    )
                {
                    if let Some(tr) = tested_zero {
                        match (op, regs[tr as usize]) {
                            (0x04, CVal::AlignTest { arg, mask }) => {
                                align_checks.push((arg, mask));
                            }
                            (0x04, CVal::Arg(a) | CVal::FlagArg(a))
                                if required_zero_arg.is_none_or(|z| z == a) =>
                            {
                                required_zero_arg = Some(a);
                            }
                            (0x04 | 0x05, CVal::GlobalFlag) => {}
                            _ => return None,
                        }
                    } else {
                        return None;
                    }
                    if !step_chunked_pi_word_with_store_latch(
                        delay,
                        &mut regs,
                        &mut stack,
                        None,
                        true,
                        &mut sp_escaped,
                        &mut non_stack_store_seen,
                    ) {
                        return None;
                    }
                    i = target_idx;
                    continue;
                }

                // Pre-loop caller-zero flag skip guard (`beq $flag, $0, skip_target`).
                if op == 0x04 {
                    if let Some(tr) = tested_zero {
                        let flag_arg = match regs[tr as usize] {
                            CVal::FlagArg(a) => Some(a),
                            _ => None,
                        };
                        if let Some(a) = flag_arg {
                            if required_zero_arg.is_none() || required_zero_arg == Some(a) {
                                required_zero_arg = Some(a);
                                if !step_chunked_pi_word_with_store_latch(
                                    delay,
                                    &mut regs,
                                    &mut stack,
                                    None,
                                    true,
                                    &mut sp_escaped,
                                    &mut non_stack_store_seen,
                                ) {
                                    return None;
                                }
                                i = target_idx;
                                continue;
                            }
                        }
                    }
                }

                // Zero-length guard (`beq $rem, $zero, exit_idx`).
                if op == 0x04 {
                    if let Some(tr) = tested_zero {
                        if let CVal::Arg(sz_arg) = regs[tr as usize] {
                            // If this is an early zero-length exit guard followed
                            // later (strictly before the first `jal os_pi_start_dma`)
                            // by another `beq $rem, $zero, exit_idx` targeting the
                            // same epilogue, step delay slot and continue Phase 1.
                            let first_dma_idx = window
                                .iter()
                                .enumerate()
                                .position(|(k, &kw)| {
                                    let kpc = entry_va.wrapping_add((k as u32).wrapping_mul(4));
                                    direct_jal_target(kw, VirtualAddress::new(kpc))
                                        == Some(os_pi_start_dma)
                                })
                                .unwrap_or(window.len());
                            let scan_end = target_idx.min(first_dma_idx);
                            let has_later_zero_guard = (i + 2..scan_end).any(|k| {
                                let kw = window[k];
                                if (kw >> 26) != 0x04 {
                                    return false;
                                }
                                let disp = i32::from((kw & 0xffff) as i16);
                                (k as isize + 1 + disp as isize) == target_idx as isize
                            });
                            if has_later_zero_guard {
                                early_zero_args.push(sz_arg);
                                if !step_chunked_pi_word_with_store_latch(
                                    delay,
                                    &mut regs,
                                    &mut stack,
                                    None,
                                    true,
                                    &mut sp_escaped,
                                    &mut non_stack_store_seen,
                                ) {
                                    return None;
                                }
                                i += 2;
                                continue;
                            }

                            // Determine whether `rem` lives in a callee-saved register
                            // or in a unique stack-spilled slot above `$sp + 0x1c`.
                            let holder = if is_callee_saved_gpr(tr) {
                                Holder::Reg(tr)
                            } else {
                                let CVal::Stack(sp) = regs[29] else {
                                    return None;
                                };
                                let min_slot = sp.checked_add(0x1c)?;
                                let mut slots = stack.iter().filter_map(|(&slot, &v)| {
                                    (slot >= min_slot && v == CVal::Arg(sz_arg)).then_some(slot)
                                });
                                let only = slots.next()?;
                                if slots.next().is_some() {
                                    return None;
                                }
                                Holder::Stack(only)
                            };

                            if !step_chunked_pi_word_with_store_latch(
                                delay,
                                &mut regs,
                                &mut stack,
                                None,
                                true,
                                &mut sp_escaped,
                                &mut non_stack_store_seen,
                            ) {
                                return None;
                            }
                            if matches!(delay >> 26, 0x0a | 0x0b) {
                                let dst = ((delay >> 16) & 0x1f) as u8;
                                if dst != 0
                                    && matches!(
                                        regs[dst as usize],
                                        CVal::LtCapPlusOne { size_reg, .. } if size_reg == sz_arg
                                    )
                                {
                                    entry_slti_reg = Some(dst);
                                }
                            }
                            entry_delay_word = delay;
                            size_arg_reg = Some(sz_arg);
                            rem_holder = Some(holder);
                            exit_idx = Some(target_idx);
                            i += 2;
                            break;
                        }
                    }
                }
                return None;
            }
            _ => return None,
        }
    }

    let (exit_idx, size_arg_reg, rem_holder) = (exit_idx?, size_arg_reg?, rem_holder?);
    if early_zero_args.iter().any(|&a| a != size_arg_reg) {
        return None;
    }
    let stack_spilled = matches!(rem_holder, Holder::Stack(_));

    // Step any hoisted loop-invariant constant setup (`lui`/`addiu`/`ori` into
    // callee-saved registers like `&mq`, or a preceding `lui` into a temporary
    // register that feeds it) situated between the zero-length guard and the
    // actual `loop_head` clamp.
    while i < exit_idx {
        let w = window[i];
        let wop = w >> 26;
        let wrt = ((w >> 16) & 0x1f) as u8;
        let is_hoisted_cs = matches!(wop, 0x0f | 0x09 | 0x0d)
            && is_callee_saved_gpr(wrt)
            && wrt != 29
            && !matches!(regs[wrt as usize], CVal::Arg(_))
            && entry_slti_reg != Some(wrt);
        let is_hoisted_tmp_lui =
            wop == 0x0f && !is_callee_saved_gpr(wrt) && wrt != 0 && entry_slti_reg != Some(wrt);
        if matches!(classify_control(w), ControlOp::Plain) && (is_hoisted_cs || is_hoisted_tmp_lui)
        {
            if !step_chunked_pi_word(w, &mut regs, &mut stack, None, true, &mut sp_escaped) {
                return None;
            }
            i += 1;
        } else {
            break;
        }
    }
    let loop_head = i;

    // Invariant #1: Clear caller-saved registers at `loop_head` (preserving ONLY
    // a live `entry_slti_reg` from the entry delay slot), clear non-cursor stack
    // slots in `$s`-reg mode, and snapshot `loop_regs`/`loop_sp`/`loop_stack`.
    for r in 1..32u8 {
        if !is_callee_saved_gpr(r) && entry_slti_reg != Some(r) {
            regs[r as usize] = CVal::Unknown;
        }
    }
    let CVal::Stack(loop_sp_val) = regs[29] else {
        return None;
    };
    let min_preserved_slot = loop_sp_val.checked_add(0x1c)?;
    if stack_spilled {
        stack.retain(|&slot, _| slot >= min_preserved_slot);
    } else {
        stack.clear();
    }
    let loop_sp = regs[29];
    let loop_regs = regs;
    let loop_stack = stack.clone();
    sp_escaped = false;

    // Phase 2 (Invariant #2): Clamp `chunk = min(rem, cap)` at `loop_head`.
    // Allow optional `lw`/`move` loading `rem` from its stack slot followed by
    // `slti`/`sltiu $cmp, $rem, cap+1` inside `loop_head` (writing `cmp_reg`),
    // OR `slti`/`sltiu` in BOTH entry delay slot AND backedge delay slot.
    let mut header_cmp_dst: Option<u8> = None;
    let mut header_steps = 0usize;
    while i < exit_idx && header_steps < 4 {
        let w = window[i];
        if !matches!(classify_control(w), ControlOp::Plain) {
            break;
        }
        let wop = w >> 26;
        if matches!(wop, 0x0a | 0x0b) {
            let dst = ((w >> 16) & 0x1f) as u8;
            if !step_chunked_pi_word(w, &mut regs, &mut stack, None, false, &mut sp_escaped) {
                return None;
            }
            header_cmp_dst = (dst != 0
                && matches!(
                    regs[dst as usize],
                    CVal::LtCapPlusOne { size_reg, .. } if size_reg == size_arg_reg
                ))
            .then_some(dst);
            i += 1;
            break;
        }
        // Only allow loading/moving `rem` before `slti`/`sltiu` (e.g. IDO -O0
        // `lw $fp, 100($sp); addu $v1, $fp, $0`).
        if matches!(wop, 0x23) || (wop == 0x00 && matches!(w & 0x7ff, 0x21 | 0x25 | 0x2d)) {
            if !step_chunked_pi_word(w, &mut regs, &mut stack, None, false, &mut sp_escaped) {
                return None;
            }
            i += 1;
            header_steps += 1;
        } else {
            return None;
        }
    }

    let branch_word = *window.get(i)?;
    let branch_op = branch_word >> 26;
    if !matches!(branch_op, 0x04 | 0x05 | 0x14) {
        return None;
    }
    let br_rs = ((branch_word >> 21) & 0x1f) as u8;
    let br_rt = ((branch_word >> 16) & 0x1f) as u8;
    let cmp_reg = if br_rt == 0 && br_rs != 0 {
        br_rs
    } else if br_rs == 0 && br_rt != 0 {
        br_rt
    } else {
        return None;
    };
    let slti_in_loop_header = header_cmp_dst == Some(cmp_reg);
    if !slti_in_loop_header
        && (entry_slti_reg != Some(cmp_reg)
            || window[loop_head..i]
                .iter()
                .any(|&w| crate::pi_dma::epi_wrappers::written_gpr_pub(w) == Some(cmp_reg)))
    {
        return None;
    }
    let CVal::LtCapPlusOne {
        size_reg: cmp_sz,
        cap,
        bound,
        ..
    } = regs[cmp_reg as usize]
    else {
        return None;
    };
    if cmp_sz != size_arg_reg || bound != cap + 1 {
        return None;
    }
    let br_disp = i32::from((branch_word & 0xffff) as i16);
    let merge_idx = usize::try_from(i as isize + 1 + br_disp as isize).ok()?;
    if merge_idx >= exit_idx {
        return None;
    }

    // Evaluate both clamp arms symmetrically and identify the unique `chunk_gpr`
    // that equals `Arg(size_arg_reg)` when `rem <= cap` and `Const(cap)` when `rem > cap`.
    let branch_idx = i;
    let (chunk_gpr, merged_regs, merged_stack, written_both_arms) = match branch_op {
        // `bne $cmp, $0, +2; move $chunk, $rem; li $chunk, cap`
        0x05 => {
            if merge_idx != i + 3 {
                return None;
            }
            let d = window[i + 1];
            let f = window[i + 2];
            if !is_valid_delay_slot(d) || !matches!(classify_control(f), ControlOp::Plain) {
                return None;
            }
            let mut taken_regs = regs;
            let mut taken_stack = stack.clone();
            let mut esc = sp_escaped;
            if !step_chunked_pi_word(d, &mut taken_regs, &mut taken_stack, None, false, &mut esc) {
                return None;
            }
            let mut fall_regs = taken_regs;
            let mut fall_stack = taken_stack.clone();
            if !step_chunked_pi_word(f, &mut fall_regs, &mut fall_stack, None, false, &mut esc) {
                return None;
            }
            sp_escaped = esc;
            let mut found = None;
            for r in 1..32u8 {
                if taken_regs[r as usize] == CVal::Arg(size_arg_reg)
                    && fall_regs[r as usize] == CVal::Const(cap)
                {
                    if found.is_some() {
                        return None;
                    }
                    found = Some(r);
                }
            }
            let r = found?;
            let written_in_prefix = window[loop_head..branch_idx]
                .iter()
                .any(|&w| crate::pi_dma::epi_wrappers::written_gpr_pub(w) == Some(r));
            let both = (written_in_prefix
                || crate::pi_dma::epi_wrappers::written_gpr_pub(d) == Some(r))
                && crate::pi_dma::epi_wrappers::written_gpr_pub(f) == Some(r);
            (r, fall_regs, fall_stack, both)
        }
        // `beq $cmp, $0, +2; li $chunk, cap; move $chunk, $rem`
        0x04 => {
            if merge_idx != i + 3 {
                return None;
            }
            let d = window[i + 1];
            let f = window[i + 2];
            if !is_valid_delay_slot(d) || !matches!(classify_control(f), ControlOp::Plain) {
                return None;
            }
            let mut taken_regs = regs;
            let mut taken_stack = stack.clone();
            let mut esc = sp_escaped;
            if !step_chunked_pi_word(d, &mut taken_regs, &mut taken_stack, None, false, &mut esc) {
                return None;
            }
            let mut fall_regs = taken_regs;
            let mut fall_stack = taken_stack.clone();
            if !step_chunked_pi_word(f, &mut fall_regs, &mut fall_stack, None, false, &mut esc) {
                return None;
            }
            sp_escaped = esc;
            let mut found = None;
            for r in 1..32u8 {
                if taken_regs[r as usize] == CVal::Const(cap)
                    && fall_regs[r as usize] == CVal::Arg(size_arg_reg)
                {
                    if found.is_some() {
                        return None;
                    }
                    found = Some(r);
                }
            }
            let r = found?;
            let both = crate::pi_dma::epi_wrappers::written_gpr_pub(d) == Some(r)
                && crate::pi_dma::epi_wrappers::written_gpr_pub(f) == Some(r);
            (r, fall_regs, fall_stack, both)
        }
        // `beql $cmp, $0, +1; li $chunk, cap` (fallthrough nullifies delay slot, keeping `rem`!)
        0x14 => {
            if merge_idx != i + 2 {
                return None;
            }
            let d = window[i + 1];
            if !is_valid_delay_slot(d) {
                return None;
            }
            let fall_regs = regs;
            let mut taken_regs = regs;
            let mut taken_stack = stack.clone();
            let mut esc = sp_escaped;
            if !step_chunked_pi_word(d, &mut taken_regs, &mut taken_stack, None, false, &mut esc) {
                return None;
            }
            sp_escaped = esc;
            let mut found = None;
            for r in 1..32u8 {
                if taken_regs[r as usize] == CVal::Const(cap)
                    && fall_regs[r as usize] == CVal::Arg(size_arg_reg)
                {
                    if found.is_some() {
                        return None;
                    }
                    found = Some(r);
                }
            }
            let r = found?;
            let written_in_prefix = window[loop_head..branch_idx]
                .iter()
                .any(|&w| crate::pi_dma::epi_wrappers::written_gpr_pub(w) == Some(r));
            let both =
                written_in_prefix && crate::pi_dma::epi_wrappers::written_gpr_pub(d) == Some(r);
            (r, taken_regs, taken_stack, both)
        }
        _ => return None,
    };

    if chunk_gpr == cmp_reg
        || Holder::Reg(chunk_gpr) == rem_holder
        || chunk_gpr == 29
        || !is_callee_saved_gpr(chunk_gpr)
        || !written_both_arms
    {
        return None;
    }
    // Reject any read of `chunk_gpr` inside `loop_head..merge_idx` before
    // `chunk_gpr` is unconditionally overwritten (while permitting a dead
    // pre-loop copy in `chunk_gpr` when both clamp arms overwrite it every iter).
    for &w in &window[loop_head..merge_idx] {
        if word_read_gprs(w) & (1u32 << chunk_gpr) != 0 {
            return None;
        }
        if crate::pi_dma::epi_wrappers::written_gpr_pub(w) == Some(chunk_gpr) {
            break;
        }
    }
    regs = merged_regs;
    stack = merged_stack;
    regs[chunk_gpr as usize] = CVal::Chunk {
        size_reg: size_arg_reg,
        cap,
    };
    // Refuse duplicate holders of the same argument across callee-saved
    // registers (and tracked stack slots in stack-spilled mode) AFTER
    // `chunk_gpr` is unconditionally overwritten with `CVal::Chunk` at
    // `loop_head` so a dead pre-loop copy in `chunk_gpr` is ignored while any
    // live non-advancing alias inside the loop body fails closed.
    let mut arg_holder: [Option<Holder>; 8] = [None; 8];
    for r in 1..32u8 {
        if !is_callee_saved_gpr(r) || r == chunk_gpr {
            continue;
        }
        if let CVal::Arg(arg) = loop_regs[r as usize] {
            let slot = arg_holder.get_mut(arg as usize)?;
            if slot.is_some() {
                return None;
            }
            *slot = Some(Holder::Reg(r));
        }
    }
    if stack_spilled {
        for (&slot_off, &v) in &loop_stack {
            if let CVal::Arg(arg) = v {
                let slot = arg_holder.get_mut(arg as usize)?;
                if slot.is_some() {
                    return None;
                }
                *slot = Some(Holder::Stack(slot_off));
            }
        }
    }
    if arg_holder[size_arg_reg as usize] != Some(rem_holder) {
        return None;
    }
    i = merge_idx;

    // Phase 3: loop body through `jal osPiStartDma`, `jal osRecvMesg`, optional
    // `osInvalDCache` / `osYieldThread` throttle, and backedge `bne $rem, $0, loop_head`.
    let mut dma_obs: Option<(u32, u8, u8)> = None;
    let mut saw_recv = false;
    let mut dev_holder: Option<Holder> = None;
    let mut dram_holder: Option<Holder> = None;
    let mut yield_cnt_gpr: Option<u8> = None;
    let mut body_read_regs: u32 = 0;

    while i < exit_idx {
        let word = window[i];
        let pc = entry_va.wrapping_add((i as u32).wrapping_mul(4));
        match classify_control(word) {
            ControlOp::Plain => {
                // Allow `&local_mb` / `&local_msg` address materialization only
                // in `$s`-reg cursor mode (stack-spilled mode forbids escaping
                // `&sp` inside the loop body).
                let allow_esc = !stack_spilled;
                // Record reads of callee-saved registers outside yield-throttle
                // counter maintenance (`addiu $cnt, $cnt, 1` / `slti $tmp, $cnt, N`).
                let op = word >> 26;
                let rs = ((word >> 21) & 0x1f) as u8;
                let rt = ((word >> 16) & 0x1f) as u8;
                let is_yield_cnt_step = yield_cnt_gpr.is_some_and(|cnt| {
                    (op == 0x09 && rs == cnt && rt == cnt)
                        || (matches!(op, 0x0a | 0x0b) && rs == cnt && !is_callee_saved_gpr(rt))
                });
                if !is_yield_cnt_step {
                    body_read_regs |= word_read_gprs(word);
                }
                if !step_chunked_pi_word(word, &mut regs, &mut stack, None, allow_esc, &mut sp_escaped)
                {
                    return None;
                }
                i += 1;
            }
            ControlOp::Jal { .. } => {
                let delay = *window.get(i + 1)?;
                if !is_valid_delay_slot(delay) {
                    return None;
                }
                let target = direct_jal_target(word, VirtualAddress::new(pc))?;
                let allow_esc = !stack_spilled;

                if target == os_pi_start_dma {
                    if dma_obs.is_some() {
                        return None;
                    }
                    body_read_regs |= word_read_gprs(delay);
                    if !step_chunked_pi_word(
                        delay,
                        &mut regs,
                        &mut stack,
                        None,
                        allow_esc,
                        &mut sp_escaped,
                    ) {
                        return None;
                    }
                    if regs[6] != CVal::Const(0) {
                        return None;
                    }
                    let CVal::Arg(dev_arg) = regs[7] else {
                        return None;
                    };
                    let CVal::Stack(sp) = regs[29] else {
                        return None;
                    };
                    let CVal::Arg(dram_arg) = stack.get(&sp.checked_add(0x10)?).copied()? else {
                        return None;
                    };
                    let CVal::Chunk {
                        size_reg: mb_sz,
                        cap: mb_cap,
                    } = stack.get(&sp.checked_add(0x14)?).copied()?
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
                    let expected_dev = arg_holder[dev_arg as usize]?;
                    let expected_dram = arg_holder[dram_arg as usize]?;
                    if expected_dev == expected_dram
                        || expected_dev == rem_holder
                        || expected_dram == rem_holder
                    {
                        return None;
                    }
                    dev_holder = Some(expected_dev);
                    dram_holder = Some(expected_dram);
                    dma_obs = Some((pc, dram_arg, dev_arg));
                } else if target == os_recv_mesg && dma_obs.is_some() && !saw_recv {
                    body_read_regs |= word_read_gprs(delay);
                    if !step_chunked_pi_word(
                        delay,
                        &mut regs,
                        &mut stack,
                        None,
                        allow_esc,
                        &mut sp_escaped,
                    ) {
                        return None;
                    }
                    if regs[6] != CVal::Const(1) {
                        return None;
                    }
                    saw_recv = true;
                } else {
                    let helper_idx = target_word_index(target, image_va_start, words.len())?;
                    let helper_slice = words.get(helper_idx..)?;
                    if crate::pi_dma::epi_wrappers::is_cache_maintenance_leaf(helper_slice) {
                        body_read_regs |= word_read_gprs(delay);
                        if !step_chunked_pi_word(
                            delay,
                            &mut regs,
                            &mut stack,
                            None,
                            allow_esc,
                            &mut sp_escaped,
                        ) {
                            return None;
                        }
                    } else if dma_obs.is_some()
                        && saw_recv
                        && !stack_spilled
                        && yield_cnt_gpr.is_none()
                        && is_os_yield_thread_helper(
                            words,
                            image_va_start,
                            target,
                            os_recv_mesg,
                            os_pi_start_dma,
                        )
                    {
                        // Permit `jal osYieldThread; addiu $cnt, $cnt, 1` where `$cnt`
                        // is an unused callee-saved throttle counter.
                        let d_op = delay >> 26;
                        let d_rs = ((delay >> 21) & 0x1f) as u8;
                        let d_rt = ((delay >> 16) & 0x1f) as u8;
                        let d_imm = i32::from((delay & 0xffff) as i16);
                        if d_op == 0x09
                            && d_rs == d_rt
                            && d_imm == 1
                            && is_callee_saved_gpr(d_rt)
                            && d_rt != 29
                            && d_rt != chunk_gpr
                            && Holder::Reg(d_rt) != rem_holder
                            && Some(Holder::Reg(d_rt)) != dev_holder
                            && Some(Holder::Reg(d_rt)) != dram_holder
                        {
                            yield_cnt_gpr = Some(d_rt);
                        } else {
                            body_read_regs |= word_read_gprs(delay);
                        }
                        if !step_chunked_pi_word(
                            delay,
                            &mut regs,
                            &mut stack,
                            None,
                            allow_esc,
                            &mut sp_escaped,
                        ) {
                            return None;
                        }
                    } else {
                        return None;
                    }
                }
                for r in 1..32u8 {
                    if !is_callee_saved_gpr(r) {
                        regs[r as usize] = CVal::Unknown;
                    }
                }
                if !stack_spilled {
                    stack.clear();
                }
                if stack_spilled {
                    if sp_escaped {
                        return None;
                    }
                    let arg_area = if target == os_pi_start_dma { 0x1c } else { 0x10 };
                    let floor = loop_sp_val.checked_add(arg_area)?;
                    stack.retain(|&slot, _| slot >= floor);
                }
                i += 2;
            }
            ControlOp::Branch { target, link: false } if (word >> 26) == 0x05 => {
                let target_va = pc.wrapping_add(4).wrapping_add(target.wrapping_mul(4));
                let target_idx = target_word_index(target_va, entry_va, window.len())?;
                let delay = *window.get(i + 1)?;
                if !is_valid_delay_slot(delay) {
                    return None;
                }

                // Case A: Post-`osYieldThread` throttle skip (`bne $tmp, $0, backedge_idx`
                // skipping a pure read-only global spin-wait + `addu $cnt, $0, $0`).
                if let Some(cnt) = yield_cnt_gpr {
                    if target_idx > i + 1 && target_idx < exit_idx && delay == 0 {
                        let mut k = i + 2;
                        let mut ok_throttle = true;
                        while k < target_idx {
                            let kw = window[k];
                            let kop = kw >> 26;
                            let krt = ((kw >> 16) & 0x1f) as u8;
                            let krd = ((kw >> 11) & 0x1f) as u8;
                            match classify_control(kw) {
                                ControlOp::Plain => {
                                    // Pure global read into `$cnt` or temp, or `addu $cnt, $0, $0`.
                                    let is_cnt_load =
                                        matches!(kop, 0x0f | 0x09 | 0x23) && (krt == cnt || !is_callee_saved_gpr(krt));
                                    let is_cnt_zero = kop == 0x00
                                        && matches!(kw & 0x7ff, 0x21 | 0x25)
                                        && krd == cnt
                                        && ((kw >> 21) & 0x1f) == 0
                                        && ((kw >> 16) & 0x1f) == 0;
                                    if !is_cnt_load && !is_cnt_zero && kw != 0 {
                                        ok_throttle = false;
                                        break;
                                    }
                                    k += 1;
                                }
                                ControlOp::Branch { target: bt, link: false } => {
                                    let kpc = entry_va.wrapping_add((k as u32).wrapping_mul(4));
                                    let bt_va =
                                        kpc.wrapping_add(4).wrapping_add(bt.wrapping_mul(4));
                                    let Some(bt_idx) =
                                        target_word_index(bt_va, entry_va, window.len())
                                    else {
                                        ok_throttle = false;
                                        break;
                                    };
                                    if bt_idx >= i + 2
                                        && bt_idx < k
                                        && k + 1 < target_idx
                                        && window[k + 1] == 0
                                        && is_readonly_spin_wait_body(window, bt_idx, k)
                                    {
                                        k += 2;
                                    } else {
                                        ok_throttle = false;
                                        break;
                                    }
                                }
                                _ => {
                                    ok_throttle = false;
                                    break;
                                }
                            }
                        }
                        if ok_throttle {
                            regs[cnt as usize] = CVal::Unknown;
                            for &w in &window[i + 2..target_idx] {
                                if let Some(d) = crate::pi_dma::epi_wrappers::written_gpr_pub(w) {
                                    regs[d as usize] = CVal::Unknown;
                                }
                            }
                            i = target_idx;
                            continue;
                        }
                    }
                }

                // Case B: Inductive loop backedge (`bne $rem, $zero, loop_head`).
                let br_rs = ((word >> 21) & 0x1f) as u8;
                let br_rt = ((word >> 16) & 0x1f) as u8;
                let tested = if br_rt == 0 && br_rs != 0 {
                    br_rs
                } else if br_rs == 0 && br_rt != 0 {
                    br_rt
                } else {
                    return None;
                };
                if target_idx != loop_head {
                    return None;
                }
                let (_, dram_arg, dev_arg) = dma_obs?;
                let dev_h = dev_holder?;
                let dram_h = dram_holder?;

                // Verify the branch tests the exact reduced remainder before
                // stepping the delay slot.
                if regs[tested as usize]
                    != (CVal::ReducedRem {
                        size_reg: size_arg_reg,
                        cap,
                    })
                {
                    return None;
                }
                if let Holder::Reg(rem_r) = rem_holder {
                    if tested != rem_r {
                        return None;
                    }
                }

                // Invariant #3: Step the backedge delay slot FIRST before
                // verifying inductive preservation of `sp`, `dev`, `dram`, `rem`,
                // and every other loop-carried callee-saved register / stack slot!
                if !step_chunked_pi_word(
                    delay,
                    &mut regs,
                    &mut stack,
                    None,
                    !stack_spilled,
                    &mut sp_escaped,
                ) {
                    return None;
                }
                if regs[29] != loop_sp
                    || read_holder(&regs, &stack, dev_h)
                        != (CVal::AdvancedCursor {
                            base_reg: dev_arg,
                            cap,
                        })
                    || read_holder(&regs, &stack, dram_h)
                        != (CVal::AdvancedCursor {
                            base_reg: dram_arg,
                            cap,
                        })
                    || read_holder(&regs, &stack, rem_holder)
                        != (CVal::ReducedRem {
                            size_reg: size_arg_reg,
                            cap,
                        })
                {
                    return None;
                }
                // Check yield counter was NEVER read by any DMA/clamp/cursor op.
                if let Some(cnt) = yield_cnt_gpr {
                    if (body_read_regs & (1u32 << cnt)) != 0 {
                        return None;
                    }
                }
                // Every other known loop-carried callee-saved register must be
                // strictly invariant across the iteration.
                let is_mutable_cs = |r: u8| -> bool {
                    r == chunk_gpr
                        || yield_cnt_gpr == Some(r)
                        || Holder::Reg(r) == dev_h
                        || Holder::Reg(r) == dram_h
                        || Holder::Reg(r) == rem_holder
                };
                if (1..32u8).any(|r| {
                    is_callee_saved_gpr(r)
                        && !is_mutable_cs(r)
                        && loop_regs[r as usize] != CVal::Unknown
                        && regs[r as usize] != loop_regs[r as usize]
                }) {
                    return None;
                }
                // For stack-spilled mode, every other tracked stack slot in
                // `loop_stack` must remain strictly invariant!
                if stack_spilled {
                    if sp_escaped {
                        return None;
                    }
                    for (&slot_off, &orig_val) in &loop_stack {
                        let h = Holder::Stack(slot_off);
                        if h != dev_h && h != dram_h && h != rem_holder && orig_val != CVal::Unknown
                        {
                            if stack.get(&slot_off).copied() != Some(orig_val) {
                                return None;
                            }
                        }
                    }
                }
                // Invariant #2 (backedge half): when `slti`/`sltiu` is not inside
                // `loop_head`, the backedge delay slot MUST recompute the exact
                // same `slti`/`sltiu` into `cmp_reg` on every iteration!
                if !slti_in_loop_header
                    && (delay != entry_delay_word
                        || !matches!(delay >> 26, 0x0a | 0x0b)
                        || regs[cmp_reg as usize]
                            != (CVal::LtCapPlusOne {
                                size_reg: size_arg_reg,
                                cap,
                                bound,
                                reduced: true,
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
    if !saw_recv {
        return None;
    }
    // After the backedge, either we are directly at `exit_idx` or there is a
    // single unconditional jump (`j exit_idx; nop`) over an unaligned slow path.
    if i != exit_idx {
        let jw = *window.get(i)?;
        let jd = *window.get(i + 1)?;
        if jd != 0 {
            return None;
        }
        let jpc = entry_va.wrapping_add((i as u32).wrapping_mul(4));
        let j_target = match classify_control(jw) {
            ControlOp::J { target } => {
                let va = (jpc.wrapping_add(4) & 0xf000_0000) | (target << 2);
                target_word_index(va, entry_va, window.len())?
            }
            ControlOp::UnconditionalBranch { target } => {
                let va = jpc.wrapping_add(4).wrapping_add(target.wrapping_mul(4));
                target_word_index(va, entry_va, window.len())?
            }
            _ => return None,
        };
        if j_target != exit_idx {
            return None;
        }
        i = exit_idx;
    }

    // Phase 4: epilogue at `exit_idx` restores `$sp == 0` and returns via `jr $ra`.
    while i < window.len() {
        let word = window[i];
        let pc = entry_va.wrapping_add((i as u32).wrapping_mul(4));
        if word == 0x03e0_0008 {
            let delay = *window.get(i + 1)?;
            if !is_valid_delay_slot(delay) {
                return None;
            }
            if !step_chunked_pi_word(delay, &mut regs, &mut stack, None, true, &mut sp_escaped) {
                return None;
            }
            if regs[29] != CVal::Stack(0) {
                return None;
            }
            if let Some(z) = required_zero_arg {
                if z == dev_arg || z == dram_arg || z == size_arg_reg {
                    return None;
                }
            }
            let mut required_align_mask = 0u32;
            for (arg, mask) in align_checks {
                if arg != dev_arg && arg != dram_arg && arg != size_arg_reg {
                    return None;
                }
                required_align_mask |= mask;
            }
            return Some(PiStartDmaWrapper {
                entry_va,
                dram_register: dram_arg,
                device_register: dev_arg,
                size_register: size_arg_reg,
                size_is_end: false,
                chunked: true,
                nested_dma_call_pc,
                callers: Vec::new(),
                relies_on_thread_global_trust: false,
                required_zero_arg,
                required_align_mask,
            });
        }
        match classify_control(word) {
            ControlOp::Plain => {
                if !step_chunked_pi_word_with_store_latch(
                    word,
                    &mut regs,
                    &mut stack,
                    None,
                    true,
                    &mut sp_escaped,
                    &mut non_stack_store_seen,
                ) {
                    return None;
                }
                i += 1;
            }
            ControlOp::Jal { .. } => {
                let delay = *window.get(i + 1)?;
                if !is_valid_delay_slot(delay) {
                    return None;
                }
                let target = direct_jal_target(word, VirtualAddress::new(pc))?;
                if !step_chunked_pi_word_with_store_latch(
                    delay,
                    &mut regs,
                    &mut stack,
                    None,
                    true,
                    &mut sp_escaped,
                    &mut non_stack_store_seen,
                ) {
                    return None;
                }
                non_stack_store_seen = true;
                let helper_idx = target_word_index(target, image_va_start, words.len())?;
                if !is_stack_reg_restore_leaf(words.get(helper_idx..)?) {
                    return None;
                }
                i += 2;
            }
            _ => return None,
        }
    }
    None
}

/// Verify a two-phase fixed-chunk loop + remainder `osPiStartDma(..., OS_READ)`
/// wrapper (typical of IDO `-O0`):
/// 1. `while (rem >= CAP)` (guarded by `sltu`/`sltiu` against `CAP` or `CAP+1`):
///    calls `osPiStartDma(OS_READ, dev, dram, CAP)` + `osRecvMesg`, advances
///    `dev += CAP`, `dram += CAP`, reduces `rem -= CAP`, re-checks exact same
///    `sltu`/`sltiu` at backedge with inductive invariance of all other tracked
///    callee-saved regs and stack slots.
/// 2. `if (rem != 0)`: calls `osPiStartDma(OS_READ, dev, dram, rem)` + `osRecvMesg`.
/// 3. Restores `$sp == 0` and returns via `jr $ra`.
fn verify_chunked_pi_fixed_plus_rem_loop(
    words: &[u32],
    image_va_start: u32,
    window: &[u32],
    entry_va: u32,
    os_pi_start_dma: u32,
    context: DmaWrapperContext,
) -> Option<PiStartDmaWrapper> {
    let os_recv_mesg = context.os_recv_mesg?.get();

    let mut regs = [CVal::Unknown; 32];
    regs[0] = CVal::Const(0);
    for r in 4..=7u8 {
        regs[r as usize] = CVal::Arg(r);
    }
    regs[29] = CVal::Stack(0);
    let mut stack = BTreeMap::<i32, CVal>::new();
    let mut sp_escaped = false;

    // Phase 1: prologue through `bne $cmp, $zero, rem_phase_idx` (`rem < bound`).
    let mut i = 0usize;
    let mut rem_phase_idx = None;
    let mut size_arg_reg = None;
    let mut cap_val = None;
    let mut bound_val = None;

    while i < window.len() {
        let word = window[i];
        let pc = entry_va.wrapping_add((i as u32).wrapping_mul(4));
        match classify_control(word) {
            ControlOp::Plain => {
                if !step_chunked_pi_word(word, &mut regs, &mut stack, None, false, &mut sp_escaped)
                {
                    return None;
                }
                i += 1;
            }
            ControlOp::Jal { .. } => {
                let delay = *window.get(i + 1)?;
                if !is_valid_delay_slot(delay) {
                    return None;
                }
                let target = direct_jal_target(word, VirtualAddress::new(pc))?;
                if !step_chunked_pi_word(delay, &mut regs, &mut stack, None, false, &mut sp_escaped)
                {
                    return None;
                }
                let helper_idx = target_word_index(target, image_va_start, words.len())?;
                if !crate::pi_dma::epi_wrappers::is_cache_maintenance_leaf(
                    words.get(helper_idx..)?,
                ) {
                    return None;
                }
                for r in 1..32u8 {
                    if !is_callee_saved_gpr(r) {
                        regs[r as usize] = CVal::Unknown;
                    }
                }
                if sp_escaped {
                    return None;
                }
                if let CVal::Stack(sp) = regs[29] {
                    let floor = sp.checked_add(0x10)?;
                    stack.retain(|&slot, _| slot >= floor);
                } else {
                    stack.clear();
                }
                i += 2;
            }
            ControlOp::Branch { target, link: false } if (word >> 26) == 0x05 => {
                let delay = *window.get(i + 1)?;
                if !is_valid_delay_slot(delay) {
                    return None;
                }
                let br_rs = ((word >> 21) & 0x1f) as u8;
                let br_rt = ((word >> 16) & 0x1f) as u8;
                let cmp_r = if br_rt == 0 && br_rs != 0 {
                    br_rs
                } else if br_rs == 0 && br_rt != 0 {
                    br_rt
                } else {
                    return None;
                };
                let CVal::LtCapPlusOne {
                    size_reg,
                    cap,
                    bound,
                    ..
                } = regs[cmp_r as usize]
                else {
                    return None;
                };
                let target_va = pc.wrapping_add(4).wrapping_add(target.wrapping_mul(4));
                let target_idx = target_word_index(target_va, entry_va, window.len())?;
                if target_idx <= i + 1 {
                    return None;
                }
                if !step_chunked_pi_word(delay, &mut regs, &mut stack, None, false, &mut sp_escaped)
                {
                    return None;
                }
                size_arg_reg = Some(size_reg);
                cap_val = Some(cap);
                bound_val = Some(bound);
                rem_phase_idx = Some(target_idx);
                i += 2;
                break;
            }
            _ => return None,
        }
    }

    let (rem_phase_idx, size_arg_reg, cap, bound) =
        (rem_phase_idx?, size_arg_reg?, cap_val?, bound_val?);
    if sp_escaped {
        return None;
    }
    let loop_head = i;
    let CVal::Stack(loop_sp_val) = regs[29] else {
        return None;
    };
    let min_preserved_slot = loop_sp_val.checked_add(0x1c)?;
    for r in 1..32u8 {
        if !is_callee_saved_gpr(r) {
            regs[r as usize] = CVal::Unknown;
        }
    }
    stack.retain(|&slot, _| slot >= min_preserved_slot);

    let mut arg_holder: [Option<Holder>; 8] = [None; 8];
    for r in 1..32u8 {
        if is_callee_saved_gpr(r) {
            if let CVal::Arg(arg) = regs[r as usize] {
                let slot = arg_holder.get_mut(arg as usize)?;
                if slot.is_some() {
                    return None;
                }
                *slot = Some(Holder::Reg(r));
            }
        }
    }
    for (&slot_off, &v) in &stack {
        if let CVal::Arg(arg) = v {
            let slot = arg_holder.get_mut(arg as usize)?;
            if slot.is_some() {
                return None;
            }
            *slot = Some(Holder::Stack(slot_off));
        }
    }
    let rem_holder = arg_holder[size_arg_reg as usize]?;
    let loop_sp = regs[29];
    let loop_regs = regs;
    let loop_stack = stack.clone();

    // Phase 2: fixed-chunk loop body `[loop_head .. rem_phase_idx)`.
    let mut dma_obs: Option<(u32, u8, u8)> = None;
    let mut saw_recv = false;
    let mut dev_holder: Option<Holder> = None;
    let mut dram_holder: Option<Holder> = None;

    while i < rem_phase_idx {
        let word = window[i];
        let pc = entry_va.wrapping_add((i as u32).wrapping_mul(4));
        match classify_control(word) {
            ControlOp::Plain => {
                if !step_chunked_pi_word(
                    word,
                    &mut regs,
                    &mut stack,
                    Some(cap),
                    false,
                    &mut sp_escaped,
                ) {
                    return None;
                }
                i += 1;
            }
            ControlOp::Jal { .. } => {
                let delay = *window.get(i + 1)?;
                if !is_valid_delay_slot(delay) {
                    return None;
                }
                let target = direct_jal_target(word, VirtualAddress::new(pc))?;
                if !step_chunked_pi_word(
                    delay,
                    &mut regs,
                    &mut stack,
                    Some(cap),
                    false,
                    &mut sp_escaped,
                ) {
                    return None;
                }
                if target == os_pi_start_dma {
                    if dma_obs.is_some() || regs[6] != CVal::Const(0) {
                        return None;
                    }
                    let CVal::Arg(dev_arg) = regs[7] else {
                        return None;
                    };
                    let CVal::Stack(sp) = regs[29] else {
                        return None;
                    };
                    let CVal::Arg(dram_arg) = stack.get(&sp.checked_add(0x10)?).copied()? else {
                        return None;
                    };
                    if stack.get(&sp.checked_add(0x14)?).copied() != Some(CVal::Const(cap)) {
                        return None;
                    }
                    if dev_arg == dram_arg || dev_arg == size_arg_reg || dram_arg == size_arg_reg {
                        return None;
                    }
                    let expected_dev = arg_holder[dev_arg as usize]?;
                    let expected_dram = arg_holder[dram_arg as usize]?;
                    if expected_dev == expected_dram
                        || expected_dev == rem_holder
                        || expected_dram == rem_holder
                    {
                        return None;
                    }
                    dev_holder = Some(expected_dev);
                    dram_holder = Some(expected_dram);
                    dma_obs = Some((pc, dram_arg, dev_arg));
                } else if target == os_recv_mesg && dma_obs.is_some() && !saw_recv {
                    if regs[6] != CVal::Const(1) {
                        return None;
                    }
                    saw_recv = true;
                } else {
                    let helper_idx = target_word_index(target, image_va_start, words.len())?;
                    if !crate::pi_dma::epi_wrappers::is_cache_maintenance_leaf(
                        words.get(helper_idx..)?,
                    ) {
                        return None;
                    }
                }
                for r in 1..32u8 {
                    if !is_callee_saved_gpr(r) {
                        regs[r as usize] = CVal::Unknown;
                    }
                }
                if sp_escaped {
                    return None;
                }
                let arg_area = if target == os_pi_start_dma { 0x1c } else { 0x10 };
                let floor = loop_sp_val.checked_add(arg_area)?;
                stack.retain(|&slot, _| slot >= floor);
                i += 2;
            }
            ControlOp::Branch { target, link: false } if (word >> 26) == 0x04 => {
                // `beq $cmp, $zero, loop_head` (`!(rem < bound)`)
                let delay = *window.get(i + 1)?;
                if !is_valid_delay_slot(delay) {
                    return None;
                }
                let target_va = pc.wrapping_add(4).wrapping_add(target.wrapping_mul(4));
                let target_idx = target_word_index(target_va, entry_va, window.len())?;
                if target_idx != loop_head || i + 2 != rem_phase_idx {
                    return None;
                }
                let br_rs = ((word >> 21) & 0x1f) as u8;
                let br_rt = ((word >> 16) & 0x1f) as u8;
                let cmp_r = if br_rt == 0 && br_rs != 0 {
                    br_rs
                } else if br_rs == 0 && br_rt != 0 {
                    br_rt
                } else {
                    return None;
                };
                if regs[cmp_r as usize]
                    != (CVal::LtCapPlusOne {
                        size_reg: size_arg_reg,
                        cap,
                        bound,
                        reduced: true,
                    })
                {
                    return None;
                }
                let (_, dram_arg, dev_arg) = dma_obs?;
                let dev_h = dev_holder?;
                let dram_h = dram_holder?;
                if !step_chunked_pi_word(
                    delay,
                    &mut regs,
                    &mut stack,
                    Some(cap),
                    false,
                    &mut sp_escaped,
                ) {
                    return None;
                }
                if sp_escaped
                    || regs[29] != loop_sp
                    || read_holder(&regs, &stack, dev_h)
                        != (CVal::AdvancedCursor {
                            base_reg: dev_arg,
                            cap,
                        })
                    || read_holder(&regs, &stack, dram_h)
                        != (CVal::AdvancedCursor {
                            base_reg: dram_arg,
                            cap,
                        })
                    || read_holder(&regs, &stack, rem_holder)
                        != (CVal::ReducedRem {
                            size_reg: size_arg_reg,
                            cap,
                        })
                {
                    return None;
                }
                if (1..32u8).any(|r| {
                    is_callee_saved_gpr(r)
                        && Holder::Reg(r) != dev_h
                        && Holder::Reg(r) != dram_h
                        && Holder::Reg(r) != rem_holder
                        && loop_regs[r as usize] != CVal::Unknown
                        && regs[r as usize] != loop_regs[r as usize]
                }) {
                    return None;
                }
                for (&slot_off, &orig_val) in &loop_stack {
                    let h = Holder::Stack(slot_off);
                    if h != dev_h
                        && h != dram_h
                        && h != rem_holder
                        && orig_val != CVal::Unknown
                        && stack.get(&slot_off).copied() != Some(orig_val)
                    {
                        return None;
                    }
                }
                i += 2;
                break;
            }
            _ => return None,
        }
    }

    let (nested_dma_call_pc, dram_arg, dev_arg) = dma_obs?;
    if !saw_recv || i != rem_phase_idx {
        return None;
    }

    // Phase 3: remainder DMA (`if (rem != 0) osPiStartDma(OS_READ, dev, dram, rem) + osRecvMesg`).
    regs = loop_regs;
    stack = loop_stack;
    let mut exit_idx: Option<usize> = None;
    while i < window.len() {
        let word = window[i];
        let pc = entry_va.wrapping_add((i as u32).wrapping_mul(4));
        match classify_control(word) {
            ControlOp::Plain => {
                if !step_chunked_pi_word(word, &mut regs, &mut stack, None, false, &mut sp_escaped)
                {
                    return None;
                }
                i += 1;
            }
            ControlOp::Branch { target, link: false } if (word >> 26) == 0x04 => {
                let delay = *window.get(i + 1)?;
                if !is_valid_delay_slot(delay) {
                    return None;
                }
                let br_rs = ((word >> 21) & 0x1f) as u8;
                let br_rt = ((word >> 16) & 0x1f) as u8;
                let rem_r = if br_rt == 0 && br_rs != 0 {
                    br_rs
                } else if br_rs == 0 && br_rt != 0 {
                    br_rt
                } else {
                    return None;
                };
                if regs[rem_r as usize] != CVal::Arg(size_arg_reg) {
                    return None;
                }
                let target_va = pc.wrapping_add(4).wrapping_add(target.wrapping_mul(4));
                let target_idx = target_word_index(target_va, entry_va, window.len())?;
                if target_idx <= i + 1 {
                    return None;
                }
                if !step_chunked_pi_word(delay, &mut regs, &mut stack, None, false, &mut sp_escaped)
                {
                    return None;
                }
                exit_idx = Some(target_idx);
                i += 2;
                break;
            }
            _ => return None,
        }
    }
    let exit_idx = exit_idx?;
    let mut rem_dma_ok = false;
    let mut rem_recv_ok = false;
    while i < exit_idx {
        let word = window[i];
        let pc = entry_va.wrapping_add((i as u32).wrapping_mul(4));
        match classify_control(word) {
            ControlOp::Plain => {
                if !step_chunked_pi_word(word, &mut regs, &mut stack, None, false, &mut sp_escaped)
                {
                    return None;
                }
                i += 1;
            }
            ControlOp::Jal { .. } => {
                let delay = *window.get(i + 1)?;
                if !is_valid_delay_slot(delay) {
                    return None;
                }
                let target = direct_jal_target(word, VirtualAddress::new(pc))?;
                if !step_chunked_pi_word(delay, &mut regs, &mut stack, None, false, &mut sp_escaped)
                {
                    return None;
                }
                if target == os_pi_start_dma {
                    if rem_dma_ok || regs[6] != CVal::Const(0) || regs[7] != CVal::Arg(dev_arg) {
                        return None;
                    }
                    let CVal::Stack(sp) = regs[29] else {
                        return None;
                    };
                    if stack.get(&sp.checked_add(0x10)?).copied() != Some(CVal::Arg(dram_arg))
                        || stack.get(&sp.checked_add(0x14)?).copied() != Some(CVal::Arg(size_arg_reg))
                    {
                        return None;
                    }
                    rem_dma_ok = true;
                } else if target == os_recv_mesg && rem_dma_ok && !rem_recv_ok {
                    if regs[6] != CVal::Const(1) {
                        return None;
                    }
                    rem_recv_ok = true;
                } else {
                    return None;
                }
                for r in 1..32u8 {
                    if !is_callee_saved_gpr(r) {
                        regs[r as usize] = CVal::Unknown;
                    }
                }
                i += 2;
            }
            _ => return None,
        }
    }
    if !rem_dma_ok || !rem_recv_ok || i != exit_idx {
        return None;
    }

    // Phase 4: epilogue at `exit_idx` (allowing an optional unconditional branch
    // over nothing, restoring `$sp == 0`, and returning via `jr $ra`).
    while i < window.len() {
        let word = window[i];
        let pc = entry_va.wrapping_add((i as u32).wrapping_mul(4));
        if word == 0x03e0_0008 {
            let delay = *window.get(i + 1)?;
            if !is_valid_delay_slot(delay) {
                return None;
            }
            if !step_chunked_pi_word(delay, &mut regs, &mut stack, None, true, &mut sp_escaped) {
                return None;
            }
            if regs[29] != CVal::Stack(0) {
                return None;
            }
            return Some(PiStartDmaWrapper {
                entry_va,
                dram_register: dram_arg,
                device_register: dev_arg,
                size_register: size_arg_reg,
                size_is_end: false,
                chunked: true,
                nested_dma_call_pc,
                callers: Vec::new(),
                relies_on_thread_global_trust: false,
                required_zero_arg: None,
                required_align_mask: 0,
            });
        }
        match classify_control(word) {
            ControlOp::Plain => {
                if !step_chunked_pi_word(word, &mut regs, &mut stack, None, true, &mut sp_escaped) {
                    return None;
                }
                i += 1;
            }
            ControlOp::UnconditionalBranch { target } => {
                let delay = *window.get(i + 1)?;
                if !is_valid_delay_slot(delay) {
                    return None;
                }
                let target_va = pc.wrapping_add(4).wrapping_add(target.wrapping_mul(4));
                let target_idx = target_word_index(target_va, entry_va, window.len())?;
                if target_idx <= i + 1 {
                    return None;
                }
                if !step_chunked_pi_word(delay, &mut regs, &mut stack, None, true, &mut sp_escaped)
                {
                    return None;
                }
                i = target_idx;
            }
            _ => return None,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOP: u32 = 0;
    const JR_RA: u32 = 0x03e0_0008;

    fn i_type(op: u32, rs: u32, rt: u32, imm: i16) -> u32 {
        (op << 26) | (rs << 21) | (rt << 16) | (imm as u16 as u32)
    }

    fn r_type(rs: u32, rt: u32, rd: u32, funct: u32) -> u32 {
        (rs << 21) | (rt << 16) | (rd << 11) | funct
    }

    fn jal(target: u32) -> u32 {
        (0x03 << 26) | ((target >> 2) & 0x03ff_ffff)
    }

    #[test]
    fn normalize_cart_rom_device_address_accepts_three_cart_forms_and_rejects_non_cart() {
        let rom_len = 0x0080_0000;
        assert_eq!(
            normalize_cart_rom_device_address(0x0000_1000, 0x1000, rom_len),
            Some((0x0000_1000, 0x0000_2000))
        );
        assert_eq!(
            normalize_cart_rom_device_address(0x1010_2000, 0x2000, rom_len),
            Some((0x0010_2000, 0x0010_4000))
        );
        assert_eq!(
            normalize_cart_rom_device_address(0xb014_f270, 0x1000, rom_len),
            Some((0x0014_f270, 0x0015_0270))
        );

        assert_eq!(
            normalize_cart_rom_device_address(0x0000_0000, 0x100, rom_len),
            None
        );
        assert_eq!(
            normalize_cart_rom_device_address(0x0000_0ffc, 0x100, rom_len),
            None
        );
        assert_eq!(
            normalize_cart_rom_device_address(0x1000_0000, 0x100, rom_len),
            None
        );
        assert_eq!(
            normalize_cart_rom_device_address(0xb000_0000, 0x100, rom_len),
            None
        );
        assert_eq!(
            normalize_cart_rom_device_address(0x0500_0000, 0x100, rom_len),
            None
        );
        assert_eq!(
            normalize_cart_rom_device_address(0x0800_0000, 0x100, rom_len),
            None
        );
        assert_eq!(
            normalize_cart_rom_device_address(0x1fc0_0000, 0x100, rom_len),
            None
        );
        assert_eq!(
            normalize_cart_rom_device_address(0xbfc0_0000, 0x100, rom_len),
            None
        );
        assert_eq!(
            normalize_cart_rom_device_address(0x0000_1002, 0x100, rom_len),
            None
        );
        assert_eq!(
            normalize_cart_rom_device_address(0x0000_1000, 0x102, rom_len),
            None
        );
        assert_eq!(
            normalize_cart_rom_device_address(0x0000_1000, 0, rom_len),
            None
        );
        assert_eq!(
            normalize_cart_rom_device_address(0x007f_f800, 0x1000, rom_len),
            None
        );
    }

    #[test]
    fn infers_one_shot_wrapper_and_rejects_pre_call_offset() {
        let base = 0x8000_0400u32;
        let wrapper_va = base + 0x20;
        let inval_va = base + 0x100;
        let pi_va = base + 0x120;

        let make_image = |add_pre_offset: bool| {
            let mut words = vec![NOP; 0x80];
            words[0] = jal(wrapper_va);
            words[1] = NOP;
            words[2] = JR_RA;
            words[3] = NOP;

            let w = 8;
            words[w] = i_type(0x09, 29, 29, -0x28);
            words[w + 1] = i_type(0x2b, 29, 31, 0x24);
            words[w + 2] = i_type(0x2b, 29, 16, 0x18);
            words[w + 3] = i_type(0x2b, 29, 17, 0x1c);
            words[w + 4] = i_type(0x2b, 29, 18, 0x20);
            words[w + 5] = if add_pre_offset {
                i_type(0x09, 4, 16, 0x1000)
            } else {
                r_type(4, 0, 16, 0x21)
            };
            words[w + 6] = r_type(5, 0, 17, 0x21);
            words[w + 7] = r_type(6, 0, 18, 0x21);
            words[w + 8] = jal(inval_va);
            words[w + 9] = NOP;
            words[w + 10] = r_type(0, 0, 6, 0x21);
            words[w + 11] = r_type(16, 0, 7, 0x21);
            words[w + 12] = i_type(0x2b, 29, 17, 0x10);
            words[w + 13] = jal(pi_va);
            words[w + 14] = i_type(0x2b, 29, 18, 0x14);
            words[w + 15] = i_type(0x23, 29, 31, 0x24);
            words[w + 16] = JR_RA;
            words[w + 17] = i_type(0x09, 29, 29, 0x28);
            // Valid leaf helper at `inval_va = base + 0x100` (`words[0x40]`).
            words[0x40] = JR_RA;
            words[0x41] = NOP;
            words
        };

        let ok = infer_pi_start_dma_wrappers(&make_image(false), base, VirtualAddress::new(pi_va));
        assert_eq!(ok.len(), 1);
        assert_eq!(ok[0].entry_va, wrapper_va);
        assert_eq!(ok[0].device_register, 4);
        assert_eq!(ok[0].dram_register, 5);
        assert_eq!(ok[0].size_register, 6);
        assert!(!ok[0].size_is_end);
        assert!(!ok[0].chunked);
        assert_eq!(ok[0].nested_dma_call_pc, wrapper_va + 13 * 4);

        let rejected =
            infer_pi_start_dma_wrappers(&make_image(true), base, VirtualAddress::new(pi_va));
        assert!(
            rejected.is_empty(),
            "pre-call offset wrapper must be rejected"
        );
    }

    #[test]
    fn shared_offset_advances_once_by_the_dma_chunk() {
        let base = 0x8000_0400;
        let wrapper = base + 0x20;
        let pi = base + 0x180;
        let mut image = vec![NOP; 128];
        image[0] = jal(wrapper);
        image[2] = JR_RA;
        let body = [
            i_type(0x09, 29, 29, -48),
            i_type(0x2b, 29, 31, 44),
            r_type(4, 0, 20, 0x21), // dev
            r_type(5, 0, 21, 0x21), // dram
            r_type(6, 0, 18, 0x21), // remaining
            i_type(0x09, 0, 16, 4096),
            r_type(0, 0, 17, 0x21), // offset
            r_type(18, 16, 2, 0x2a), // loop: remaining < cap
            i_type(0x15, 2, 0, 1),
            r_type(18, 0, 16, 0x21), // likely delay: chunk = remaining
            r_type(0, 0, 6, 0x21),
            r_type(21, 17, 2, 0x21),
            r_type(20, 17, 7, 0x21),
            i_type(0x2b, 29, 2, 16),
            i_type(0x2b, 29, 16, 20),
            jal(pi),
            NOP,
            r_type(18, 16, 18, 0x23),
            NOP,
            i_type(0x07, 18, 0, -13),
            r_type(17, 16, 17, 0x21), // delay: offset += chunk
            i_type(0x23, 29, 31, 44),
            JR_RA,
            i_type(0x09, 29, 29, 48),
        ];
        image[8..8 + body.len()].copy_from_slice(&body);
        let infer = |words: &[u32]| infer_pi_start_dma_wrappers(words, base, VirtualAddress::new(pi));
        let found = infer(&image);
        assert_eq!(found.len(), 1);
        let w = &found[0];
        assert_eq!((w.device_register, w.dram_register, w.size_register), (4, 5, 6));
        assert!(w.chunked);

        for (index, mutation) in [
            (6, i_type(0x09, 0, 17, 4)), // initial bias
            (6, i_type(0x23, 20, 17, 0)), // load through an argument
            (11, r_type(21, 0, 2, 0x21)), // only one cursor advances
            (12, r_type(20, 17, 7, 0x25)), // bitwise OR
            (18, r_type(17, 16, 17, 0x21)), // double advance
            (19, i_type(0x07, 21, 0, -13)), // guard tests the wrong argument
            (20, i_type(0x09, 17, 17, 4096)), // fixed increment
            (20, r_type(0, 16, 17, 0x21)), // forget earlier chunks
            (20, r_type(17, 18, 17, 0x21)), // advance by remainder
        ] {
            let mut bad = image.clone();
            bad[8 + index] = mutation;
            assert!(infer(&bad).is_empty(), "accepted mutation at {index}");
        }

        // Adding the chunk to a fresh zero loses all earlier transfers.
        let mut restarted = image.clone();
        restarted[8 + 18] = r_type(0, 0, 19, 0x21);
        restarted[8 + 20] = r_type(19, 16, 17, 0x21);
        assert!(infer(&restarted).is_empty());

        // The taken edge proves the old chunk, never a delay-slot replacement.
        image[8 + 18] = body[20];
        image[8 + 20] = i_type(0x09, 0, 16, 1024);
        assert!(infer(&image).is_empty());
    }

    #[test]
    fn infers_chunked_loop_wrapper_and_rejects_mismatched_step_and_write_branch() {
        let base = 0x8000_0400u32;
        let wrapper_va = base + 0x20;
        let recv_va = base + 0x140;
        let pi_va = base + 0x160;

        enum Variant {
            Valid,
            ValidPreBranchCopy,
            ValidReversedSltu,
            BranchToWrite,
            DevStepsByFour,
            BothStepByFour,
            DevStepsTwicePerIteration,
            DevStepsByRemainder,
            DevStepsByOriginalArg,
            DevStepsByConditionallyClampedArg,
            DevStepsByInverseClampMax,
            AllUseInverseClampMax,
            ClampOnUnrelatedCondition,
            ClampsOriginalArgInsteadOfRem,
            SubtractsFromStaleOriginalArg,
            FixedStepUnderflow,
            DeadZeroReductionWithFixedDecrement,
            JalDelaySlotUsesClobberedRa,
            AdvancesStaleOriginalDevArg,
            BackwardIntraIterationStaleDevJoin,
            SkipsFinalChunkEarlyReturn,
            JalDelaySlotRedirectsReturnAddress,
            JalTargetsOwnEpilogue,
            JalTrampolineReentersEpilogue,
            JalHelperClobbersCalleeSavedRem,
            JalHelperRedirectsRa,
            JalHelperSavesRaInGpAcrossNestedCall,
            JalHelperEscapesSpViaSwl,
            JalHelperHasBreakInReturnDelaySlot,
            JalNestedLeafReturnsSpToParent,
            JalHelperHasTeqTrapInReturnDelaySlot,
            JalHelperTailJumpsToOsPiStartDma,
        }

        let make_image = |variant: Variant| {
            let mut words = vec![NOP; 0x80];
            words[0] = jal(wrapper_va);
            words[1] = NOP;
            words[2] = JR_RA;
            words[3] = NOP;

            let w = 8;
            words[w] = i_type(0x09, 29, 29, -0x30);
            words[w + 1] = i_type(0x2b, 29, 31, 0x2c);
            words[w + 2] = r_type(4, 0, 16, 0x21); // $s0 = dev
            words[w + 3] = r_type(5, 0, 17, 0x21); // $s1 = dram
            words[w + 4] = r_type(6, 0, 18, 0x21); // $s2 = rem
            // Save original unclamped `$a2` (or loop `rem` for InverseClampMax) in `$s4` (reg 20)
            words[w + 5] = match variant {
                Variant::DevStepsByInverseClampMax => r_type(18, 0, 20, 0x21), // $s4 = $s2
                Variant::ValidPreBranchCopy => r_type(18, 0, 19, 0x21),        // $s3 = $s2
                Variant::ValidReversedSltu => i_type(0x09, 0, 8, 0x4000),      // $t0 = 0x4000
                Variant::AdvancesStaleOriginalDevArg
                | Variant::BackwardIntraIterationStaleDevJoin => r_type(4, 0, 20, 0x21), // $s4 = original dev ($a0)
                _ => r_type(6, 0, 20, 0x21), // $s4 = original unclamped len
            };
            // Loop header at w + 6 (or w + 5 for InverseClampMax/ValidPreBranchCopy):
            words[w + 6] = match variant {
                Variant::ValidReversedSltu => r_type(8, 18, 2, 0x2b), // sltu $v0, $t0, $s2 (0x4000 < rem)
                Variant::ClampsOriginalArgInsteadOfRem => i_type(0x0b, 20, 2, 0x4001), // sltiu $v0, $s4, 0x4001
                _ => i_type(0x0b, 18, 2, 0x4001), // sltiu $v0, $s2, 0x4001
            };
            words[w + 7] = match variant {
                // Inverted polarity: takes w+10 when rem > 0x4000 -> $s3 = max(rem, 0x4000)!
                Variant::AllUseInverseClampMax => i_type(0x04, 2, 0, 2), // beq $v0, $zero, w+10
                // Valid reversed sltu: beq when !(0x4000 < rem), i.e. rem <= 0x4000
                Variant::ValidReversedSltu => i_type(0x04, 2, 0, 2), // beq $v0, $zero, w+10
                // Unrelated branch condition ($a3 != 0)
                Variant::ClampOnUnrelatedCondition => i_type(0x05, 7, 0, 2), // bne $a3, $zero, w+10
                _ => i_type(0x05, 2, 0, 2), // bne $v0, $zero, w+10
            };
            words[w + 8] = match variant {
                Variant::ValidPreBranchCopy => NOP, // $s3 already copied at w+5
                Variant::ClampsOriginalArgInsteadOfRem => r_type(20, 0, 19, 0x21), // $s3 = $s4 (unreduced arg!)
                _ => r_type(18, 0, 19, 0x21), // (delay) $s3 = rem
            };
            words[w + 9] = i_type(0x09, 0, 19, 0x4000); // $s3 = 0x4000
            words[w + 10] = match variant {
                Variant::BranchToWrite => i_type(0x05, 7, 0, 2),
                Variant::DevStepsByConditionallyClampedArg | Variant::DevStepsByInverseClampMax => {
                    i_type(0x05, 18, 19, 2) // bne $s2, $s3, w+13
                }
                Variant::BackwardIntraIterationStaleDevJoin
                | Variant::SkipsFinalChunkEarlyReturn => i_type(0x05, 18, 19, 16), // bne $s2, $s3, w+27
                _ => NOP,
            };
            words[w + 11] = i_type(0x09, 0, 6, 0);
            words[w + 12] = match variant {
                Variant::BranchToWrite => i_type(0x09, 0, 6, 1),
                Variant::DevStepsByConditionallyClampedArg => r_type(19, 0, 20, 0x21), // $s4 = $s3 only on fallthrough
                Variant::DevStepsByInverseClampMax => i_type(0x09, 0, 20, 0x4000), // $s4 = 0x4000 when rem <= 0x4000 -> max(rem, 0x4000)!
                Variant::JalDelaySlotUsesClobberedRa => r_type(19, 0, 31, 0x21), // $ra = $s3 (overwritten by jal before delay slot!)
                Variant::BackwardIntraIterationStaleDevJoin => r_type(20, 0, 7, 0x21), // $a3 = original dev ($s4) on final chunk
                Variant::SkipsFinalChunkEarlyReturn => {
                    let ret_va = wrapper_va + 24 * 4;
                    (0x02 << 26) | ((ret_va >> 2) & 0x03ff_ffff) // j w+24 (skips final chunk!)
                }
                _ => NOP,
            };
            words[w + 13] = match variant {
                Variant::BackwardIntraIterationStaleDevJoin
                | Variant::SkipsFinalChunkEarlyReturn => NOP,
                _ => r_type(16, 0, 7, 0x21),
            };
            words[w + 14] = i_type(0x2b, 29, 17, 0x10);
            words[w + 15] = jal(pi_va);
            words[w + 16] = match variant {
                Variant::JalDelaySlotUsesClobberedRa => i_type(0x2b, 29, 31, 0x14), // sw $ra, 0x14($sp) -> stores return PC, not chunk!
                _ => i_type(0x2b, 29, 19, 0x14),
            };
            words[w + 17] = match variant {
                Variant::JalTargetsOwnEpilogue => jal(wrapper_va + 24 * 4), // jal epilogue (skips loop tail!)
                Variant::JalTrampolineReentersEpilogue
                | Variant::JalHelperClobbersCalleeSavedRem
                | Variant::JalHelperRedirectsRa
                | Variant::JalHelperSavesRaInGpAcrossNestedCall
                | Variant::JalHelperEscapesSpViaSwl
                | Variant::JalHelperHasBreakInReturnDelaySlot
                | Variant::JalNestedLeafReturnsSpToParent
                | Variant::JalHelperHasTeqTrapInReturnDelaySlot
                | Variant::JalHelperTailJumpsToOsPiStartDma => jal(wrapper_va + 27 * 4),
                _ => jal(recv_va),
            };
            words[w + 18] = match variant {
                Variant::DeadZeroReductionWithFixedDecrement => r_type(18, 19, 0, 0x23), // subu $zero, $s2, $s3 (dead!)
                Variant::JalDelaySlotRedirectsReturnAddress => i_type(0x09, 31, 31, 20), // addiu $ra, $ra, 20 (skips loop tail!)
                _ => NOP,
            };
            words[w + 19] = match variant {
                Variant::DevStepsByFour | Variant::BothStepByFour => i_type(0x09, 16, 16, 4),
                Variant::FixedStepUnderflow => i_type(0x09, 16, 16, 0x4000),
                Variant::DevStepsByRemainder => r_type(16, 18, 16, 0x21),
                Variant::DevStepsByOriginalArg
                | Variant::DevStepsByConditionallyClampedArg
                | Variant::DevStepsByInverseClampMax => r_type(16, 20, 16, 0x21),
                Variant::AdvancesStaleOriginalDevArg => r_type(20, 19, 16, 0x21), // $s0 = original_dev + chunk
                _ => r_type(16, 19, 16, 0x21),
            };
            words[w + 20] = match variant {
                Variant::BothStepByFour => i_type(0x09, 17, 17, 4),
                Variant::FixedStepUnderflow => i_type(0x09, 17, 17, 0x4000),
                _ => r_type(17, 19, 17, 0x21),
            };
            words[w + 21] = match variant {
                Variant::SubtractsFromStaleOriginalArg => r_type(20, 19, 18, 0x23), // subu $s2, $s4, $s3 (stale original arg!)
                Variant::FixedStepUnderflow | Variant::DeadZeroReductionWithFixedDecrement => {
                    i_type(0x09, 18, 18, -0x4000) // addiu $s2, $s2, -0x4000 (underflows when rem < 0x4000!)
                }
                _ => r_type(18, 19, 18, 0x23),
            };
            words[w + 22] = match variant {
                Variant::DevStepsByInverseClampMax
                | Variant::ValidPreBranchCopy
                | Variant::ValidReversedSltu => {
                    i_type(0x05, 18, 0, -18) // back to w+5
                }
                _ => i_type(0x05, 18, 0, -17), // back to w+6
            };
            words[w + 23] = match variant {
                Variant::DevStepsTwicePerIteration => r_type(16, 19, 16, 0x21),
                _ => NOP,
            };
            words[w + 24] = i_type(0x23, 29, 31, 0x2c);
            words[w + 25] = JR_RA;
            words[w + 26] = i_type(0x09, 29, 29, 0x30);
            // Valid leaf helper at `recv_va = base + 0x140` (`words[0x50]`).
            words[0x50] = JR_RA;
            words[0x51] = NOP;
            if matches!(variant, Variant::JalTrampolineReentersEpilogue) {
                let epilogue_va = wrapper_va + 24 * 4;
                words[w + 27] = (0x02 << 26) | ((epilogue_va >> 2) & 0x03ff_ffff); // j w+24 (trampoline!)
                words[w + 28] = NOP;
            } else if matches!(variant, Variant::JalHelperClobbersCalleeSavedRem) {
                words[w + 27] = r_type(19, 0, 18, 0x21); // move $s2, $s3 (clobbers callee-saved rem!)
                words[w + 28] = JR_RA;
                words[w + 29] = NOP;
            } else if matches!(variant, Variant::JalHelperRedirectsRa) {
                words[w + 27] = i_type(0x09, 31, 31, 20); // addiu $ra, $ra, 20 (redirects return!)
                words[w + 28] = JR_RA;
                words[w + 29] = NOP;
            } else if matches!(variant, Variant::JalHelperSavesRaInGpAcrossNestedCall) {
                // Save `$ra` in `$gp`, call leaf that does `addiu $gp, $gp, 20`, restore `$ra` from `$gp`.
                let leaf_va = wrapper_va + 33 * 4;
                words[w + 27] = r_type(31, 0, 28, 0x21); // move $gp, $ra
                words[w + 28] = jal(leaf_va);
                words[w + 29] = NOP;
                words[w + 30] = r_type(28, 0, 31, 0x21); // move $ra, $gp
                words[w + 31] = JR_RA;
                words[w + 32] = NOP;
                words[w + 33] = i_type(0x09, 28, 28, 20); // addiu $gp, $gp, 20
                words[w + 34] = JR_RA;
                words[w + 35] = NOP;
            } else if matches!(variant, Variant::JalHelperEscapesSpViaSwl) {
                // Escape `$sp` via `swl $sp, 0($sp)`, reload into `$t0`, write caller frame via `$t0`.
                words[w + 27] = i_type(0x2a, 29, 29, 0); // swl $sp, 0($sp)
                words[w + 28] = i_type(0x23, 29, 8, 0); // lw $t0, 0($sp)
                words[w + 29] = i_type(0x2b, 8, 0, 0x2c); // sw $zero, 0x2c($t0)
                words[w + 30] = JR_RA;
                words[w + 31] = NOP;
            } else if matches!(variant, Variant::JalHelperHasBreakInReturnDelaySlot) {
                words[w + 27] = JR_RA;
                words[w + 28] = 0x0000_000d; // break in delay slot!
            } else if matches!(variant, Variant::JalNestedLeafReturnsSpToParent) {
                // Parent saves `$ra` in own frame, calls leaf that returns `$sp` in `$t0`,
                // restores `$ra`, then overwrites caller's saved `$ra` via `0x2c($t0)`.
                let leaf_va = wrapper_va + 35 * 4;
                words[w + 27] = i_type(0x09, 29, 29, -0x18); // addiu $sp, $sp, -0x18
                words[w + 28] = i_type(0x2b, 29, 31, 0x14); // sw $ra, 0x14($sp)
                words[w + 29] = jal(leaf_va);
                words[w + 30] = NOP;
                words[w + 31] = i_type(0x23, 29, 31, 0x14); // lw $ra, 0x14($sp)
                words[w + 32] = i_type(0x2b, 8, 0, 0x44); // sw $zero, 0x44($t0) (caller frame!)
                words[w + 33] = JR_RA;
                words[w + 34] = i_type(0x09, 29, 29, 0x18); // addiu $sp, $sp, 0x18
                // Leaf returns `$sp` in `$t0`
                words[w + 35] = r_type(29, 0, 8, 0x21); // move $t0, $sp
                words[w + 36] = JR_RA;
                words[w + 37] = NOP;
            } else if matches!(variant, Variant::JalHelperHasTeqTrapInReturnDelaySlot) {
                words[w + 27] = JR_RA;
                words[w + 28] = 0x0000_0034; // teq $zero, $zero in delay slot!
            } else if matches!(variant, Variant::JalHelperTailJumpsToOsPiStartDma) {
                // Make `pi_va` itself look like a leaf returning function so only the
                // explicit `os_pi_start_dma` exclusion rejects `j pi_va`.
                let pi_word_idx = ((pi_va - base) / 4) as usize;
                words[pi_word_idx] = JR_RA;
                words[pi_word_idx + 1] = NOP;
                words[w + 27] = (0x02 << 26) | ((pi_va >> 2) & 0x03ff_ffff); // j pi_va
                words[w + 28] = NOP;
            }
            if matches!(
                variant,
                Variant::BackwardIntraIterationStaleDevJoin | Variant::SkipsFinalChunkEarlyReturn
            ) {
                let target_word = if matches!(variant, Variant::SkipsFinalChunkEarlyReturn) {
                    14
                } else {
                    13
                };
                let target_va = wrapper_va + target_word * 4;
                words[w + 27] = (0x02 << 26) | ((target_va >> 2) & 0x03ff_ffff); // j w+13 / w+14
                words[w + 28] = r_type(16, 0, 7, 0x21); // (delay) $a3 = $s0 (current dev)
            }
            words
        };

        for valid_variant in [
            Variant::Valid,
            Variant::ValidPreBranchCopy,
            Variant::ValidReversedSltu,
        ] {
            let ok = infer_pi_start_dma_wrappers(
                &make_image(valid_variant),
                base,
                VirtualAddress::new(pi_va),
            );
            assert_eq!(ok.len(), 1);
            assert!(ok[0].chunked);
            assert!(!ok[0].size_is_end);
            assert_eq!(ok[0].device_register, 4);
            assert_eq!(ok[0].dram_register, 5);
            assert_eq!(ok[0].size_register, 6);
        }

        assert!(
            infer_pi_start_dma_wrappers(
                &make_image(Variant::BranchToWrite),
                base,
                VirtualAddress::new(pi_va),
            )
            .is_empty(),
            "wrapper that can pass OS_WRITE on a branch must be rejected"
        );
        assert!(
            infer_pi_start_dma_wrappers(
                &make_image(Variant::DevStepsByFour),
                base,
                VirtualAddress::new(pi_va),
            )
            .is_empty(),
            "chunked wrapper advancing dev by 4 instead of chunk must be rejected"
        );
        assert!(
            infer_pi_start_dma_wrappers(
                &make_image(Variant::BothStepByFour),
                base,
                VirtualAddress::new(pi_va),
            )
            .is_empty(),
            "chunked wrapper advancing both cursors by 4 instead of chunk must be rejected"
        );
        assert!(
            infer_pi_start_dma_wrappers(
                &make_image(Variant::DevStepsTwicePerIteration),
                base,
                VirtualAddress::new(pi_va),
            )
            .is_empty(),
            "chunked wrapper advancing dev twice per iteration must be rejected"
        );
        assert!(
            infer_pi_start_dma_wrappers(
                &make_image(Variant::DevStepsByRemainder),
                base,
                VirtualAddress::new(pi_va),
            )
            .is_empty(),
            "chunked wrapper advancing dev by full remainder instead of chunk must be rejected"
        );
        assert!(
            infer_pi_start_dma_wrappers(
                &make_image(Variant::DevStepsByOriginalArg),
                base,
                VirtualAddress::new(pi_va),
            )
            .is_empty(),
            "chunked wrapper advancing dev by unclamped original len arg must be rejected"
        );
        assert!(
            infer_pi_start_dma_wrappers(
                &make_image(Variant::DevStepsByConditionallyClampedArg),
                base,
                VirtualAddress::new(pi_va),
            )
            .is_empty(),
            "chunked wrapper advancing dev by conditionally-clamped arg must be rejected"
        );
        assert!(
            infer_pi_start_dma_wrappers(
                &make_image(Variant::DevStepsByInverseClampMax),
                base,
                VirtualAddress::new(pi_va),
            )
            .is_empty(),
            "chunked wrapper advancing dev by inverse clamp max(rem, cap) must be rejected"
        );
        assert!(
            infer_pi_start_dma_wrappers(
                &make_image(Variant::AllUseInverseClampMax),
                base,
                VirtualAddress::new(pi_va),
            )
            .is_empty(),
            "chunked wrapper using inverse clamp max(rem, cap) for DMA and steps must be rejected"
        );
        assert!(
            infer_pi_start_dma_wrappers(
                &make_image(Variant::ClampOnUnrelatedCondition),
                base,
                VirtualAddress::new(pi_va),
            )
            .is_empty(),
            "chunked wrapper clamping on an unrelated branch condition must be rejected"
        );
        assert!(
            infer_pi_start_dma_wrappers(
                &make_image(Variant::ClampsOriginalArgInsteadOfRem),
                base,
                VirtualAddress::new(pi_va),
            )
            .is_empty(),
            "chunked wrapper clamping unreduced original arg instead of loop remainder must be rejected"
        );
        assert!(
            infer_pi_start_dma_wrappers(
                &make_image(Variant::SubtractsFromStaleOriginalArg),
                base,
                VirtualAddress::new(pi_va),
            )
            .is_empty(),
            "chunked wrapper subtracting chunk from stale original arg instead of loop rem must be rejected"
        );
        assert!(
            infer_pi_start_dma_wrappers(
                &make_image(Variant::FixedStepUnderflow),
                base,
                VirtualAddress::new(pi_va),
            )
            .is_empty(),
            "chunked wrapper using fixed-cap decrement that underflows partial tails must be rejected"
        );
        assert!(
            infer_pi_start_dma_wrappers(
                &make_image(Variant::DeadZeroReductionWithFixedDecrement),
                base,
                VirtualAddress::new(pi_va),
            )
            .is_empty(),
            "chunked wrapper with dead subu $zero,$s2,$s3 and fixed decrement must be rejected"
        );
        assert!(
            infer_pi_start_dma_wrappers(
                &make_image(Variant::JalDelaySlotUsesClobberedRa),
                base,
                VirtualAddress::new(pi_va),
            )
            .is_empty(),
            "wrapper reading $ra in jal delay slot must see return PC, not pre-jal chunk"
        );
        assert!(
            infer_pi_start_dma_wrappers(
                &make_image(Variant::AdvancesStaleOriginalDevArg),
                base,
                VirtualAddress::new(pi_va),
            )
            .is_empty(),
            "chunked wrapper advancing stale original dev arg instead of loop cursor must be rejected"
        );
        assert!(
            infer_pi_start_dma_wrappers(
                &make_image(Variant::BackwardIntraIterationStaleDevJoin),
                base,
                VirtualAddress::new(pi_va),
            )
            .is_empty(),
            "backward intra-iteration jump joining stale dev arg with cursor must be rejected"
        );
        assert!(
            infer_pi_start_dma_wrappers(
                &make_image(Variant::SkipsFinalChunkEarlyReturn),
                base,
                VirtualAddress::new(pi_va),
            )
            .is_empty(),
            "chunked wrapper that returns early without exhausting remainder must be rejected"
        );
        assert!(
            infer_pi_start_dma_wrappers(
                &make_image(Variant::JalDelaySlotRedirectsReturnAddress),
                base,
                VirtualAddress::new(pi_va),
            )
            .is_empty(),
            "call whose delay slot redirects $ra past the modeled return block must be rejected"
        );
        assert!(
            infer_pi_start_dma_wrappers(
                &make_image(Variant::JalTargetsOwnEpilogue),
                base,
                VirtualAddress::new(pi_va),
            )
            .is_empty(),
            "call targeting the wrapper's own reachable epilogue must be rejected"
        );
        assert!(
            infer_pi_start_dma_wrappers(
                &make_image(Variant::JalTrampolineReentersEpilogue),
                base,
                VirtualAddress::new(pi_va),
            )
            .is_empty(),
            "helper trampoline jumping back into the wrapper's epilogue must be rejected"
        );
        assert!(
            infer_pi_start_dma_wrappers(
                &make_image(Variant::JalHelperClobbersCalleeSavedRem),
                base,
                VirtualAddress::new(pi_va),
            )
            .is_empty(),
            "helper clobbering callee-saved $s2 (rem) must be rejected"
        );
        assert!(
            infer_pi_start_dma_wrappers(
                &make_image(Variant::JalHelperRedirectsRa),
                base,
                VirtualAddress::new(pi_va),
            )
            .is_empty(),
            "helper tampering with $ra before returning must be rejected"
        );
        assert!(
            infer_pi_start_dma_wrappers(
                &make_image(Variant::JalHelperSavesRaInGpAcrossNestedCall),
                base,
                VirtualAddress::new(pi_va),
            )
            .is_empty(),
            "helper saving $ra in $gp across nested call must be rejected"
        );
        assert!(
            infer_pi_start_dma_wrappers(
                &make_image(Variant::JalHelperEscapesSpViaSwl),
                base,
                VirtualAddress::new(pi_va),
            )
            .is_empty(),
            "helper escaping $sp via swl and storing through unknown pointer must be rejected"
        );
        assert!(
            infer_pi_start_dma_wrappers(
                &make_image(Variant::JalHelperHasBreakInReturnDelaySlot),
                base,
                VirtualAddress::new(pi_va),
            )
            .is_empty(),
            "helper with break trap in jr $ra delay slot must be rejected"
        );
        assert!(
            infer_pi_start_dma_wrappers(
                &make_image(Variant::JalNestedLeafReturnsSpToParent),
                base,
                VirtualAddress::new(pi_va),
            )
            .is_empty(),
            "nested leaf returning $sp to parent helper must be rejected"
        );
        assert!(
            infer_pi_start_dma_wrappers(
                &make_image(Variant::JalHelperHasTeqTrapInReturnDelaySlot),
                base,
                VirtualAddress::new(pi_va),
            )
            .is_empty(),
            "helper with conditional trap (teq) in jr $ra delay slot must be rejected"
        );
        assert!(
            infer_pi_start_dma_wrappers(
                &make_image(Variant::JalHelperTailJumpsToOsPiStartDma),
                base,
                VirtualAddress::new(pi_va),
            )
            .is_empty(),
            "helper tail-jumping to osPiStartDma must be rejected"
        );
    }

    #[test]
    fn rejects_sc_direction_clobber_and_escaped_stack_helper_overwrite() {
        let base = 0x8000_0400u32;
        let wrapper_va = base + 0x20;
        let helper_va = base + 0x100;
        let pi_va = base + 0x120;

        // Case 1: `ll $t0, 0($sp); addiu $a2, $zero, 0; sc $a2, 0($sp)` can set
        // `$a2 = 1` (OS_WRITE), so wrapper must be rejected.
        let mut sc_words = vec![NOP; 0x80];
        sc_words[0] = jal(wrapper_va);
        sc_words[2] = JR_RA;
        let w = 8;
        sc_words[w] = i_type(0x09, 29, 29, -0x20);
        sc_words[w + 1] = i_type(0x2b, 29, 31, 0x1c);
        sc_words[w + 2] = i_type(0x2b, 29, 5, 0x10);
        sc_words[w + 3] = i_type(0x2b, 29, 6, 0x14);
        sc_words[w + 4] = r_type(4, 0, 7, 0x21);
        sc_words[w + 5] = i_type(0x30, 29, 8, 0); // ll $t0, 0($sp)
        sc_words[w + 6] = i_type(0x09, 0, 6, 0); // addiu $a2, $zero, 0
        sc_words[w + 7] = i_type(0x38, 29, 6, 0); // sc $a2, 0($sp) -> clobbers $a2!
        sc_words[w + 8] = jal(pi_va);
        sc_words[w + 9] = NOP;
        sc_words[w + 10] = i_type(0x23, 29, 31, 0x1c);
        sc_words[w + 11] = JR_RA;
        sc_words[w + 12] = i_type(0x09, 29, 29, 0x20);
        assert!(
            infer_pi_start_dma_wrappers(&sc_words, base, VirtualAddress::new(pi_va)).is_empty(),
            "sc writing $a2 must prevent proving OS_READ=0"
        );

        // Case 2: wrapper spills `$a0` (dev) to `0x28($sp)`, passes `&slot`
        // (`addiu` OR `daddiu` `$a0, $sp, 0x28`) to a helper, then reloads
        // `0x28($sp)`. Helper may overwrite `0x28($sp)`, so both must reject.
        for escape_opcode in [0x09u32, 0x19u32] {
            let mut esc_words = vec![NOP; 0x80];
            esc_words[0] = jal(wrapper_va);
            esc_words[2] = JR_RA;
            esc_words[w] = i_type(0x09, 29, 29, -0x28);
            esc_words[w + 1] = i_type(0x2b, 29, 31, 0x24);
            esc_words[w + 2] = i_type(0x2b, 29, 4, 0x28);
            esc_words[w + 3] = i_type(0x2b, 29, 5, 0x2c);
            esc_words[w + 4] = i_type(0x2b, 29, 6, 0x30);
            esc_words[w + 5] = i_type(escape_opcode, 29, 4, 0x28);
            esc_words[w + 6] = jal(helper_va);
            esc_words[w + 7] = NOP;
            esc_words[w + 8] = i_type(0x23, 29, 7, 0x28);
            esc_words[w + 9] = i_type(0x23, 29, 8, 0x2c);
            esc_words[w + 10] = i_type(0x23, 29, 9, 0x30);
            esc_words[w + 11] = i_type(0x2b, 29, 8, 0x10);
            esc_words[w + 12] = i_type(0x2b, 29, 9, 0x14);
            esc_words[w + 13] = r_type(0, 0, 6, 0x21);
            esc_words[w + 14] = jal(pi_va);
            esc_words[w + 15] = NOP;
            esc_words[w + 16] = i_type(0x23, 29, 31, 0x24);
            esc_words[w + 17] = JR_RA;
            esc_words[w + 18] = i_type(0x09, 29, 29, 0x28);
            esc_words[0x40] = JR_RA;
            esc_words[0x41] = NOP;
            assert!(
                infer_pi_start_dma_wrappers(&esc_words, base, VirtualAddress::new(pi_va))
                    .is_empty(),
                "escaped stack pointer (op {escape_opcode:#x}) across helper must invalidate stack args"
            );
        }

        // Case 3: indirect stack escape through HI (`mthi $sp; mfhi $a0; addiu $a0, $a0, 0x28`)
        let mut hi_words = vec![NOP; 0x80];
        hi_words[0] = jal(wrapper_va);
        hi_words[2] = JR_RA;
        hi_words[w] = i_type(0x09, 29, 29, -0x28);
        hi_words[w + 1] = i_type(0x2b, 29, 31, 0x24);
        hi_words[w + 2] = i_type(0x2b, 29, 4, 0x28);
        hi_words[w + 3] = i_type(0x2b, 29, 5, 0x2c);
        hi_words[w + 4] = i_type(0x2b, 29, 6, 0x30);
        hi_words[w + 5] = r_type(29, 0, 0, 0x11); // mthi $sp
        hi_words[w + 6] = r_type(0, 0, 4, 0x10); // mfhi $a0
        hi_words[w + 7] = i_type(0x09, 4, 4, 0x28); // addiu $a0, $a0, 0x28
        hi_words[w + 8] = jal(helper_va);
        hi_words[w + 9] = NOP;
        hi_words[w + 10] = i_type(0x23, 29, 7, 0x28);
        hi_words[w + 11] = i_type(0x23, 29, 8, 0x2c);
        hi_words[w + 12] = i_type(0x23, 29, 9, 0x30);
        hi_words[w + 13] = i_type(0x2b, 29, 8, 0x10);
        hi_words[w + 14] = i_type(0x2b, 29, 9, 0x14);
        hi_words[w + 15] = r_type(0, 0, 6, 0x21);
        hi_words[w + 16] = jal(pi_va);
        hi_words[w + 17] = NOP;
        hi_words[w + 18] = i_type(0x23, 29, 31, 0x24);
        hi_words[w + 19] = JR_RA;
        hi_words[w + 20] = i_type(0x09, 29, 29, 0x28);
        hi_words[0x40] = JR_RA;
        hi_words[0x41] = NOP;
        assert!(
            infer_pi_start_dma_wrappers(&hi_words, base, VirtualAddress::new(pi_va)).is_empty(),
            "indirect stack escape via mthi/mfhi across helper must invalidate stack args"
        );
    }

    #[test]
    fn infers_end_minus_start_wrapper_and_rejects_dual_dma_calls() {
        let base = 0x8000_0400u32;
        let wrapper_va = base + 0x20;
        let pi_va = base + 0x100;

        let make_image = |second_call: bool| {
            let mut words = vec![NOP; 0x60];
            words[0] = jal(wrapper_va);
            words[1] = NOP;
            words[2] = JR_RA;
            words[3] = NOP;

            let w = 8;
            words[w] = i_type(0x09, 29, 29, -0x20);
            words[w + 1] = i_type(0x2b, 29, 31, 0x1c);
            words[w + 2] = r_type(6, 5, 8, 0x23);
            words[w + 3] = i_type(0x2b, 29, 4, 0x10);
            words[w + 4] = i_type(0x2b, 29, 8, 0x14);
            words[w + 5] = r_type(5, 0, 7, 0x21);
            words[w + 6] = r_type(0, 0, 6, 0x21);
            words[w + 7] = jal(pi_va);
            words[w + 8] = NOP;
            if second_call {
                words[w + 9] = jal(pi_va);
                words[w + 10] = NOP;
            }
            words[w + 11] = i_type(0x23, 29, 31, 0x1c);
            words[w + 12] = JR_RA;
            words[w + 13] = i_type(0x09, 29, 29, 0x20);
            words
        };

        let ok = infer_pi_start_dma_wrappers(&make_image(false), base, VirtualAddress::new(pi_va));
        assert_eq!(ok.len(), 1);
        assert!(ok[0].size_is_end);
        assert!(!ok[0].chunked);
        assert_eq!(ok[0].dram_register, 4);
        assert_eq!(ok[0].device_register, 5);
        assert_eq!(ok[0].size_register, 6);

        let rejected =
            infer_pi_start_dma_wrappers(&make_image(true), base, VirtualAddress::new(pi_va));
        assert!(
            rejected.is_empty(),
            "wrapper containing two osPiStartDma calls must be rejected"
        );
    }

    #[test]
    fn admits_sync_wrapper_calling_verified_os_recv_mesg_with_yield_and_divide_guards() {
        const ERET: u32 = 0x4200_0018;
        const BREAK_OVERFLOW: u32 = (0x1800 << 6) | 0x0d;
        const BREAK_DIV0: u32 = (0x1c00 << 6) | 0x0d;
        // `add.s $f0, $f2, $f29` (ft == 29 must NOT trigger false `$sp` escape)
        const ADD_S_F29: u32 = (0x11 << 26) | (0x10 << 21) | (29 << 16) | (2 << 11);
        const MTC0_K1_SR: u32 = (0x10 << 26) | (0x04 << 21) | (27 << 16) | (12 << 11);

        let base = 0x8000_0400u32;
        let wrapper_va = base + 0x20;
        let pi_va = base + 0x100;
        let recv_va = base + 0x120;
        let yield_va = base + 0x200;
        let enqueue_va = base + 0x280;
        let start_thread_va = base + 0x2c0;
        let dispatch_va = base + 0x320;

        let mut words = vec![NOP; 0x100];
        // Caller -> wrapper
        words[0] = jal(wrapper_va);
        words[2] = JR_RA;

        // Wrapper: 1-shot osPiStartDma(..., OS_READ) followed by `osRecvMesg(&mq, &msg, 1)`
        // where `&mq = $sp + 0x18` (`>= cur_sp + 0x10`) and an FP op using `$f29`.
        let w = 8;
        words[w] = i_type(0x09, 29, 29, -0x30);
        words[w + 1] = i_type(0x2b, 29, 31, 0x2c);
        words[w + 2] = ADD_S_F29;
        words[w + 3] = i_type(0x2b, 29, 5, 0x10); // dram
        words[w + 4] = i_type(0x2b, 29, 6, 0x14); // len
        words[w + 5] = r_type(4, 0, 7, 0x21); // $a3 = dev
        words[w + 6] = r_type(0, 0, 6, 0x21); // $a2 = 0 (OS_READ)
        words[w + 7] = jal(pi_va);
        words[w + 8] = NOP;
        words[w + 9] = i_type(0x09, 29, 4, 0x18); // $a0 = &mq (>= cur_sp + 0x10)
        words[w + 10] = i_type(0x09, 29, 5, 0x20); // $a1 = &msg
        words[w + 11] = i_type(0x09, 0, 6, 1); // $a2 = OS_MESG_BLOCK
        words[w + 12] = jal(recv_va);
        words[w + 13] = NOP;
        words[w + 14] = i_type(0x23, 29, 31, 0x2c);
        words[w + 15] = JR_RA;
        words[w + 16] = i_type(0x09, 29, 29, 0x30);

        // `osRecvMesg`: saves `$ra/$s0/$s1` in private frame and `$a0/$a1` in o32
        // incoming arg area `[0, 0x10)`, stores through `GlobalPtr` (`*__osRunningThread`)
        // and `CallerPtr` (`$a0`, `$a1`), contains compiler `break 6`/`break 7` guards,
        // calls `__osEnqueueAndYield` (`eret`) and `osStartThread` (`jal dispatch_va`).
        let r = ((recv_va - base) / 4) as usize;
        words[r] = i_type(0x09, 29, 29, -0x28);
        words[r + 1] = i_type(0x2b, 29, 31, 0x1c); // $ra at -12
        words[r + 2] = i_type(0x2b, 29, 16, 0x14); // $s0 at -20
        words[r + 3] = i_type(0x2b, 29, 17, 0x18); // $s1 at -16
        words[r + 4] = i_type(0x2b, 29, 4, 0x28); // $a0 at 0 (o32 arg area)
        words[r + 5] = i_type(0x2b, 29, 5, 0x2c); // $a1 at +4
        words[r + 6] = i_type(0x0f, 0, 8, 0x800f_u16 as i16); // lui $t0, 0x800f
        words[r + 7] = i_type(0x23, 8, 8, 0x100); // lw $t0, *__osRunningThread (GlobalPtr)
        words[r + 8] = i_type(0x09, 0, 9, 8);
        words[r + 9] = i_type(0x29, 8, 9, 16); // sh $t1, 16($t0)
        words[r + 10] = i_type(0x05, 6, 0, 2); // bne $a2, $zero, +2 (skip break 7)
        words[r + 11] = NOP;
        words[r + 12] = BREAK_DIV0;
        words[r + 13] = i_type(0x05, 6, 0, 2); // bne $a2, $zero, +2 (skip break 6)
        words[r + 14] = NOP;
        words[r + 15] = BREAK_OVERFLOW;
        words[r + 16] = jal(yield_va);
        words[r + 17] = NOP;
        words[r + 18] = i_type(0x23, 29, 16, 0x28); // lw $s0, 0x28($sp) -> CallerPtr(0)
        words[r + 19] = i_type(0x23, 29, 17, 0x2c); // lw $s1, 0x2c($sp) -> CallerPtr(0)
        words[r + 20] = i_type(0x2b, 17, 0, 0); // sw $zero, 0($s1)
        words[r + 21] = i_type(0x2b, 16, 0, 12); // sw $zero, 12($s0)
        words[r + 22] = jal(start_thread_va);
        words[r + 23] = NOP;
        words[r + 24] = i_type(0x23, 29, 31, 0x1c);
        words[r + 25] = i_type(0x23, 29, 16, 0x14);
        words[r + 26] = i_type(0x23, 29, 17, 0x18);
        words[r + 27] = JR_RA;
        words[r + 28] = i_type(0x09, 29, 29, 0x28);

        // `__osEnqueueAndYield`: saves `$sp` via `sd $sp, 240($a1)` (`sp_stored=true`),
        // calls strict returning helper `__osEnqueueThread`, writes disjoint
        // `OS_STATE_RUNNING` halfword at `0x10($k0)`, loads `sr`/`lo`/`epc`,
        // and exits strictly via `eret`.
        const MTC0_K1_EPC: u32 = (0x10 << 26) | (0x04 << 21) | (27 << 16) | (14 << 11);
        let y = ((yield_va - base) / 4) as usize;
        words[y] = i_type(0x0f, 0, 5, 0x800f_u16 as i16);
        words[y + 1] = i_type(0x23, 5, 5, 0x100);
        words[y + 2] = i_type(0x3f, 5, 29, 240); // sd $sp, 240($a1)
        words[y + 3] = jal(enqueue_va);
        words[y + 4] = NOP;
        words[y + 5] = i_type(0x09, 0, 8, 2); // li $t0, OS_STATE_RUNNING
        words[y + 6] = i_type(0x29, 26, 8, 0x10); // sh $t0, 0x10($k0) (disjoint from pc at 284)
        words[y + 7] = i_type(0x37, 26, 27, 264); // ld $k1, 264($k0) (reloaded)
        words[y + 8] = r_type(27, 0, 0, 0x13); // mtlo $k1 (reloaded OK)
        words[y + 9] = i_type(0x23, 26, 27, 280); // lw $k1, 280($k0)
        words[y + 10] = MTC0_K1_SR; // mtc0 $k1, $12 (reloaded OK)
        words[y + 11] = i_type(0x23, 26, 27, 284); // lw $k1, 284($k0) (context.pc)
        words[y + 12] = MTC0_K1_EPC; // mtc0 $k1, $14 (EPC)
        words[y + 13] = ERET;

        // `__osEnqueueThread`: strict returning leaf (stores `$a1` into `0($a0)`).
        let eq = ((enqueue_va - base) / 4) as usize;
        words[eq] = i_type(0x2b, 4, 5, 0); // sw $a1, 0($a0) (CallerPtr + 0, safe $a1)
        words[eq + 1] = JR_RA;
        words[eq + 2] = NOP;

        // `osStartThread` (depth 1): saves `$ra`, calls `dispatch_va` (`eret`), restores `$ra`.
        let st = ((start_thread_va - base) / 4) as usize;
        words[st] = i_type(0x09, 29, 29, -0x18);
        words[st + 1] = i_type(0x2b, 29, 31, 0x14);
        words[st + 2] = jal(dispatch_va);
        words[st + 3] = NOP;
        words[st + 4] = i_type(0x23, 29, 31, 0x14);
        words[st + 5] = JR_RA;
        words[st + 6] = i_type(0x09, 29, 29, 0x18);

        // `__osDispatchThread`: loads EPC cleanly from thread context and `eret`.
        let dp = ((dispatch_va - base) / 4) as usize;
        words[dp] = i_type(0x23, 26, 27, 284); // lw $k1, 284($k0)
        words[dp + 1] = MTC0_K1_EPC; // mtc0 $k1, $14 (EPC)
        words[dp + 2] = ERET;

        // Without context: rejected (callee uses `break` / `eret`).
        assert!(
            infer_pi_start_dma_wrappers(&words, base, VirtualAddress::new(pi_va)).is_empty(),
            "wrapper calling osRecvMesg must require recognized DmaWrapperContext"
        );

        // With recognized context: admitted!
        let ctx = DmaWrapperContext {
            os_recv_mesg: Some(VirtualAddress::new(recv_va)),
            os_start_thread: Some(VirtualAddress::new(start_thread_va)),
        };
        let admitted =
            infer_pi_start_dma_wrappers_with_context(&words, base, VirtualAddress::new(pi_va), ctx);
        assert_eq!(admitted.len(), 1);
        assert_eq!(admitted[0].entry_va, wrapper_va);
        assert_eq!(admitted[0].device_register, 4);
        assert_eq!(admitted[0].dram_register, 5);
        assert_eq!(admitted[0].size_register, 6);
        assert!(!admitted[0].chunked);
    }

    /// How the thread-global trust fixture deviates from the libultra shape.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum ThreadTrustVariant {
        Libultra,
        WrapperPublishesStackToRunningThread,
        RecvPublishesStackToRunningThread,
        RunningThreadFromComputedAddress,
    }

    /// Synthetic wrapper -> `osRecvMesg` -> `osStartThread` image in which
    /// `osStartThread` inserts either its thread argument or the thread it
    /// popped from `t->queue` into the priority-sorted run queue (the insert
    /// stores that join of an argument and a loaded pointer through loaded
    /// `next` pointers, which poisons unproven-write tracking), then marks
    /// `__osRunningThread->state` RUNNABLE before dispatching.
    /// Returns `(words, base, pi_va, context)`.
    fn thread_trust_image(variant: ThreadTrustVariant) -> (Vec<u32>, u32, u32, DmaWrapperContext) {
        const ERET: u32 = 0x4200_0018;
        const MTC0_K1_EPC: u32 = (0x10 << 26) | (0x04 << 21) | (27 << 16) | (14 << 11);
        const RUNNING_THREAD_HI: i16 = 0x800f_u16 as i16;
        const RUNNING_THREAD_LO: i16 = 0x100;
        const RUN_QUEUE_LO: i16 = 0x108;

        let base = 0x8000_0400u32;
        let wrapper_va = base + 0x20;
        let pi_va = base + 0x100;
        let recv_va = base + 0x120;
        let yield_va = base + 0x200;
        let enqueue_va = base + 0x280;
        let start_thread_va = base + 0x2e0;
        let dispatch_va = base + 0x360;
        let pop_va = base + 0x380;
        let mut words = vec![NOP; 0x100];
        let place = |words: &mut Vec<u32>, va: u32, body: &[u32]| {
            let at = ((va - base) / 4) as usize;
            words[at..at + body.len()].copy_from_slice(body);
        };

        words[0] = jal(wrapper_va);
        words[2] = JR_RA;

        let mut wrapper = vec![
            i_type(0x09, 29, 29, -0x30),
            i_type(0x2b, 29, 31, 0x2c),
            i_type(0x2b, 29, 5, 0x10), // dram
            i_type(0x2b, 29, 6, 0x14), // len
            r_type(4, 0, 7, 0x21),     // $a3 = dev
            r_type(0, 0, 6, 0x21),     // $a2 = OS_READ
            jal(pi_va),
            NOP,
        ];
        if variant == ThreadTrustVariant::WrapperPublishesStackToRunningThread {
            wrapper.extend([
                i_type(0x09, 29, 10, 0x20), // $t2 = &local thread
                i_type(0x0f, 0, 11, RUNNING_THREAD_HI),
                i_type(0x2b, 11, 10, RUNNING_THREAD_LO), // __osRunningThread = $t2
            ]);
        }
        wrapper.extend([
            i_type(0x09, 29, 4, 0x18), // $a0 = &mq
            i_type(0x09, 29, 5, 0x20), // $a1 = &msg
            i_type(0x09, 0, 6, 1),     // OS_MESG_BLOCK
            jal(recv_va),
            NOP,
            i_type(0x23, 29, 31, 0x2c),
            JR_RA,
            i_type(0x09, 29, 29, 0x30),
        ]);
        place(&mut words, wrapper_va, &wrapper);

        let mut recv = vec![
            i_type(0x09, 29, 29, -0x28),
            i_type(0x2b, 29, 31, 0x1c),
            i_type(0x2b, 29, 16, 0x14),
            i_type(0x2b, 29, 4, 0x28),
            jal(yield_va),
            NOP,
            i_type(0x23, 29, 16, 0x28), // $s0 = mq (CallerPtr)
            i_type(0x23, 16, 4, 0),     // $a0 = mq->mtqueue head
        ];
        if variant == ThreadTrustVariant::RecvPublishesStackToRunningThread {
            recv.extend([
                i_type(0x0f, 0, 10, RUNNING_THREAD_HI),
                i_type(0x2b, 10, 16, RUNNING_THREAD_LO), // __osRunningThread = mq
            ]);
        }
        recv.extend([
            jal(start_thread_va),
            NOP,
            i_type(0x23, 29, 31, 0x1c),
            i_type(0x23, 29, 16, 0x14),
            JR_RA,
            i_type(0x09, 29, 29, 0x28),
        ]);
        place(&mut words, recv_va, &recv);

        place(
            &mut words,
            yield_va,
            &[i_type(0x23, 26, 27, 284), MTC0_K1_EPC, ERET],
        );

        // Priority-sorted insert of `t` ($a1) into `*queue` ($a0).
        place(
            &mut words,
            enqueue_va,
            &[
                i_type(0x23, 4, 10, 0),  // $t2 = succ = *queue
                i_type(0x23, 5, 11, 4),  // $t3 = t->priority
                r_type(4, 0, 12, 0x25),  // $t4 = pred = queue
                i_type(0x23, 10, 13, 4), // $t5 = succ->priority
                r_type(13, 11, 1, 0x2a), // slt $at, $t5, $t3
                i_type(0x05, 1, 0, 7),   // bne $at, $zero, insert
                NOP,
                r_type(10, 0, 12, 0x25), // pred = succ
                i_type(0x23, 10, 10, 0), // succ = succ->next
                i_type(0x23, 10, 13, 4),
                r_type(13, 11, 1, 0x2a),
                i_type(0x04, 1, 0, -5), // beq $at, $zero, walk
                NOP,
                i_type(0x23, 12, 10, 0), // insert: $t2 = pred->next
                i_type(0x2b, 5, 10, 0),  // t->next = $t2
                i_type(0x2b, 12, 5, 0),  // pred->next = t (unproven base)
                JR_RA,
                i_type(0x2b, 5, 4, 8), // t->queue = queue
            ],
        );

        let running_thread_base = if variant == ThreadTrustVariant::RunningThreadFromComputedAddress {
            // $t0 = 0x800f0000 + $s0: a computed, not constant, address.
            vec![
                i_type(0x0f, 0, 8, RUNNING_THREAD_HI),
                r_type(8, 16, 8, 0x21),
            ]
        } else {
            vec![i_type(0x0f, 0, 8, RUNNING_THREAD_HI)]
        };
        let mut start_thread = vec![
            i_type(0x09, 29, 29, -0x20),
            i_type(0x2b, 29, 31, 0x1c),
            i_type(0x2b, 29, 16, 0x18),
            r_type(4, 0, 16, 0x21),  // $s0 = t
            i_type(0x23, 16, 8, 8),  // $t0 = t->queue
            i_type(0x04, 8, 0, 4),   // beq $t0, $zero, enqueue
            r_type(16, 0, 5, 0x21),  // $a1 = t
            jal(pop_va),
            r_type(8, 0, 4, 0x21),   // $a0 = t->queue
            r_type(2, 0, 5, 0x21),   // $a1 = popped thread
            i_type(0x0f, 0, 4, RUNNING_THREAD_HI),
            jal(enqueue_va),
            i_type(0x09, 4, 4, RUN_QUEUE_LO), // $a0 = &__osRunQueue
        ];
        start_thread.extend(running_thread_base);
        start_thread.extend([
            i_type(0x23, 8, 8, RUNNING_THREAD_LO), // $t0 = __osRunningThread
            i_type(0x09, 0, 9, 2),
            i_type(0x29, 8, 9, 0x10), // __osRunningThread->state = RUNNABLE
            jal(dispatch_va),
            NOP,
            i_type(0x23, 29, 31, 0x1c),
            i_type(0x23, 29, 16, 0x18),
            JR_RA,
            i_type(0x09, 29, 29, 0x20),
        ]);
        place(&mut words, start_thread_va, &start_thread);

        place(
            &mut words,
            dispatch_va,
            &[i_type(0x23, 26, 27, 284), MTC0_K1_EPC, ERET],
        );

        // Pop the head of `*queue` ($a0).
        place(
            &mut words,
            pop_va,
            &[
                i_type(0x23, 4, 2, 0),  // $v0 = *queue
                i_type(0x23, 2, 25, 0), // $t9 = head->next
                JR_RA,
                i_type(0x2b, 4, 25, 0), // *queue = $t9
            ],
        );

        let context = DmaWrapperContext {
            os_recv_mesg: Some(VirtualAddress::new(recv_va)),
            os_start_thread: Some(VirtualAddress::new(start_thread_va)),
        };
        (words, base, pi_va, context)
    }

    #[test]
    fn admits_recv_mesg_wrapper_whose_start_thread_reads_running_thread_after_queue_insert() {
        let (words, base, pi_va, context) = thread_trust_image(ThreadTrustVariant::Libultra);
        let admitted =
            infer_pi_start_dma_wrappers_with_context(&words, base, VirtualAddress::new(pi_va), context);
        assert_eq!(admitted.len(), 1);
        assert_eq!(admitted[0].device_register, 4);
        assert_eq!(admitted[0].dram_register, 5);
        assert_eq!(admitted[0].size_register, 6);
        assert!(admitted[0].relies_on_thread_global_trust);
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &words,
                base,
                VirtualAddress::new(pi_va),
                DmaWrapperContext {
                    os_start_thread: None,
                    ..context
                },
            )
            .is_empty(),
            "the running-thread trust applies only inside the recognized osStartThread"
        );
    }

    #[test]
    fn running_thread_trust_refuses_a_stack_resident_or_computed_thread() {
        for variant in [
            ThreadTrustVariant::WrapperPublishesStackToRunningThread,
            ThreadTrustVariant::RecvPublishesStackToRunningThread,
            ThreadTrustVariant::RunningThreadFromComputedAddress,
        ] {
            let (words, base, pi_va, context) = thread_trust_image(variant);
            assert!(
                infer_pi_start_dma_wrappers_with_context(
                    &words,
                    base,
                    VirtualAddress::new(pi_va),
                    context
                )
                .is_empty(),
                "{variant:?} must not be admitted"
            );
        }
    }

    #[test]
    fn rejects_adversarial_recv_mesg_yield_and_caller_ptr_mutations() {
        const ERET: u32 = 0x4200_0018;
        const BREAK_DIV0: u32 = (0x1c00 << 6) | 0x0d;
        const BREAK_ZERO: u32 = 0x0000_000d;
        const MTC0_K1_EPC: u32 = (0x10 << 26) | (0x04 << 21) | (27 << 16) | (14 << 11);

        let base = 0x8000_0400u32;
        let wrapper_va = base + 0x20;
        let pi_va = base + 0x100;
        let recv_va = base + 0x120;
        let yield_va = base + 0x200;

        let build_valid = || {
            let mut words = vec![NOP; 0xd0];
            words[0] = jal(wrapper_va);
            words[2] = JR_RA;
            let w = 8;
            words[w] = i_type(0x09, 29, 29, -0x30);
            words[w + 1] = i_type(0x2b, 29, 31, 0x2c);
            words[w + 2] = i_type(0x2b, 29, 5, 0x10);
            words[w + 3] = i_type(0x2b, 29, 6, 0x14);
            words[w + 4] = r_type(4, 0, 7, 0x21);
            words[w + 5] = r_type(0, 0, 6, 0x21);
            words[w + 6] = jal(pi_va);
            words[w + 7] = NOP;
            words[w + 8] = i_type(0x09, 29, 4, 0x18); // &mq >= cur_sp + 0x10
            words[w + 9] = jal(recv_va);
            words[w + 10] = NOP;
            words[w + 11] = i_type(0x23, 29, 31, 0x2c);
            words[w + 12] = JR_RA;
            words[w + 13] = i_type(0x09, 29, 29, 0x30);

            let r = ((recv_va - base) / 4) as usize;
            words[r] = i_type(0x09, 29, 29, -0x20);
            words[r + 1] = i_type(0x2b, 29, 31, 0x1c);
            words[r + 2] = i_type(0x2b, 4, 0, 0); // sw $zero, 0($a0) (CallerPtr + 0)
            words[r + 3] = jal(yield_va);
            words[r + 4] = NOP;
            words[r + 5] = i_type(0x23, 29, 31, 0x1c);
            words[r + 6] = JR_RA;
            words[r + 7] = i_type(0x09, 29, 29, 0x20);

            let y = ((yield_va - base) / 4) as usize;
            words[y] = i_type(0x23, 26, 27, 284); // lw $k1, 284($k0)
            words[y + 1] = MTC0_K1_EPC; // mtc0 $k1, $14 (EPC)
            words[y + 2] = ERET;
            words
        };
        let ctx = DmaWrapperContext {
            os_recv_mesg: Some(VirtualAddress::new(recv_va)),
            os_start_thread: None,
        };
        assert_eq!(
            infer_pi_start_dma_wrappers_with_context(
                &build_valid(),
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .len(),
            1
        );

        let w = 8usize;
        let r = ((recv_va - base) / 4) as usize;
        let y = ((yield_va - base) / 4) as usize;

        // 1. Negative-offset store through `$a0` (`sw $zero, -4($a0)`) can alias
        //    callee's saved `$ra` at `-4` and must clear `own_frame` -> reject.
        let mut neg_caller_ptr = build_valid();
        neg_caller_ptr[r + 2] = i_type(0x2b, 4, 0, -4);
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &neg_caller_ptr,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "negative offset store through CallerPtr must reject"
        );

        // 2. Subtracting from `$a0` (`addiu $t0, $a0, -4; sw $zero, 0($t0)`) -> reject.
        let mut sub_caller_ptr = build_valid();
        sub_caller_ptr[r + 2] = i_type(0x09, 4, 8, -4);
        sub_caller_ptr[r + 3] = i_type(0x2b, 8, 0, 0);
        sub_caller_ptr[r + 4] = jal(yield_va);
        sub_caller_ptr[r + 5] = NOP;
        sub_caller_ptr[r + 6] = i_type(0x23, 29, 31, 0x1c);
        sub_caller_ptr[r + 7] = JR_RA;
        sub_caller_ptr[r + 8] = i_type(0x09, 29, 29, 0x20);
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &sub_caller_ptr,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "decremented CallerPtr store must reject"
        );

        // 3. Wrapper escaping `&local` inside outgoing arg area (`$sp + 0x08 < cur_sp + 0x10`) -> reject.
        let mut low_escape = build_valid();
        low_escape[w + 8] = i_type(0x09, 29, 4, 0x08);
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &low_escape,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "escaped pointer below cur_sp + 0x10 must reject"
        );

        // 4. Wrapper storing stack pointer to non-stack address -> reject.
        let mut heap_escape = build_valid();
        heap_escape[w + 8] = i_type(0x2b, 16, 29, 0); // sw $sp, 0($s0)
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &heap_escape,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "storing $sp to non-stack address before jal must reject"
        );

        // 5. Non-divide `break 0` inside `osRecvMesg` -> reject.
        let mut bad_break = build_valid();
        bad_break[r + 2] = i_type(0x05, 6, 0, 2);
        bad_break[r + 3] = NOP;
        bad_break[r + 4] = BREAK_ZERO;
        bad_break[r + 5] = i_type(0x23, 29, 31, 0x1c);
        bad_break[r + 6] = JR_RA;
        bad_break[r + 7] = i_type(0x09, 29, 29, 0x20);
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &bad_break,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "break 0 inside osRecvMesg must reject"
        );

        // 6. `break 7` inside a non-`osRecvMesg` callee -> reject.
        let mut non_recv_break = build_valid();
        non_recv_break[r + 2] = i_type(0x05, 6, 0, 2);
        non_recv_break[r + 3] = NOP;
        non_recv_break[r + 4] = BREAK_DIV0;
        non_recv_break[r + 5] = i_type(0x23, 29, 31, 0x1c);
        non_recv_break[r + 6] = JR_RA;
        non_recv_break[r + 7] = i_type(0x09, 29, 29, 0x20);
        assert!(
            infer_pi_start_dma_wrappers(&non_recv_break, base, VirtualAddress::new(pi_va))
                .is_empty(),
            "break 7 in non-osRecvMesg callee must reject"
        );

        // 7. Yield primitive storing through `$sp` directly -> reject.
        let mut yield_sp_store = build_valid();
        yield_sp_store[y] = i_type(0x2b, 29, 0, 0);
        yield_sp_store[y + 1] = i_type(0x23, 26, 27, 284);
        yield_sp_store[y + 2] = MTC0_K1_EPC;
        yield_sp_store[y + 3] = ERET;
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &yield_sp_store,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "yield primitive storing through $sp must reject"
        );

        // 8. Yield primitive storing `$sp` to memory, reloading it, and writing through it -> reject.
        let mut yield_reload_store = build_valid();
        yield_reload_store[y] = i_type(0x2b, 8, 29, 0); // sw $sp, 0($t0)
        yield_reload_store[y + 1] = i_type(0x23, 8, 9, 0); // lw $t1, 0($t0) -> sp_reloaded
        yield_reload_store[y + 2] = i_type(0x2b, 9, 0, 0); // sw $zero, 0($t1) -> REJECT!
        yield_reload_store[y + 3] = i_type(0x23, 26, 27, 284);
        yield_reload_store[y + 4] = MTC0_K1_EPC;
        yield_reload_store[y + 5] = ERET;
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &yield_reload_store,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "yield primitive laundering $sp through memory store+load+store must reject"
        );

        // 9. Yield primitive passing `$sp` into `mult` -> reject.
        let mut yield_mult_sp = build_valid();
        yield_mult_sp[y] = r_type(29, 8, 0, 0x18); // mult $sp, $t0
        yield_mult_sp[y + 1] = i_type(0x23, 26, 27, 284);
        yield_mult_sp[y + 2] = MTC0_K1_EPC;
        yield_mult_sp[y + 3] = ERET;
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &yield_mult_sp,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "yield primitive passing $sp into mult must reject"
        );

        // 10. Yield primitive jumping into wrapper epilogue -> reject.
        let mut yield_reenter = build_valid();
        yield_reenter[y] = (0x02 << 26) | (((wrapper_va + 11 * 4) >> 2) & 0x03ff_ffff);
        yield_reenter[y + 1] = NOP;
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &yield_reenter,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "yield primitive jumping back into wrapper must reject"
        );

        // 11. Yield primitive containing `jr $ra` alongside clean `eret` -> reject.
        let mut yield_jr = build_valid();
        yield_jr[y] = i_type(0x04, 4, 0, 3); // beq $a0, $zero, +3 -> y + 4 (lw $k1)
        yield_jr[y + 1] = NOP;
        yield_jr[y + 2] = JR_RA;
        yield_jr[y + 3] = NOP;
        yield_jr[y + 4] = i_type(0x23, 26, 27, 284);
        yield_jr[y + 5] = MTC0_K1_EPC;
        yield_jr[y + 6] = ERET;
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &yield_jr,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "yield primitive exiting via jr $ra must reject"
        );

        // 12. Wrapper using `daddiu` on `$sp` (`op 0x19`) -> falls back to `i32::MIN` -> reject.
        let mut daddiu_escape = build_valid();
        daddiu_escape[w + 8] = i_type(0x19, 29, 4, 0x18);
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &daddiu_escape,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "daddiu stack pointer formation must reject"
        );

        // 13. Recognized `osRecvMesg` mutating `$a0` with negative offset then calling a nested helper -> reject.
        let nested_va = base + 0x260;
        let mut mutated_arg_nested = build_valid();
        mutated_arg_nested[r + 2] = i_type(0x09, 4, 4, -0x1c); // addiu $a0, $a0, -0x1c
        mutated_arg_nested[r + 3] = jal(nested_va);
        mutated_arg_nested[r + 4] = NOP;
        let n = ((nested_va - base) / 4) as usize;
        mutated_arg_nested[n] = i_type(0x2b, 4, 0, 0); // sw $zero, 0($a0)
        mutated_arg_nested[n + 1] = JR_RA;
        mutated_arg_nested[n + 2] = NOP;
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &mutated_arg_nested,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "decremented CallerPtr passed to nested helper must clear own_frame and reject"
        );

        // 14. Yield primitive passing `$sp`-derived arg to a nested helper -> reject.
        let mut yield_sp_arg_call = build_valid();
        yield_sp_arg_call[y] = i_type(0x09, 29, 4, 0x1c); // addiu $a0, $sp, 0x1c
        yield_sp_arg_call[y + 1] = jal(nested_va);
        yield_sp_arg_call[y + 2] = NOP;
        yield_sp_arg_call[y + 3] = i_type(0x23, 26, 27, 284);
        yield_sp_arg_call[y + 4] = MTC0_K1_EPC;
        yield_sp_arg_call[y + 5] = ERET;
        yield_sp_arg_call[n] = JR_RA;
        yield_sp_arg_call[n + 1] = NOP;
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &yield_sp_arg_call,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "yield primitive passing $sp-derived register into nested call must reject"
        );

        // 15. Yield primitive writing a synthesized immediate into COP0 EPC ($14) -> reject.
        const MTC0_T0_EPC: u32 = (0x10 << 26) | (0x04 << 21) | (8 << 16) | (14 << 11);
        let mut yield_const_epc = build_valid();
        yield_const_epc[y] = i_type(0x0f, 0, 8, (pi_va >> 16) as i16);
        yield_const_epc[y + 1] = i_type(0x0d, 8, 8, (pi_va & 0xffff) as i16);
        yield_const_epc[y + 2] = MTC0_T0_EPC;
        yield_const_epc[y + 3] = ERET;
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &yield_const_epc,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "yield primitive setting EPC from constant immediate must reject"
        );

        // 16. Yield `jal` delay slot modifying `$ra` (`addiu $ra, $ra, 12`) -> reject.
        let mut yield_ra_delay = build_valid();
        yield_ra_delay[y] = jal(nested_va);
        yield_ra_delay[y + 1] = i_type(0x09, 31, 31, 12); // addiu $ra, $ra, 12
        yield_ra_delay[y + 2] = i_type(0x23, 26, 27, 284);
        yield_ra_delay[y + 3] = MTC0_K1_EPC;
        yield_ra_delay[y + 4] = ERET;
        yield_ra_delay[y + 5] = jal(pi_va);
        yield_ra_delay[y + 6] = NOP;
        yield_ra_delay[n] = JR_RA;
        yield_ra_delay[n + 1] = NOP;
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &yield_ra_delay,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "yield jal whose delay slot modifies $ra must reject"
        );

        // 17. Bare `eret` without setting `EPC ($14)` -> reject.
        let mut yield_bare_eret = build_valid();
        yield_bare_eret[y] = ERET;
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &yield_bare_eret,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "bare eret without proven EPC load must reject"
        );

        // 18. Yield primitive storing a synthesized target to memory and reloading
        //     into `mtc0 EPC; eret` -> reject.
        let mut yield_store_reload_epc = build_valid();
        yield_store_reload_epc[y] = i_type(0x0f, 0, 8, (pi_va >> 16) as i16);
        yield_store_reload_epc[y + 1] = i_type(0x0d, 8, 8, (pi_va & 0xffff) as i16);
        yield_store_reload_epc[y + 2] = i_type(0x2b, 26, 8, 284); // sw $t0, 284($k0)
        yield_store_reload_epc[y + 3] = i_type(0x23, 26, 27, 284); // lw $k1, 284($k0)
        yield_store_reload_epc[y + 4] = MTC0_K1_EPC;
        yield_store_reload_epc[y + 5] = ERET;
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &yield_store_reload_epc,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "yield primitive storing synthesized target and reloading EPC must reject"
        );

        // 18b. Overlapping `sh` at the same offset as `lw` for EPC -> reject.
        let mut yield_overlap_sh_epc = build_valid();
        yield_overlap_sh_epc[y] = i_type(0x09, 0, 8, 0x1234);
        yield_overlap_sh_epc[y + 1] = i_type(0x29, 26, 8, 284); // sh $t0, 284($k0)
        yield_overlap_sh_epc[y + 2] = i_type(0x23, 26, 27, 284); // lw $k1, 284($k0)
        yield_overlap_sh_epc[y + 3] = MTC0_K1_EPC;
        yield_overlap_sh_epc[y + 4] = ERET;
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &yield_overlap_sh_epc,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "overlapping sh before EPC load must reject"
        );

        // 18c. `osRecvMesg` passing synthesized `Const(pi_va)` in `$a0` into a
        //      yield primitive that stores `$a0` and reloads into `mtc0 EPC` -> reject.
        let mut recv_synth_arg_to_yield = build_valid();
        recv_synth_arg_to_yield[r + 2] = i_type(0x0f, 0, 4, (pi_va >> 16) as i16);
        recv_synth_arg_to_yield[r + 3] = i_type(0x0d, 4, 4, (pi_va & 0xffff) as i16);
        recv_synth_arg_to_yield[r + 4] = jal(yield_va);
        recv_synth_arg_to_yield[r + 5] = NOP;
        recv_synth_arg_to_yield[r + 6] = i_type(0x23, 29, 31, 0x1c);
        recv_synth_arg_to_yield[r + 7] = JR_RA;
        recv_synth_arg_to_yield[r + 8] = i_type(0x09, 29, 29, 0x20);
        recv_synth_arg_to_yield[y] = i_type(0x2b, 26, 4, 284); // sw $a0, 284($k0)
        recv_synth_arg_to_yield[y + 1] = i_type(0x23, 26, 27, 284); // lw $k1, 284($k0)
        recv_synth_arg_to_yield[y + 2] = MTC0_K1_EPC;
        recv_synth_arg_to_yield[y + 3] = ERET;
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &recv_synth_arg_to_yield,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "synthesized Const argument stored by yield primitive before EPC load must reject"
        );

        // 19. Nested call in yield must NOT clear `sp_reloaded` caller-saved may-taint -> reject.
        let mut yield_call_preserves_taint = build_valid();
        yield_call_preserves_taint[y] = i_type(0x2b, 8, 29, 0); // sw $sp, 0($t0)
        yield_call_preserves_taint[y + 1] = i_type(0x23, 8, 9, 0); // lw $t1, 0($t0) -> sp_reloaded
        yield_call_preserves_taint[y + 2] = jal(nested_va);
        yield_call_preserves_taint[y + 3] = NOP;
        yield_call_preserves_taint[y + 4] = i_type(0x2b, 9, 0, 28); // sw $zero, 28($t1) -> REJECT!
        yield_call_preserves_taint[y + 5] = i_type(0x23, 26, 27, 284);
        yield_call_preserves_taint[y + 6] = MTC0_K1_EPC;
        yield_call_preserves_taint[y + 7] = ERET;
        yield_call_preserves_taint[n] = JR_RA;
        yield_call_preserves_taint[n + 1] = NOP;
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &yield_call_preserves_taint,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "nested call in yield primitive must preserve sp_reloaded may-taint on caller-saved regs"
        );

        // 20. Partial load (`lwl`) into a `$sp`-derived register must NOT erase `sp_direct` -> reject.
        let mut yield_lwl_sp = build_valid();
        yield_lwl_sp[y] = r_type(29, 0, 9, 0x21); // move $t1, $sp -> sp_direct
        yield_lwl_sp[y + 1] = i_type(0x22, 8, 9, 0); // lwl $t1, 0($t0) -> partial merge!
        yield_lwl_sp[y + 2] = i_type(0x2b, 9, 0, 0); // sw $zero, 0($t1) -> REJECT!
        yield_lwl_sp[y + 3] = i_type(0x23, 26, 27, 284);
        yield_lwl_sp[y + 4] = MTC0_K1_EPC;
        yield_lwl_sp[y + 5] = ERET;
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &yield_lwl_sp,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "lwl partial load must not clear sp_direct taint"
        );

        // 21. Nested leaf writing negative offset `-0x1c($a0)` with unchanged `$a0` -> reject.
        let mut nested_neg_store = build_valid();
        nested_neg_store[r + 2] = jal(nested_va);
        nested_neg_store[r + 3] = NOP;
        nested_neg_store[r + 4] = i_type(0x23, 29, 31, 0x1c);
        nested_neg_store[r + 5] = JR_RA;
        nested_neg_store[r + 6] = i_type(0x09, 29, 29, 0x20);
        nested_neg_store[n] = i_type(0x2b, 4, 0, -0x1c); // sw $zero, -0x1c($a0) -> overwrites parent's $ra!
        nested_neg_store[n + 1] = JR_RA;
        nested_neg_store[n + 2] = NOP;
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &nested_neg_store,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "nested leaf writing negative offset through CallerPtr must invalidate parent own_frame"
        );

        // 22. Wrapper joining two distinct `$sp`-derived offsets (`$sp + 0x18` vs `$sp + 0x20`)
        //     and then subtracting `-0x1c` before `jal osRecvMesg` -> reject.
        let mut joined_stack_sub = build_valid();
        joined_stack_sub[w + 8] = i_type(0x04, 16, 0, 4); // beq $s0, $zero, +4 -> w + 13
        joined_stack_sub[w + 9] = NOP;
        joined_stack_sub[w + 10] = i_type(0x09, 29, 4, 0x18); // $a0 = $sp + 0x18
        joined_stack_sub[w + 11] = i_type(0x04, 0, 0, 2); // b +2 -> w + 14
        joined_stack_sub[w + 12] = NOP;
        joined_stack_sub[w + 13] = i_type(0x09, 29, 4, 0x20); // $a0 = $sp + 0x20
        joined_stack_sub[w + 14] = i_type(0x09, 4, 4, -0x1c); // addiu $a0, $a0, -0x1c -> below $sp!
        joined_stack_sub[w + 15] = jal(recv_va);
        joined_stack_sub[w + 16] = NOP;
        joined_stack_sub[w + 17] = i_type(0x23, 29, 31, 0x2c);
        joined_stack_sub[w + 18] = JR_RA;
        joined_stack_sub[w + 19] = i_type(0x09, 29, 29, 0x30);
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &joined_stack_sub,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "joining distinct stack offsets then subtracting before call must reject"
        );

        // 23. Nested returning helper modifying COP0 EPC ($14) after yield established
        //     clean EPC must reject.
        let mut nested_mtc0_epc = build_valid();
        nested_mtc0_epc[y] = i_type(0x23, 26, 27, 284); // lw $k1, 284($k0)
        nested_mtc0_epc[y + 1] = MTC0_K1_EPC; // clean EPC established
        nested_mtc0_epc[y + 2] = jal(nested_va);
        nested_mtc0_epc[y + 3] = NOP;
        nested_mtc0_epc[y + 4] = ERET;
        nested_mtc0_epc[n] = i_type(0x0f, 0, 8, (pi_va >> 16) as i16);
        nested_mtc0_epc[n + 1] = i_type(0x0d, 8, 8, (pi_va & 0xffff) as i16);
        nested_mtc0_epc[n + 2] = MTC0_T0_EPC; // mtc0 $t0, $14
        nested_mtc0_epc[n + 3] = JR_RA;
        nested_mtc0_epc[n + 4] = NOP;
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &nested_mtc0_epc,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "nested helper writing COP0 EPC must reject"
        );

        // 24. Nested helper joining incoming arg `$a0` with a synthesized constant
        //     before storing must mark `may_write_crafted_mem` and reject EPC reload.
        let mut joined_arg_const = build_valid();
        joined_arg_const[y] = jal(nested_va);
        joined_arg_const[y + 1] = NOP;
        joined_arg_const[y + 2] = i_type(0x23, 26, 27, 284);
        joined_arg_const[y + 3] = MTC0_K1_EPC;
        joined_arg_const[y + 4] = ERET;
        joined_arg_const[n] = i_type(0x04, 16, 0, 4); // beq $s0, $zero, +4 -> n + 5
        joined_arg_const[n + 1] = NOP;
        joined_arg_const[n + 2] = r_type(4, 0, 8, 0x21); // $t0 = $a0 (arg)
        joined_arg_const[n + 3] = i_type(0x04, 0, 0, 3); // b +3 -> n + 7
        joined_arg_const[n + 4] = NOP;
        joined_arg_const[n + 5] = i_type(0x0f, 0, 8, (pi_va >> 16) as i16);
        joined_arg_const[n + 6] = i_type(0x0d, 8, 8, (pi_va & 0xffff) as i16);
        joined_arg_const[n + 7] = i_type(0x2b, 4, 8, 0); // sw $t0, 0($a0)
        joined_arg_const[n + 8] = JR_RA;
        joined_arg_const[n + 9] = NOP;
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &joined_arg_const,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "joining incoming arg with synthesized constant before store must poison EPC"
        );

        // 25a/b/c. COP1 (`mtc1` -> `mfc1`) transfer of synthesized value must NOT
        //          acquire safe-store provenance (in yield, in helper, or across call).
        const MTC1_T0_F0: u32 = (0x11 << 26) | (0x04 << 21) | (8 << 16);
        const MFC1_T1_F0: u32 = (0x11 << 26) | (0x00 << 21) | (9 << 16);
        let mut yield_cop1_launder = build_valid();
        yield_cop1_launder[y] = i_type(0x0f, 0, 8, (pi_va >> 16) as i16);
        yield_cop1_launder[y + 1] = i_type(0x0d, 8, 8, (pi_va & 0xffff) as i16);
        yield_cop1_launder[y + 2] = MTC1_T0_F0;
        yield_cop1_launder[y + 3] = MFC1_T1_F0;
        yield_cop1_launder[y + 4] = i_type(0x2b, 26, 9, 284);
        yield_cop1_launder[y + 5] = i_type(0x23, 26, 27, 284);
        yield_cop1_launder[y + 6] = MTC0_K1_EPC;
        yield_cop1_launder[y + 7] = ERET;
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &yield_cop1_launder,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "mtc1/mfc1 laundering of synthesized value in yield must reject"
        );

        let mut helper_cop1_launder = build_valid();
        helper_cop1_launder[y] = jal(nested_va);
        helper_cop1_launder[y + 1] = NOP;
        helper_cop1_launder[y + 2] = i_type(0x23, 26, 27, 284);
        helper_cop1_launder[y + 3] = MTC0_K1_EPC;
        helper_cop1_launder[y + 4] = ERET;
        helper_cop1_launder[n] = i_type(0x0f, 0, 8, (pi_va >> 16) as i16);
        helper_cop1_launder[n + 1] = i_type(0x0d, 8, 8, (pi_va & 0xffff) as i16);
        helper_cop1_launder[n + 2] = MTC1_T0_F0;
        helper_cop1_launder[n + 3] = MFC1_T1_F0;
        helper_cop1_launder[n + 4] = i_type(0x2b, 4, 9, 0);
        helper_cop1_launder[n + 5] = JR_RA;
        helper_cop1_launder[n + 6] = NOP;
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &helper_cop1_launder,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "mtc1/mfc1 laundering in returning helper must poison caller EPC"
        );

        let mut cross_call_cop1_launder = build_valid();
        cross_call_cop1_launder[y] = jal(nested_va);
        cross_call_cop1_launder[y + 1] = NOP;
        cross_call_cop1_launder[y + 2] = MFC1_T1_F0;
        cross_call_cop1_launder[y + 3] = i_type(0x2b, 26, 9, 284);
        cross_call_cop1_launder[y + 4] = i_type(0x23, 26, 27, 284);
        cross_call_cop1_launder[y + 5] = MTC0_K1_EPC;
        cross_call_cop1_launder[y + 6] = ERET;
        cross_call_cop1_launder[n] = i_type(0x0f, 0, 8, (pi_va >> 16) as i16);
        cross_call_cop1_launder[n + 1] = i_type(0x0d, 8, 8, (pi_va & 0xffff) as i16);
        cross_call_cop1_launder[n + 2] = MTC1_T0_F0;
        cross_call_cop1_launder[n + 3] = JR_RA;
        cross_call_cop1_launder[n + 4] = NOP;
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &cross_call_cop1_launder,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "cross-call mtc1 in helper followed by mfc1 in yield must reject"
        );

        // 26. Replacing `ShPoison::SingleBase.saved_global` with a different
        //     clean-loaded pointer must invalidate `saved_global` before reload.
        let mut sh_global_replaced = build_valid();
        sh_global_replaced[y] = i_type(0x0f, 0, 10, 0x800f_u16 as i16); // lui $t2, 0x800f
        sh_global_replaced[y + 1] = i_type(0x23, 10, 26, 0x100); // lw $k0, 0x100($t2) (ptr A)
        sh_global_replaced[y + 2] = i_type(0x23, 10, 11, 0x104); // lw $t3, 0x104($t2) (ptr B)
        sh_global_replaced[y + 3] = i_type(0x09, 0, 8, 4); // li $t0, 4
        sh_global_replaced[y + 4] = i_type(0x29, 26, 8, 284); // sh $t0, 284($k0) (records saved_global=0x800f0100)
        sh_global_replaced[y + 5] = i_type(0x2b, 10, 11, 0x100); // sw $t3, 0x100($t2) (replaces global with ptr B!)
        sh_global_replaced[y + 6] = i_type(0x23, 10, 26, 0x100); // lw $k0, 0x100($t2) (reloads ptr B)
        sh_global_replaced[y + 7] = i_type(0x23, 26, 27, 200); // lw $k1, 200($k0) (different base!)
        sh_global_replaced[y + 8] = MTC0_K1_EPC;
        sh_global_replaced[y + 9] = ERET;
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &sh_global_replaced,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "replacing saved_global with another clean-loaded pointer must invalidate ShPoison base equivalence"
        );

        // 27a. Helper copying `$a0` into `$t0` inside yield primitive followed by
        //      negative-offset store through `$t0` -> reject.
        let mut yield_helper_copies_arg = build_valid();
        yield_helper_copies_arg[y] = jal(nested_va);
        yield_helper_copies_arg[y + 1] = NOP;
        yield_helper_copies_arg[y + 2] = i_type(0x2b, 8, 0, -4); // sw $zero, -4($t0)
        yield_helper_copies_arg[y + 3] = i_type(0x23, 26, 27, 284);
        yield_helper_copies_arg[y + 4] = MTC0_K1_EPC;
        yield_helper_copies_arg[y + 5] = ERET;
        yield_helper_copies_arg[n] = r_type(4, 0, 8, 0x21); // move $t0, $a0
        yield_helper_copies_arg[n + 1] = JR_RA;
        yield_helper_copies_arg[n + 2] = NOP;
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &yield_helper_copies_arg,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "helper copying incoming caller arg into $t0 must preserve caller_arg_tainted"
        );

        // 27b. Two-leaf cross-call pointer mutation: leaf1 decrements `$a0` without
        //      storing, leaf2 stores through `0($a0)` -> must invalidate parent `own_frame`.
        let nested2_va = base + 0x2c0;
        let n2 = ((nested2_va - base) / 4) as usize;
        let mut two_leaf_ptr_mut = build_valid();
        two_leaf_ptr_mut[r + 2] = jal(nested_va);
        two_leaf_ptr_mut[r + 3] = NOP;
        two_leaf_ptr_mut[r + 4] = jal(nested2_va);
        two_leaf_ptr_mut[r + 5] = NOP;
        two_leaf_ptr_mut[r + 6] = i_type(0x23, 29, 31, 0x1c);
        two_leaf_ptr_mut[r + 7] = JR_RA;
        two_leaf_ptr_mut[r + 8] = i_type(0x09, 29, 29, 0x20);
        two_leaf_ptr_mut[n] = i_type(0x09, 4, 4, -0x20); // leaf1: addiu $a0, $a0, -0x20
        two_leaf_ptr_mut[n + 1] = JR_RA;
        two_leaf_ptr_mut[n + 2] = NOP;
        two_leaf_ptr_mut[n2] = i_type(0x2b, 4, 0, 0); // leaf2: sw $zero, 0($a0)
        two_leaf_ptr_mut[n2 + 1] = JR_RA;
        two_leaf_ptr_mut[n2 + 2] = NOP;
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &two_leaf_ptr_mut,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "cross-call pointer decrement in leaf1 followed by store in leaf2 must invalidate parent frame"
        );

        // 28a. Widened-base `lw` reloading an exact `WrapVal::Stack(_)` slot still
        //      resident in `state.stack`, then decrementing before `jal` -> reject.
        let mut widened_base_stack_reload = build_valid();
        widened_base_stack_reload[w + 8] = i_type(0x09, 29, 8, 0x18); // $t0 = $sp + 0x18
        widened_base_stack_reload[w + 9] = i_type(0x2b, 29, 8, 0x18); // sw $t0, 0x18($sp) (exact Stack slot!)
        widened_base_stack_reload[w + 10] = i_type(0x04, 16, 0, 4); // beq $s0, $zero, +4 -> w + 15
        widened_base_stack_reload[w + 11] = NOP;
        widened_base_stack_reload[w + 12] = r_type(29, 0, 9, 0x21); // $t1 = $sp
        widened_base_stack_reload[w + 13] = i_type(0x04, 0, 0, 2); // b +2 -> w + 16
        widened_base_stack_reload[w + 14] = NOP;
        widened_base_stack_reload[w + 15] = r_type(4, 0, 9, 0x21); // $t1 = $a0 (joins to Unknown!)
        widened_base_stack_reload[w + 16] = i_type(0x23, 9, 4, 0x18); // lw $a0, 0x18($t1)
        widened_base_stack_reload[w + 17] = i_type(0x09, 4, 4, -0x1c); // addiu $a0, $a0, -0x1c
        widened_base_stack_reload[w + 18] = jal(recv_va);
        widened_base_stack_reload[w + 19] = NOP;
        widened_base_stack_reload[w + 20] = i_type(0x23, 29, 31, 0x2c);
        widened_base_stack_reload[w + 21] = JR_RA;
        widened_base_stack_reload[w + 22] = i_type(0x09, 29, 29, 0x30);
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &widened_base_stack_reload,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "widened-base lw reloading an exact Stack slot then subtracting must reject"
        );

        // 28b. `lwu` (and `ll`) reloading an exact `WrapVal::Stack(_)` slot then
        //      decrementing before `jal` -> reject.
        for load_op in [0x27u32, 0x30u32] {
            let mut sub_load_stack_reload = build_valid();
            sub_load_stack_reload[w + 8] = i_type(0x09, 29, 8, 0x18); // $t0 = $sp + 0x18
            sub_load_stack_reload[w + 9] = i_type(0x2b, 29, 8, 0x18); // sw $t0, 0x18($sp)
            sub_load_stack_reload[w + 10] = i_type(load_op, 29, 4, 0x18); // lwu/ll $a0, 0x18($sp)
            sub_load_stack_reload[w + 11] = i_type(0x09, 4, 4, -0x1c); // addiu $a0, $a0, -0x1c
            sub_load_stack_reload[w + 12] = jal(recv_va);
            sub_load_stack_reload[w + 13] = NOP;
            sub_load_stack_reload[w + 14] = i_type(0x23, 29, 31, 0x2c);
            sub_load_stack_reload[w + 15] = JR_RA;
            sub_load_stack_reload[w + 16] = i_type(0x09, 29, 29, 0x30);
            assert!(
                infer_pi_start_dma_wrappers_with_context(
                    &sub_load_stack_reload,
                    base,
                    VirtualAddress::new(pi_va),
                    ctx
                )
                .is_empty(),
                "load opcode {load_op:#x} reloading exact Stack slot then subtracting must reject"
            );
        }

        // 29a. Escaped `$sp + 0x18` passed to returning helper `F`, returned in `$v0`,
        //      decremented by `-0x40`, and passed to `osRecvMesg` -> reject.
        let mut escaped_ret_sub = build_valid();
        escaped_ret_sub[w + 8] = i_type(0x09, 29, 4, 0x18); // $a0 = $sp + 0x18
        escaped_ret_sub[w + 9] = jal(nested_va); // F returns $a0 in $v0
        escaped_ret_sub[w + 10] = NOP;
        escaped_ret_sub[w + 11] = i_type(0x09, 2, 4, -0x40); // addiu $a0, $v0, -0x40
        escaped_ret_sub[w + 12] = jal(recv_va);
        escaped_ret_sub[w + 13] = NOP;
        escaped_ret_sub[w + 14] = i_type(0x23, 29, 31, 0x2c);
        escaped_ret_sub[w + 15] = JR_RA;
        escaped_ret_sub[w + 16] = i_type(0x09, 29, 29, 0x30);
        escaped_ret_sub[n] = JR_RA;
        escaped_ret_sub[n + 1] = r_type(4, 0, 2, 0x25); // or $v0, $a0, $zero
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &escaped_ret_sub,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "escaped stack pointer returned via $v0 then decremented before osRecvMesg must reject"
        );

        // 29b. Escaped `$sp + 0x18` stored into stack slot, passed to helper `F`,
        //      returned in `$v0`, loaded via `lw $a0, 0($v0)`, decremented, and passed -> reject.
        let mut escaped_ret_load_sub = build_valid();
        escaped_ret_load_sub[w + 8] = i_type(0x09, 29, 4, 0x18); // $a0 = $sp + 0x18
        escaped_ret_load_sub[w + 9] = i_type(0x2b, 29, 4, 0x18); // sw $a0, 0x18($sp)
        escaped_ret_load_sub[w + 10] = jal(nested_va); // F returns $a0 in $v0
        escaped_ret_load_sub[w + 11] = NOP;
        escaped_ret_load_sub[w + 12] = i_type(0x23, 2, 4, 0); // lw $a0, 0($v0)
        escaped_ret_load_sub[w + 13] = i_type(0x09, 4, 4, -0x40); // addiu $a0, $a0, -0x40
        escaped_ret_load_sub[w + 14] = jal(recv_va);
        escaped_ret_load_sub[w + 15] = NOP;
        escaped_ret_load_sub[w + 16] = i_type(0x23, 29, 31, 0x2c);
        escaped_ret_load_sub[w + 17] = JR_RA;
        escaped_ret_load_sub[w + 18] = i_type(0x09, 29, 29, 0x30);
        escaped_ret_load_sub[n] = JR_RA;
        escaped_ret_load_sub[n + 1] = r_type(4, 0, 2, 0x25); // or $v0, $a0, $zero
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &escaped_ret_load_sub,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "escaped stack pointer reloaded via $v0 then decremented before osRecvMesg must reject"
        );

        // 29c. Escaped `$sp + 0x18` passed to helper `F` that stores `$a0` into a
        //      global slot, then wrapper reloads from that global and decrements -> reject.
        let mut escaped_callee_global_store = build_valid();
        escaped_callee_global_store[w + 8] = i_type(0x09, 29, 4, 0x18); // $a0 = $sp + 0x18
        escaped_callee_global_store[w + 9] = jal(nested_va);
        escaped_callee_global_store[w + 10] = NOP;
        escaped_callee_global_store[w + 11] = i_type(0x0f, 0, 8, 0x800f_u16 as i16);
        escaped_callee_global_store[w + 12] = i_type(0x23, 8, 4, 0x100); // lw $a0, 0x100($t0)
        escaped_callee_global_store[w + 13] = i_type(0x09, 4, 4, -0x40); // addiu $a0, $a0, -0x40
        escaped_callee_global_store[w + 14] = jal(recv_va);
        escaped_callee_global_store[w + 15] = NOP;
        escaped_callee_global_store[w + 16] = i_type(0x23, 29, 31, 0x2c);
        escaped_callee_global_store[w + 17] = JR_RA;
        escaped_callee_global_store[w + 18] = i_type(0x09, 29, 29, 0x30);
        escaped_callee_global_store[n] = i_type(0x0f, 0, 8, 0x800f_u16 as i16);
        escaped_callee_global_store[n + 1] = i_type(0x2b, 8, 4, 0x100); // sw $a0, 0x100($t0)
        escaped_callee_global_store[n + 2] = JR_RA;
        escaped_callee_global_store[n + 3] = NOP;
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &escaped_callee_global_store,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "callee storing escaped stack pointer to global then wrapper reloading and decrementing must reject"
        );

        // 30. Yield reloads `$sp` into callee-saved `$s0`, calls helper `H` that copies
        //     `$s0` into `$v0`, and stores through `0x1c($v0)` before clean `eret` -> reject.
        let mut yield_callee_saved_sp_copy = build_valid();
        yield_callee_saved_sp_copy[y] = i_type(0x3f, 5, 29, 240); // sd $sp, 240($a1)
        yield_callee_saved_sp_copy[y + 1] = i_type(0x23, 5, 16, 240); // lw $s0, 240($a1)
        yield_callee_saved_sp_copy[y + 2] = jal(nested_va); // H copies $s0 -> $v0
        yield_callee_saved_sp_copy[y + 3] = NOP;
        yield_callee_saved_sp_copy[y + 4] = i_type(0x2b, 2, 0, 0x1c); // sw $zero, 0x1c($v0)
        yield_callee_saved_sp_copy[y + 5] = i_type(0x23, 26, 27, 284);
        yield_callee_saved_sp_copy[y + 6] = MTC0_K1_EPC;
        yield_callee_saved_sp_copy[y + 7] = ERET;
        yield_callee_saved_sp_copy[n] = JR_RA;
        yield_callee_saved_sp_copy[n + 1] = r_type(16, 0, 2, 0x25); // or $v0, $s0, $zero
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &yield_callee_saved_sp_copy,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "yield reloading $sp into callee-saved $s0 across nested helper call must reject"
        );

        // 31a. Wrapper puts `$sp + 0x18` into `$s1`; `recv` decrements `$s1`, stores to
        //      `0($a1)`, reloads via `lw $t0, 0($a1)`, and writes `0x1c($t0)` -> reject.
        let mut callee_s1_launder = build_valid();
        callee_s1_launder[w + 8] = i_type(0x09, 29, 17, 0x18); // $s1 = $sp + 0x18
        callee_s1_launder[w + 9] = i_type(0x09, 29, 4, 0x18); // $a0 = $sp + 0x18
        callee_s1_launder[w + 10] = jal(recv_va);
        callee_s1_launder[w + 11] = NOP;
        callee_s1_launder[w + 12] = i_type(0x23, 29, 31, 0x2c);
        callee_s1_launder[w + 13] = JR_RA;
        callee_s1_launder[w + 14] = i_type(0x09, 29, 29, 0x30);
        callee_s1_launder[r + 2] = i_type(0x09, 17, 8, -0x40); // addiu $t0, $s1, -0x40
        callee_s1_launder[r + 3] = i_type(0x2b, 5, 8, 0); // sw $t0, 0($a1)
        callee_s1_launder[r + 4] = i_type(0x23, 5, 8, 0); // lw $t0, 0($a1)
        callee_s1_launder[r + 5] = i_type(0x2b, 8, 0, 0x1c); // sw $zero, 0x1c($t0)
        callee_s1_launder[r + 6] = i_type(0x23, 29, 31, 0x1c);
        callee_s1_launder[r + 7] = JR_RA;
        callee_s1_launder[r + 8] = i_type(0x09, 29, 29, 0x20);
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &callee_s1_launder,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "callee reading live $s1 stack pointer and laundering through memory must reject"
        );

        // 31b. `recv` loads an unknown pointer from `4($a1)`, decrements it, stores to
        //      `0($a1)`, reloads via `lw $t0, 0($a1)`, and writes `0x1c($t0)` -> reject.
        let mut callee_mem_launder = build_valid();
        callee_mem_launder[r + 2] = i_type(0x23, 5, 8, 4); // lw $t0, 4($a1)
        callee_mem_launder[r + 3] = i_type(0x09, 8, 8, -0x40); // addiu $t0, $t0, -0x40
        callee_mem_launder[r + 4] = i_type(0x2b, 5, 8, 0); // sw $t0, 0($a1)
        callee_mem_launder[r + 5] = i_type(0x23, 5, 8, 0); // lw $t0, 0($a1)
        callee_mem_launder[r + 6] = i_type(0x2b, 8, 0, 0x1c); // sw $zero, 0x1c($t0)
        callee_mem_launder[r + 7] = i_type(0x23, 29, 31, 0x1c);
        callee_mem_launder[r + 8] = JR_RA;
        callee_mem_launder[r + 9] = i_type(0x09, 29, 29, 0x20);
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &callee_mem_launder,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "callee laundering decremented loaded pointer through memory store/reload must reject"
        );

        // 32a. Helper stores `$a0 + 8` into o32 home area `0($sp)`, wrapper reloads
        //      `0($sp)` and subtracts `-0x44` before `osRecvMesg` -> reject.
        let mut home_area_arg_launder = build_valid();
        home_area_arg_launder[w + 8] = i_type(0x09, 29, 4, 0x18); // $a0 = $sp + 0x18
        home_area_arg_launder[w + 9] = jal(nested_va);
        home_area_arg_launder[w + 10] = NOP;
        home_area_arg_launder[w + 11] = i_type(0x23, 29, 4, 0); // lw $a0, 0($sp)
        home_area_arg_launder[w + 12] = i_type(0x09, 4, 4, -0x44); // addiu $a0, $a0, -0x44
        home_area_arg_launder[w + 13] = jal(recv_va);
        home_area_arg_launder[w + 14] = NOP;
        home_area_arg_launder[w + 15] = i_type(0x23, 29, 31, 0x2c);
        home_area_arg_launder[w + 16] = JR_RA;
        home_area_arg_launder[w + 17] = i_type(0x09, 29, 29, 0x30);
        home_area_arg_launder[n] = i_type(0x09, 4, 8, 8); // addiu $t0, $a0, 8
        home_area_arg_launder[n + 1] = JR_RA;
        home_area_arg_launder[n + 2] = i_type(0x2b, 29, 8, 0); // sw $t0, 0($sp)
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &home_area_arg_launder,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "helper writing escaped stack pointer into o32 home area 0($sp) must reject"
        );

        // 32b. Wrapper puts `$sp + 0x18` in `$s1`; helper writes `$s1` to `0($sp)`;
        //      wrapper reloads `0($sp)` and subtracts `-0x44` -> reject.
        let mut home_area_s1_launder = build_valid();
        home_area_s1_launder[w + 8] = i_type(0x09, 29, 17, 0x18); // $s1 = $sp + 0x18
        home_area_s1_launder[w + 9] = jal(nested_va);
        home_area_s1_launder[w + 10] = NOP;
        home_area_s1_launder[w + 11] = i_type(0x23, 29, 4, 0); // lw $a0, 0($sp)
        home_area_s1_launder[w + 12] = i_type(0x09, 4, 4, -0x44);
        home_area_s1_launder[w + 13] = jal(recv_va);
        home_area_s1_launder[w + 14] = NOP;
        home_area_s1_launder[w + 15] = i_type(0x23, 29, 31, 0x2c);
        home_area_s1_launder[w + 16] = JR_RA;
        home_area_s1_launder[w + 17] = i_type(0x09, 29, 29, 0x30);
        home_area_s1_launder[n] = JR_RA;
        home_area_s1_launder[n + 1] = i_type(0x2b, 29, 17, 0); // sw $s1, 0($sp)
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &home_area_s1_launder,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "helper writing incoming $s1 stack pointer into o32 home area 0($sp) must reject"
        );

        // 32c. Wrapper puts `$sp + 0x18` in `$gp`; helper writes `$gp` to global
        //      `0x800f0100`; wrapper reloads that global and subtracts `-0x44` -> reject.
        let mut global_gp_launder = build_valid();
        global_gp_launder[w + 8] = i_type(0x09, 29, 28, 0x18); // $gp = $sp + 0x18
        global_gp_launder[w + 9] = jal(nested_va);
        global_gp_launder[w + 10] = NOP;
        global_gp_launder[w + 11] = i_type(0x0f, 0, 8, 0x800f_u16 as i16);
        global_gp_launder[w + 12] = i_type(0x23, 8, 4, 0x100); // lw $a0, 0x100($t0)
        global_gp_launder[w + 13] = i_type(0x09, 4, 4, -0x44);
        global_gp_launder[w + 14] = jal(recv_va);
        global_gp_launder[w + 15] = NOP;
        global_gp_launder[w + 16] = i_type(0x23, 29, 31, 0x2c);
        global_gp_launder[w + 17] = JR_RA;
        global_gp_launder[w + 18] = i_type(0x09, 29, 29, 0x30);
        global_gp_launder[n] = i_type(0x0f, 0, 8, 0x800f_u16 as i16);
        global_gp_launder[n + 1] = i_type(0x2b, 8, 28, 0x100); // sw $gp, 0x100($t0)
        global_gp_launder[n + 2] = JR_RA;
        global_gp_launder[n + 3] = NOP;
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &global_gp_launder,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "helper storing $gp stack pointer to global then wrapper reloading and decrementing must reject"
        );

        // 32d. Callee raises `$sp` above entry (`addiu $sp, $sp, +0x10`) before
        //      calling a nested leaf that writes `sw $zero, 0($sp)` into the
        //      wrapper's preserved local `[cur_sp+0x10, cur_sp+0x14)` -> reject.
        let mut raised_sp_nested_call = build_valid();
        raised_sp_nested_call[w + 8] = jal(nested_va);
        raised_sp_nested_call[w + 9] = NOP;
        raised_sp_nested_call[w + 10] = i_type(0x23, 29, 31, 0x2c);
        raised_sp_nested_call[w + 11] = JR_RA;
        raised_sp_nested_call[w + 12] = i_type(0x09, 29, 29, 0x30);
        raised_sp_nested_call[n] = i_type(0x09, 29, 29, -0x10);
        raised_sp_nested_call[n + 1] = i_type(0x2b, 29, 31, 0x0c);
        raised_sp_nested_call[n + 2] = i_type(0x09, 29, 29, 0x20); // $sp = entry + 0x10!
        raised_sp_nested_call[n + 3] = jal(nested2_va);
        raised_sp_nested_call[n + 4] = NOP;
        raised_sp_nested_call[n + 5] = i_type(0x09, 29, 29, -0x20);
        raised_sp_nested_call[n + 6] = i_type(0x23, 29, 31, 0x0c);
        raised_sp_nested_call[n + 7] = JR_RA;
        raised_sp_nested_call[n + 8] = i_type(0x09, 29, 29, 0x10);
        raised_sp_nested_call[n2] = JR_RA;
        raised_sp_nested_call[n2 + 1] = i_type(0x2b, 29, 0, 0); // sw $zero, 0($sp)
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &raised_sp_nested_call,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "callee raising $sp above entry before nested call must reject"
        );

        // 32e. Escaped `osPiStartDma` call may spill `$a0 = &ioMesg` into its
        //      o32 home area `[cur_sp, cur_sp + 0x1c)`; reloading `0($sp)` and
        //      subtracting `-0x44` before `osRecvMesg` must reject.
        let mut dma_home_area_reload = build_valid();
        dma_home_area_reload[w + 5] = i_type(0x09, 29, 4, 0x18); // $a0 = &ioMesg ($sp + 0x18)
        dma_home_area_reload[w + 6] = jal(pi_va);
        dma_home_area_reload[w + 7] = r_type(0, 0, 6, 0x21); // $a2 = 0 (OS_READ) in delay slot
        dma_home_area_reload[w + 8] = i_type(0x23, 29, 4, 0); // lw $a0, 0($sp) (DMA home area!)
        dma_home_area_reload[w + 9] = i_type(0x09, 4, 4, -0x44); // addiu $a0, $a0, -0x44
        dma_home_area_reload[w + 10] = jal(recv_va);
        dma_home_area_reload[w + 11] = NOP;
        dma_home_area_reload[w + 12] = i_type(0x23, 29, 31, 0x2c);
        dma_home_area_reload[w + 13] = JR_RA;
        dma_home_area_reload[w + 14] = i_type(0x09, 29, 29, 0x30);
        assert!(
            infer_pi_start_dma_wrappers_with_context(
                &dma_home_area_reload,
                base,
                VirtualAddress::new(pi_va),
                ctx
            )
            .is_empty(),
            "reloading osPiStartDma home-area slot 0($sp) and subtracting before osRecvMesg must reject"
        );
    }

    #[test]
    fn level2_section_loader_wrapper_with_bzero_admits_and_rejects_nonzero_helper() {
        let base = 0x8000_0400u32;
        let mut words = vec![NOP; 0x300];
        let pi_idx = 0x200usize;
        let pi_va = base + (pi_idx as u32) * 4;
        let bzero_idx = 0x180usize;
        let bzero_va = base + (bzero_idx as u32) * 4;
        let l1_idx = 0x80usize;
        let l1_va = base + (l1_idx as u32) * 4;
        let l2_idx = 0x100usize;
        let l2_va = base + (l2_idx as u32) * 4;

        // Verified Level-1 wrapper(dev=$a0, dram=$a1, size=$a2) -> osPiStartDma
        let l1 = [
            i_type(0x09, 29, 29, -0x30),
            i_type(0x2b, 29, 31, 0x2c),
            i_type(0x2b, 29, 5, 0x10), // dram
            i_type(0x2b, 29, 6, 0x14), // size
            r_type(4, 0, 7, 0x21),     // dev -> $a3
            i_type(0x09, 29, 4, 0x18), // &mb
            r_type(0, 0, 5, 0x21),     // pri = 0
            r_type(0, 0, 6, 0x21),     // OS_READ = 0
            jal(pi_va),
            NOP,
            i_type(0x23, 29, 31, 0x2c),
            JR_RA,
            i_type(0x09, 29, 29, 0x30),
        ];
        words[l1_idx..l1_idx + l1.len()].copy_from_slice(&l1);

        // Zero-fill leaf (bzero): only stores `$zero`.
        let bzero = [
            i_type(0x2b, 4, 0, 0), // sw $zero, 0($a0)
            JR_RA,
            NOP,
        ];
        words[bzero_idx..bzero_idx + bzero.len()].copy_from_slice(&bzero);

        // Level-2 wrapper(rom_start=$a0, rom_end=$a1, dram=$a2, bss=$a3):
        // calls bzero(bss, 0x10), then calls L1(rom_start, dram, rom_end - rom_start).
        let l2 = [
            i_type(0x09, 29, 29, -0x28),
            i_type(0x2b, 29, 31, 0x24),
            i_type(0x2b, 29, 16, 0x18), // save $s0
            i_type(0x2b, 29, 17, 0x1c), // save $s1
            i_type(0x2b, 29, 18, 0x20), // save $s2
            r_type(4, 0, 16, 0x21),     // $s0 = rom_start ($a0)
            r_type(5, 0, 17, 0x21),     // $s1 = rom_end ($a1)
            r_type(6, 0, 18, 0x21),     // $s2 = dram ($a2)
            r_type(7, 0, 4, 0x21),      // $a0 = bss ($a3)
            jal(bzero_va),
            i_type(0x09, 0, 5, 0x10),
            r_type(16, 0, 4, 0x21),     // $a0 = rom_start
            r_type(18, 0, 5, 0x21),     // $a1 = dram
            r_type(17, 16, 6, 0x23),    // $a2 = rom_end - rom_start
            jal(l1_va),
            NOP,
            i_type(0x23, 29, 16, 0x18),
            i_type(0x23, 29, 17, 0x1c),
            i_type(0x23, 29, 18, 0x20),
            i_type(0x23, 29, 31, 0x24),
            JR_RA,
            i_type(0x09, 29, 29, 0x28),
        ];
        words[l2_idx..l2_idx + l2.len()].copy_from_slice(&l2);
        words[pi_idx] = JR_RA;
        // Direct caller so `l2_va` enters the candidate caller index.
        words[0] = jal(l2_va);
        words[1] = NOP;
        words[2] = JR_RA;

        let inferred = infer_pi_start_dma_wrappers_with_context(
            &words,
            base,
            VirtualAddress::new(pi_va),
            DmaWrapperContext::default(),
        );
        let found_l2 = inferred
            .iter()
            .find(|w| w.entry_va == l2_va)
            .expect("2-level section-loader wrapper over verified L1 + bzero must admit");
        assert!(found_l2.size_is_end);
        assert_eq!(found_l2.device_register, 4);
        assert_eq!(found_l2.size_register, 5);
        assert_eq!(found_l2.dram_register, 6);

        // Negative: helper storing a non-zero register (`sw $a1, 0($a0)`) is NOT a
        // zero-fill leaf, so the L2 wrapper must fail closed.
        let mut bad = words.clone();
        bad[bzero_idx] = i_type(0x2b, 4, 5, 0); // sw $a1, 0($a0)
        let bad_inferred = infer_pi_start_dma_wrappers_with_context(
            &bad,
            base,
            VirtualAddress::new(pi_va),
            DmaWrapperContext::default(),
        );
        assert!(
            !bad_inferred.iter().any(|w| w.entry_va == l2_va),
            "helper with non-zero store must reject L2 wrapper"
        );

        // Negative 2: zero-fill leaf writing a callee-saved register (`$s0`) must reject.
        let mut bad_callee_saved = words.clone();
        bad_callee_saved[bzero_idx + 2] = i_type(0x09, 0, 16, 1); // delay: addiu $s0, $zero, 1
        let bad_cs_inferred = infer_pi_start_dma_wrappers_with_context(
            &bad_callee_saved,
            base,
            VirtualAddress::new(pi_va),
            DmaWrapperContext::default(),
        );
        assert!(
            !bad_cs_inferred.iter().any(|w| w.entry_va == l2_va),
            "zero-fill leaf clobbering callee-saved $s0 must reject L2 wrapper"
        );
    }

    #[test]
    fn wave4a_straight_pi_wrappers_admit_bss_tail_flag_guard_and_align_hang() {
        let base = 0x8000_0400u32;
        let pi_va = base + 0x040;
        let recv_va = base + 0x060;
        let hang_va = base + 0x080;
        let ret_helper_va = base + 0x0a0;
        let w_bss_va = base + 0x100;
        let w_flag_va = base + 0x200;
        let w_align_va = base + 0x300;

        let mut words = vec![NOP; 0x160];
        let idx = |va: u32| ((va - base) / 4) as usize;
        words[idx(pi_va)] = JR_RA;
        words[idx(recv_va)] = 0x4200_0018; // eret: routes through known-recv straight-line verifier
        // Pure infinite hang (`j hang_va; nop`).
        words[idx(hang_va)] = (0x02 << 26) | ((hang_va >> 2) & 0x03ff_ffff);
        words[idx(hang_va) + 1] = NOP;
        // Returning helper that writes unknown memory (NOT a pure leaf or hang!).
        words[idx(ret_helper_va)] = i_type(0x2b, 4, 5, 0);
        words[idx(ret_helper_va) + 1] = JR_RA;
        words[idx(ret_helper_va) + 2] = NOP;

        let ctx = DmaWrapperContext {
            os_recv_mesg: Some(VirtualAddress::new(recv_va)),
            os_start_thread: None,
        };

        // 1. Straight-line end-start + post-DMA `.bss` zero-fill tail (backedge to delay slot).
        let build_bss = |zero_from_dram_start: bool, nonzero_store: bool| -> Vec<u32> {
            let mut w = vec![
                i_type(0x09, 29, 29, -48),
                i_type(0x2b, 29, 31, 44),
                i_type(0x2b, 29, 16, 40),
                i_type(0x2b, 29, 4, 48), // rom_start
                i_type(0x2b, 29, 5, 52), // rom_end
                i_type(0x2b, 29, 6, 56), // dram
                r_type(7, 0, 16, 0x25),  // $s0 = bss_end
                i_type(0x23, 29, 7, 48), // $a3 = rom_start
                i_type(0x23, 29, 15, 52), // $t7 = rom_end
                i_type(0x23, 29, 14, 56), // $t6 = dram
                r_type(15, 7, 24, 0x23), // $t8 = rom_end - rom_start
                i_type(0x2b, 29, 24, 20),
                r_type(0, 0, 6, 0x25), // $a2 = OS_READ
                jal(pi_va),
                i_type(0x2b, 29, 14, 16), // 16($sp) = dram
                jal(recv_va),
                i_type(0x09, 0, 6, 1), // OS_MESG_BLOCK
                i_type(0x23, 29, 8, 52), // rom_end
                i_type(0x23, 29, 9, 56), // dram
                i_type(0x23, 29, 11, 48), // rom_start
                r_type(8, 9, 10, 0x21), // rom_end + dram
            ];
            if zero_from_dram_start {
                w.push(r_type(9, 0, 2, 0x21)); // BUG: starts at `dram`, overwriting DMA'd code!
            } else {
                w.push(r_type(10, 11, 2, 0x23)); // $v0 = dram + (rom_end - rom_start)
            }
            w.extend_from_slice(&[
                r_type(2, 16, 1, 0x2b), // sltu $at, $v0, $s0
                i_type(0x04, 1, 0, 4),  // beq $at, $0, epilogue
                i_type(0x09, 2, 2, 4),  // delay slot AND loop header!
                r_type(2, 16, 1, 0x2b), // sltu $at, $v0, $s0
                i_type(0x05, 1, 0, -3), // bne $at, $0, loop_hdr
                if nonzero_store {
                    i_type(0x2b, 2, 16, -4) // BUG: sw $s0, -4($v0)
                } else {
                    i_type(0x2b, 2, 0, -4) // sw $0, -4($v0)
                },
                i_type(0x23, 29, 31, 44),
                i_type(0x23, 29, 16, 40),
                JR_RA,
                i_type(0x09, 29, 29, 48),
            ]);
            w
        };

        // 2. Straight-line end-start + `$a3 == 0` blocking `osRecvMesg` guard.
        let w_flag = [
            i_type(0x09, 29, 29, -40),
            i_type(0x2b, 29, 31, 36),
            r_type(4, 0, 16, 0x21), // $s0 = rom_start
            r_type(6, 0, 17, 0x21), // $s1 = dram
            r_type(5, 16, 18, 0x23), // $s2 = rom_end - rom_start
            r_type(7, 0, 19, 0x21), // $s3 = flag ($a3)
            r_type(0, 0, 6, 0x21), // $a2 = 0 (OS_READ)
            r_type(16, 0, 7, 0x21), // $a3 = rom_start
            i_type(0x2b, 29, 17, 16), // 16($sp) = dram
            jal(pi_va),
            i_type(0x2b, 29, 18, 20), // 20($sp) = size
            i_type(0x05, 19, 0, 3), // bne $s3, $0, noblock
            NOP,
            (0x02 << 26) | (((w_flag_va + 16 * 4) >> 2) & 0x03ff_ffff), // j recv
            i_type(0x09, 0, 6, 1), // OS_MESG_BLOCK
            r_type(0, 0, 6, 0x21), // noblock: $a2 = 0
            jal(recv_va),
            NOP,
            i_type(0x23, 29, 31, 36),
            JR_RA,
            i_type(0x09, 29, 29, 40),
        ];

        // 3. Straight-line alignment-assert guard calling pure infinite hang.
        let build_align = |assert_target: u32| -> Vec<u32> {
            vec![
                i_type(0x09, 29, 29, -40),
                i_type(0x2b, 29, 31, 36),
                r_type(4, 0, 16, 0x21), // $s0 = dram
                r_type(5, 0, 17, 0x21), // $s1 = dev
                r_type(6, 0, 18, 0x21), // $s2 = size
                i_type(0x0c, 16, 2, 7), // andi $v0, $s0, 7
                i_type(0x04, 2, 0, 3),  // beq $v0, $0, ok
                NOP,
                jal(assert_target),
                NOP,
                r_type(0, 0, 6, 0x21),  // $a2 = 0
                r_type(17, 0, 7, 0x21), // $a3 = dev
                i_type(0x2b, 29, 16, 16),
                jal(pi_va),
                i_type(0x2b, 29, 18, 20),
                jal(recv_va),
                i_type(0x09, 0, 6, 1),
                i_type(0x23, 29, 31, 36),
                JR_RA,
                i_type(0x09, 29, 29, 40),
            ]
        };

        let bss_ok = build_bss(false, false);
        words[idx(w_bss_va)..idx(w_bss_va) + bss_ok.len()].copy_from_slice(&bss_ok);
        words[idx(w_flag_va)..idx(w_flag_va) + w_flag.len()].copy_from_slice(&w_flag);
        let align_ok = build_align(hang_va);
        words[idx(w_align_va)..idx(w_align_va) + align_ok.len()].copy_from_slice(&align_ok);
        words[0] = jal(w_bss_va);
        words[2] = jal(w_flag_va);
        words[4] = jal(w_align_va);
        words[6] = JR_RA;

        let inferred = infer_pi_start_dma_wrappers_with_context(
            &words,
            base,
            VirtualAddress::new(pi_va),
            ctx,
        );
        let f_bss = inferred.iter().find(|w| w.entry_va == w_bss_va).expect("bss wrapper");
        assert!(f_bss.size_is_end && !f_bss.chunked);
        assert_eq!((f_bss.device_register, f_bss.size_register, f_bss.dram_register), (4, 5, 6));

        let f_flag = inferred.iter().find(|w| w.entry_va == w_flag_va).expect("flag wrapper");
        assert!(f_flag.size_is_end && f_flag.required_zero_arg == Some(7));

        let f_align = inferred.iter().find(|w| w.entry_va == w_align_va).expect("align wrapper");
        assert_eq!(f_align.required_align_mask, 7);

        // Negatives: zeroing from `dram` start, non-zero store in `.bss` loop, or returning assert helper MUST fail closed!
        let mut bad1 = words.clone();
        let bss_bad_start = build_bss(true, false);
        bad1[idx(w_bss_va)..idx(w_bss_va) + bss_bad_start.len()].copy_from_slice(&bss_bad_start);
        assert!(
            !infer_pi_start_dma_wrappers_with_context(&bad1, base, VirtualAddress::new(pi_va), ctx)
                .iter()
                .any(|w| w.entry_va == w_bss_va),
            "post-DMA zero-fill starting at dram instead of dram+size must fail closed"
        );

        let mut bad2 = words.clone();
        let bss_bad_nz = build_bss(false, true);
        bad2[idx(w_bss_va)..idx(w_bss_va) + bss_bad_nz.len()].copy_from_slice(&bss_bad_nz);
        assert!(
            !infer_pi_start_dma_wrappers_with_context(&bad2, base, VirtualAddress::new(pi_va), ctx)
                .iter()
                .any(|w| w.entry_va == w_bss_va),
            "post-DMA loop storing non-zero register must fail closed"
        );

        let mut bad3 = words.clone();
        let align_bad = build_align(ret_helper_va);
        bad3[idx(w_align_va)..idx(w_align_va) + align_bad.len()].copy_from_slice(&align_bad);
        assert!(
            !infer_pi_start_dma_wrappers_with_context(&bad3, base, VirtualAddress::new(pi_va), ctx)
                .iter()
                .any(|w| w.entry_va == w_align_va),
            "alignment guard calling returning helper instead of non-returning hang must fail closed"
        );
    }

    #[test]
    fn wave4a_chunked_pi_inductive_verifier_positive_and_adversarial_negatives() {
        let base = 0x8000_0400u32;
        let pi_va = base + 0x040;
        let recv_va = base + 0x060;
        let unverified_va = base + 0x080;
        let w_va = base + 0x100;

        #[derive(Clone, Copy)]
        enum Case {
            ValidHeaderSltiu,
            ValidEntryAndBackedgeSltiu,
            PostRecvRomGap,
            PostRecvDramGap,
            SkippedHalfDoubleSub,
            EntryOnlySltiuNopBackedge,
            MismatchedHeaderSltiuDst,
            MutatedLoopCarriedDirection,
            PiStatusBadWrite,
            UnknownAddrStore,
            UnverifiedHelperCall,
        }

        let run_reg_case = |case: Case| -> bool {
            let mut words = vec![NOP; 0x120];
            let idx = |va: u32| ((va - base) / 4) as usize;
            words[idx(pi_va)] = JR_RA;
            // Realistic `osRecvMesg` body that `verify_wrapper_candidate` cannot
            // inline-prove without scheduler context, routing through `verify_chunked_pi_wrapper`.
            words[idx(recv_va)] = 0x4200_0018; // eret
            words[idx(unverified_va)] = i_type(0x2b, 4, 5, 0); // sw $a1, 0($a0)
            words[idx(unverified_va) + 1] = JR_RA;

            let sltiu_v0 = i_type(0x0b, 18, 2, 0x1001); // sltiu $v0, $s2, 0x1001
            let sltiu_v1 = i_type(0x0b, 18, 3, 0x1001); // sltiu $v1, $s2, 0x1001 (wrong dst!)

            let mut body = vec![
                i_type(0x09, 29, 29, -48),
                i_type(0x2b, 29, 31, 44),
                r_type(4, 0, 16, 0x21), // $s0 = dev
                r_type(5, 0, 17, 0x21), // $s1 = dram
                r_type(6, 0, 18, 0x21), // $s2 = rem
                r_type(0, 0, 20, 0x21), // $s4 = 0 (cached OS_READ)
            ];
            let zero_br = body.len();
            body.push(NOP); // patched beq $s2, $0, epilogue
            body.push(match case {
                Case::ValidEntryAndBackedgeSltiu
                | Case::EntryOnlySltiuNopBackedge
                | Case::MismatchedHeaderSltiuDst => sltiu_v0,
                _ => NOP,
            });
            let loop_head = body.len();
            match case {
                Case::ValidEntryAndBackedgeSltiu | Case::EntryOnlySltiuNopBackedge => {}
                Case::MismatchedHeaderSltiuDst => body.push(sltiu_v1),
                _ => body.push(sltiu_v0),
            }
            body.extend_from_slice(&[
                i_type(0x05, 2, 0, 2), // bne $v0, $0, +2
                r_type(18, 0, 19, 0x21), // delay: $s3 = $s2
                i_type(0x09, 0, 19, 0x1000), // $s3 = 0x1000
                r_type(20, 0, 6, 0x21), // $a2 = $s4 (cached OS_READ)
                r_type(16, 0, 7, 0x21), // $a3 = dev
                i_type(0x2b, 29, 17, 16), // 16($sp) = dram
                jal(pi_va),
                i_type(0x2b, 29, 19, 20), // 20($sp) = chunk
                jal(recv_va),
                i_type(0x09, 0, 6, 1), // OS_MESG_BLOCK
                r_type(16, 19, 16, 0x21), // dev += chunk
                r_type(17, 19, 17, 0x21), // dram += chunk
                r_type(18, 19, 18, 0x23), // rem -= chunk
            ]);
            match case {
                Case::PostRecvRomGap => body.push(i_type(0x09, 16, 16, 4)),
                Case::PostRecvDramGap => body.push(i_type(0x09, 17, 17, 4)),
                Case::SkippedHalfDoubleSub => body.push(r_type(18, 19, 18, 0x23)),
                Case::MutatedLoopCarriedDirection => body.push(i_type(0x09, 0, 20, 1)),
                Case::PiStatusBadWrite => {
                    body.push(i_type(0x0f, 0, 8, -23456)); // lui $t0, 0xa460
                    body.push(i_type(0x09, 0, 9, 1)); // $t1 = 1 (!= PI_CLR_INTR=2)
                    body.push(i_type(0x2b, 8, 9, 0x10)); // sw $t1, 0x10($t0)
                }
                Case::UnknownAddrStore => {
                    body.push(i_type(0x2b, 12, 0, 0)); // sw $0, 0($t4) (unknown base!)
                }
                Case::UnverifiedHelperCall => {
                    body.push(jal(unverified_va));
                    body.push(NOP);
                }
                Case::ValidHeaderSltiu
                | Case::ValidEntryAndBackedgeSltiu
                | Case::EntryOnlySltiuNopBackedge
                | Case::MismatchedHeaderSltiuDst => {}
            }
            let back_idx = body.len();
            let back_disp = (loop_head as isize - (back_idx as isize + 1)) as i16;
            body.push(i_type(0x05, 18, 0, back_disp)); // bne $s2, $0, loop_head
            body.push(match case {
                Case::ValidEntryAndBackedgeSltiu => sltiu_v0,
                _ => NOP,
            });
            let epi_idx = body.len();
            body[zero_br] = i_type(0x04, 18, 0, (epi_idx as isize - (zero_br as isize + 1)) as i16);
            body.extend_from_slice(&[
                i_type(0x23, 29, 31, 44),
                JR_RA,
                i_type(0x09, 29, 29, 48),
            ]);
            words[idx(w_va)..idx(w_va) + body.len()].copy_from_slice(&body);
            words[0] = jal(w_va);
            words[2] = JR_RA;

            let ctx = DmaWrapperContext {
                os_recv_mesg: Some(VirtualAddress::new(recv_va)),
                os_start_thread: None,
            };
            infer_pi_start_dma_wrappers_with_context(&words, base, VirtualAddress::new(pi_va), ctx)
                .iter()
                .any(|w| w.entry_va == w_va && w.chunked)
        };

        assert!(run_reg_case(Case::ValidHeaderSltiu), "header sltiu loop must admit");
        assert!(run_reg_case(Case::ValidEntryAndBackedgeSltiu), "entry+backedge sltiu loop must admit");
        assert!(!run_reg_case(Case::PostRecvRomGap), "post-osRecvMesg ROM gap must reject");
        assert!(!run_reg_case(Case::PostRecvDramGap), "post-osRecvMesg RDRAM gap must reject");
        assert!(!run_reg_case(Case::SkippedHalfDoubleSub), "double rem reduction must reject");
        assert!(!run_reg_case(Case::EntryOnlySltiuNopBackedge), "entry-only sltiu + NOP backedge must reject");
        assert!(!run_reg_case(Case::MismatchedHeaderSltiuDst), "mismatched header sltiu dst reg must reject");
        assert!(!run_reg_case(Case::MutatedLoopCarriedDirection), "mutated loop-carried direction reg must reject");
        assert!(!run_reg_case(Case::PiStatusBadWrite), "PI_STATUS write != 2 inside loop must reject");
        assert!(!run_reg_case(Case::UnknownAddrStore), "unknown-address store inside loop must reject");
        assert!(!run_reg_case(Case::UnverifiedHelperCall), "unverified helper call inside loop must reject");
    }

    #[test]
    fn wave4a_chunked_pi_stack_spilled_beql_and_fixed_plus_rem() {
        let base = 0x8000_0400u32;
        let pi_va = base + 0x040;
        let recv_va = base + 0x060;
        let w_beql_va = base + 0x100;
        let w_fixed_va = base + 0x240;

        let ctx = DmaWrapperContext {
            os_recv_mesg: Some(VirtualAddress::new(recv_va)),
            os_start_thread: None,
        };
        let idx = |va: u32| ((va - base) / 4) as usize;

        // 1. IDO -O0 stack-spilled `beql` clamp loop (valid vs mutated spilled constant).
        let run_beql = |mutate_spilled_const: bool| -> bool {
            let mut words = vec![NOP; 0x160];
            words[idx(pi_va)] = JR_RA;
            words[idx(recv_va)] = JR_RA;
            let mut body = vec![
                i_type(0x09, 29, 29, -112),
                i_type(0x2b, 29, 31, 108),
                i_type(0x2b, 29, 30, 104),
                i_type(0x2b, 29, 4, 84),  // dram -> 84($sp)
                i_type(0x2b, 29, 5, 92),  // dev  -> 92($sp)
                i_type(0x2b, 29, 6, 100), // rem  -> 100($sp)
                i_type(0x2b, 29, 0, 88),  // cached direction=0 -> 88($sp)
                i_type(0x23, 29, 3, 100), // lw $v1, 100($sp)
            ];
            let zero_br = body.len();
            body.push(NOP);
            body.push(NOP);
            let loop_head = body.len();
            body.extend_from_slice(&[
                i_type(0x23, 29, 30, 100), // lw $fp, 100($sp)
                r_type(30, 0, 3, 0x21),    // $v1 = $fp
                i_type(0x0b, 3, 2, 0x4001), // sltiu $v0, $v1, 0x4001
                i_type(0x14, 2, 0, 1),      // beql $v0, $0, +1
                i_type(0x09, 0, 30, 0x4000), // delay (taken only): $fp = 0x4000
                i_type(0x23, 29, 3, 84),   // dram
                i_type(0x23, 29, 7, 92),   // dev
                i_type(0x23, 29, 6, 88),   // cached direction=0
                i_type(0x2b, 29, 30, 20),  // chunk
                jal(pi_va),
                i_type(0x2b, 29, 3, 16),   // dram
                jal(recv_va),
                i_type(0x09, 0, 6, 1),
                i_type(0x23, 29, 3, 92),
                r_type(3, 30, 3, 0x21),
                i_type(0x2b, 29, 3, 92),   // dev += chunk
                i_type(0x23, 29, 3, 84),
                r_type(3, 30, 3, 0x21),
                i_type(0x2b, 29, 3, 84),   // dram += chunk
            ]);
            if mutate_spilled_const {
                body.push(i_type(0x09, 0, 8, 1));
                body.push(i_type(0x2b, 29, 8, 88)); // mutate spilled direction=1!
            }
            body.push(i_type(0x23, 29, 3, 100));
            body.push(r_type(3, 30, 3, 0x23)); // rem -= chunk
            let back_idx = body.len();
            let back_disp = (loop_head as isize - (back_idx as isize + 1)) as i16;
            body.push(i_type(0x05, 3, 0, back_disp));
            body.push(i_type(0x2b, 29, 3, 100)); // delay: store rem
            let epi_idx = body.len();
            body[zero_br] = i_type(0x04, 3, 0, (epi_idx as isize - (zero_br as isize + 1)) as i16);
            body.extend_from_slice(&[
                i_type(0x23, 29, 31, 108),
                i_type(0x23, 29, 30, 104),
                JR_RA,
                i_type(0x09, 29, 29, 112),
            ]);
            words[idx(w_beql_va)..idx(w_beql_va) + body.len()].copy_from_slice(&body);
            words[0] = jal(w_beql_va);
            words[2] = JR_RA;

            infer_pi_start_dma_wrappers_with_context(&words, base, VirtualAddress::new(pi_va), ctx)
                .iter()
                .any(|w| w.entry_va == w_beql_va && w.chunked && w.dram_register == 4 && w.device_register == 5)
        };
        assert!(run_beql(false), "stack-spilled beql clamp loop must admit");
        assert!(!run_beql(true), "mutated stack-spilled constant must fail closed");

        // 2. IDO -O0 two-phase fixed-chunk loop + remainder DMA (valid vs wrong backedge bound).
        let run_fixed = |bad_backedge_bound: bool| -> bool {
            let mut words = vec![NOP; 0x160];
            words[idx(pi_va)] = JR_RA;
            words[idx(recv_va)] = JR_RA;
            let mut body = vec![
                i_type(0x09, 29, 29, -40),
                i_type(0x2b, 29, 31, 36),
                i_type(0x2b, 29, 4, 40), // dev
                i_type(0x2b, 29, 5, 44), // dram
                i_type(0x2b, 29, 6, 48), // rem
                i_type(0x23, 29, 14, 48),
                i_type(0x0f, 0, 1, 1),      // lui $at, 1
                i_type(0x0d, 1, 1, 0x4001), // ori $at, 0x4001
                r_type(14, 1, 1, 0x2b),     // sltu $at, $t6, 0x14001
            ];
            let pre_br = body.len();
            body.push(NOP);
            body.push(NOP);
            let loop_head = body.len();
            body.extend_from_slice(&[
                i_type(0x23, 29, 15, 44), // dram
                i_type(0x0f, 0, 24, 1),
                i_type(0x0d, 24, 24, 0x4000), // 0x14000
                i_type(0x2b, 29, 24, 20),
                r_type(0, 0, 6, 0x25), // OS_READ
                i_type(0x23, 29, 7, 40), // dev
                jal(pi_va),
                i_type(0x2b, 29, 15, 16), // dram
                jal(recv_va),
                i_type(0x09, 0, 6, 1),
                // dev += 0x14000
                i_type(0x23, 29, 8, 40),
                i_type(0x0f, 0, 1, 1),
                i_type(0x0d, 1, 1, 0x4000),
                r_type(8, 1, 9, 0x21),
                i_type(0x2b, 29, 9, 40),
                // dram += 0x14000
                i_type(0x23, 29, 10, 44),
                i_type(0x0f, 0, 1, 1),
                i_type(0x0d, 1, 1, 0x4000),
                r_type(10, 1, 11, 0x21),
                i_type(0x2b, 29, 11, 44),
                // rem += -0x14000 (0xfffe_c000)
                i_type(0x23, 29, 12, 48),
                i_type(0x0f, 0, 1, -2),     // 0xfffe_0000
                i_type(0x0d, 1, 1, -16384), // 0xc000
                r_type(12, 1, 13, 0x21),
                i_type(0x2b, 29, 13, 48),
                // re-test rem < 0x14001
                i_type(0x23, 29, 14, 48),
                i_type(0x0f, 0, 1, 1),
                i_type(0x0d, 1, 1, if bad_backedge_bound { 0x2001 } else { 0x4001 }),
                r_type(14, 1, 1, 0x2b),
            ]);
            let back_idx = body.len();
            let back_disp = (loop_head as isize - (back_idx as isize + 1)) as i16;
            body.push(i_type(0x04, 1, 0, back_disp));
            body.push(NOP);
            let rem_phase = body.len();
            body[pre_br] = i_type(0x05, 1, 0, (rem_phase as isize - (pre_br as isize + 1)) as i16);
            body.push(i_type(0x23, 29, 15, 48));
            let rem_br = body.len();
            body.push(NOP);
            body.push(NOP);
            body.extend_from_slice(&[
                i_type(0x23, 29, 24, 44), // dram
                i_type(0x23, 29, 25, 48), // rem
                r_type(0, 0, 6, 0x25),    // OS_READ
                i_type(0x23, 29, 7, 40),  // dev
                i_type(0x2b, 29, 24, 16),
                jal(pi_va),
                i_type(0x2b, 29, 25, 20),
                jal(recv_va),
                i_type(0x09, 0, 6, 1),
            ]);
            let epi_idx = body.len();
            body[rem_br] = i_type(0x04, 15, 0, (epi_idx as isize - (rem_br as isize + 1)) as i16);
            body.extend_from_slice(&[
                i_type(0x23, 29, 31, 36),
                i_type(0x09, 29, 29, 40),
                JR_RA,
                NOP,
            ]);
            words[idx(w_fixed_va)..idx(w_fixed_va) + body.len()].copy_from_slice(&body);
            words[0] = jal(w_fixed_va);
            words[2] = JR_RA;

            infer_pi_start_dma_wrappers_with_context(&words, base, VirtualAddress::new(pi_va), ctx)
                .iter()
                .any(|w| w.entry_va == w_fixed_va && w.chunked && w.device_register == 4 && w.dram_register == 5)
        };
        assert!(run_fixed(false), "two-phase fixed-chunk + remainder loop must admit");
        assert!(!run_fixed(true), "mismatched backedge bound in fixed-chunk loop must fail closed");
    }

    #[test]
    fn wave4a_chunked_pi_gcc_dead_copy_and_yield_throttle() {
        let base = 0x8000_0000u32;
        let pi_va = base + 0x40;
        let recv_va = base + 0x80;
        let yield_va = base + 0x100;
        let w_gcc_va = base + 0x180;
        let w_yield_va = base + 0x300;
        let dis_va = base + 0x460;
        let enq_va = base + 0x480;
        let res_va = base + 0x4a0;
        let idx = |va: u32| ((va - base) / 4) as usize;

        // Test 1: GCC copies $a0 -> $s0 -> $s3 before loop and reuses $s0 as chunk_gpr.
        let run_gcc_reuse = |mutate_extra_copy: bool| -> bool {
            let mut words = vec![NOP; 0x160];
            words[idx(pi_va)] = 0x4200_0018;
            words[idx(recv_va)] = 0x4200_0018;
            let body = [
                i_type(0x09, 29, 29, -0x30),
                i_type(0x2b, 29, 31, 0x2c),
                i_type(0x2b, 29, 16, 0x18), // $s0
                i_type(0x2b, 29, 17, 0x1c), // $s1
                i_type(0x2b, 29, 18, 0x20), // $s2
                i_type(0x2b, 29, 19, 0x24), // $s3
                r_type(4, 0, 16, 0x21),     // $s0 = dev ($a0)
                r_type(5, 0, 17, 0x21),     // $s1 = dram ($a1)
                r_type(6, 0, 18, 0x21),     // $s2 = rem ($a2)
                r_type(16, 0, 19, 0x21),    // $s3 = $s0 (now both $s0 & $s3 hold dev!)
                i_type(0x04, 18, 0, 16),    // beq $s2, $zero, epilogue (idx 27)
                NOP,
                // loop_head (idx 12):
                i_type(0x0a, 18, 2, 0x0801), // slti $v0, $s2, 0x801 (rem <= 0x800)
                i_type(0x05, 2, 0, 2),       // bne $v0, $zero, use_rem
                if mutate_extra_copy {
                    r_type(18, 0, 20, 0x21) // write $s4 instead of $s0 -> $s0 stays duplicate!
                } else {
                    r_type(18, 0, 16, 0x21) // $s0 = rem (overwrites dead copy of dev!)
                },
                i_type(0x09, 0, if mutate_extra_copy { 20 } else { 16 }, 0x0800),
                // use_rem (idx 16):
                r_type(19, 0, 7, 0x21), // $a3 = dev ($s3)
                r_type(0, 0, 6, 0x25),  // $a2 = OS_READ
                i_type(0x2b, 29, 17, 16),
                jal(pi_va),
                i_type(0x2b, 29, if mutate_extra_copy { 20 } else { 16 }, 20),
                jal(recv_va),
                i_type(0x09, 0, 6, 1),
                r_type(18, if mutate_extra_copy { 20 } else { 16 }, 18, 0x23),
                r_type(19, if mutate_extra_copy { 20 } else { 16 }, 19, 0x21),
                i_type(0x05, 18, 0, -14), // bne $s2, $zero, loop_head
                r_type(17, if mutate_extra_copy { 20 } else { 16 }, 17, 0x21),
                // epilogue (idx 27):
                i_type(0x23, 29, 31, 0x2c),
                i_type(0x23, 29, 16, 0x18),
                i_type(0x23, 29, 17, 0x1c),
                i_type(0x23, 29, 18, 0x20),
                i_type(0x23, 29, 19, 0x24),
                JR_RA,
                i_type(0x09, 29, 29, 0x30),
            ];
            words[idx(w_gcc_va)..idx(w_gcc_va) + body.len()].copy_from_slice(&body);
            words[0] = jal(w_gcc_va);
            words[2] = JR_RA;
            let ctx = DmaWrapperContext {
                os_recv_mesg: Some(VirtualAddress::new(recv_va)),
                ..DmaWrapperContext::default()
            };
            infer_pi_start_dma_wrappers_with_context(&words, base, VirtualAddress::new(pi_va), ctx)
                .iter()
                .any(|w| w.entry_va == w_gcc_va && w.chunked && w.device_register == 4 && w.dram_register == 5)
        };
        assert!(run_gcc_reuse(false), "dead pre-loop copy overwritten as chunk_gpr must admit");
        assert!(!run_gcc_reuse(true), "duplicate callee-saved arg copy NOT overwritten as chunk_gpr must reject");

        // Test 2: osYieldThread cross-authenticated throttle counter + slow-path trailing zero guard.
        let run_yield = |bad_yield_callee: bool| -> bool {
            let mut words = vec![NOP; 0x160];
            words[idx(pi_va)] = 0x4200_0018;
            words[idx(dis_va)] = JR_RA;
            words[idx(enq_va)] = JR_RA;
            words[idx(res_va)] = JR_RA;
            // Minimal osRecvMesg calling dis/enq/res so osYieldThread cross-authenticates.
            let recv_body = [
                i_type(0x09, 29, 29, -0x20),
                i_type(0x2b, 29, 31, 0x1c),
                jal(dis_va),
                NOP,
                jal(enq_va),
                NOP,
                jal(res_va),
                NOP,
                i_type(0x23, 29, 31, 0x1c),
                JR_RA,
                i_type(0x09, 29, 29, 0x20),
            ];
            words[idx(recv_va)..idx(recv_va) + recv_body.len()].copy_from_slice(&recv_body);
            // osYieldThread setting __osRunningThread->state = OS_STATE_RUNNABLE (2)
            // and calling the exact same dis/enq/res triple (or bogus target in negative).
            let yield_body = [
                i_type(0x09, 29, 29, -0x18),
                i_type(0x2b, 29, 31, 0x14),
                jal(dis_va),
                NOP,
                i_type(0x0f, 0, 9, 0x8001u16 as i16), // lui $t1, 0x8001
                i_type(0x23, 9, 9, 0),                // lw $t1, 0($t1) (__osRunningThread)
                i_type(0x09, 0, 8, 2),                // addiu $t0, $0, 2 (OS_STATE_RUNNABLE)
                i_type(0x29, 9, 8, 16),               // sh $t0, 16($t1)
                jal(if bad_yield_callee { pi_va } else { enq_va }),
                NOP,
                jal(res_va),
                NOP,
                i_type(0x23, 29, 31, 0x14),
                JR_RA,
                i_type(0x09, 29, 29, 0x18),
            ];
            words[idx(yield_va)..idx(yield_va) + yield_body.len()].copy_from_slice(&yield_body);

            let body = [
                i_type(0x09, 29, 29, -0x30),
                i_type(0x2b, 29, 31, 0x2c),
                i_type(0x2b, 29, 16, 0x18), // $s0 = dram
                i_type(0x2b, 29, 17, 0x1c), // $s1 = throttle counter
                i_type(0x2b, 29, 18, 0x20), // $s2 = rem
                i_type(0x2b, 29, 19, 0x24), // $s3 = dev
                i_type(0x2b, 29, 20, 0x28), // $s4 = chunk
                r_type(4, 0, 16, 0x21),     // $s0 = dram ($a0)
                r_type(5, 0, 19, 0x21),     // $s3 = dev ($a1)
                r_type(6, 0, 18, 0x21),     // $s2 = rem ($a2)
                r_type(0, 0, 17, 0x21),     // $s1 = 0 (throttle counter)
                // Alignment guard to slow path after the main loop.
                i_type(0x0c, 16, 8, 7),  // andi $t0, $s0, 7
                i_type(0x05, 8, 0, 21),  // bne $t0, $0, slow_path (idx 34)
                NOP,
                // Main loop entry guard.
                i_type(0x04, 18, 0, 23), // beq $s2, $0, epilogue (idx 38)
                NOP,
                // loop_head (idx 16):
                i_type(0x0b, 18, 2, 0x1001), // sltiu $v0, $s2, 0x1001 (rem <= 0x1000)
                i_type(0x05, 2, 0, 2),       // bne $v0, $0, use_rem
                r_type(18, 0, 20, 0x21),     // $s4 = rem
                i_type(0x09, 0, 20, 0x1000), // $s4 = 0x1000
                // use_rem (idx 20):
                r_type(19, 0, 7, 0x21),
                r_type(0, 0, 6, 0x25),
                i_type(0x2b, 29, 16, 16),
                jal(pi_va),
                i_type(0x2b, 29, 20, 20),
                jal(recv_va),
                i_type(0x09, 0, 6, 1),
                // Throttle counter: osYieldThread(); $s1 += 1; if $s1 >= 17 { $s1 = 0; }
                jal(yield_va),
                i_type(0x09, 17, 17, 1),
                i_type(0x0a, 17, 2, 17),
                i_type(0x05, 2, 0, 2),
                NOP,
                r_type(0, 0, 17, 0x21),
                // Advance cursors and loop back (idx 33):
                r_type(18, 20, 18, 0x23),
                r_type(19, 20, 19, 0x21),
                i_type(0x05, 18, 0, -20), // bne $s2, $0, loop_head (idx 16)
                r_type(16, 20, 16, 0x21),
                i_type(0x04, 0, 0, 3),    // b epilogue (idx 41)
                NOP,
                // slow_path (idx 39..40):
                i_type(0x04, 18, 0, 0),   // beq $s2, $0, epilogue (trailing slow-path zero guard!)
                NOP,
                // epilogue (idx 41):
                i_type(0x23, 29, 31, 0x2c),
                i_type(0x23, 29, 16, 0x18),
                i_type(0x23, 29, 17, 0x1c),
                i_type(0x23, 29, 18, 0x20),
                i_type(0x23, 29, 19, 0x24),
                i_type(0x23, 29, 20, 0x28),
                JR_RA,
                i_type(0x09, 29, 29, 0x30),
            ];
            let mut body_fixed = body;
            // Fix exact branch displacements to slow_path (39) and epilogue (41).
            body_fixed[12] = i_type(0x05, 8, 0, (39 - 13) as i16);
            body_fixed[14] = i_type(0x04, 18, 0, (41 - 15) as i16);
            body_fixed[37] = i_type(0x04, 0, 0, (41 - 38) as i16);
            body_fixed[39] = i_type(0x04, 18, 0, (41 - 40) as i16);
            words[idx(w_yield_va)..idx(w_yield_va) + body_fixed.len()].copy_from_slice(&body_fixed);
            words[0] = jal(w_yield_va);
            words[2] = JR_RA;
            let ctx = DmaWrapperContext {
                os_recv_mesg: Some(VirtualAddress::new(recv_va)),
                ..DmaWrapperContext::default()
            };
            infer_pi_start_dma_wrappers_with_context(&words, base, VirtualAddress::new(pi_va), ctx)
                .iter()
                .any(|w| {
                    w.entry_va == w_yield_va
                        && w.chunked
                        && w.dram_register == 4
                        && w.device_register == 5
                        && w.required_align_mask == 7
                })
        };
        assert!(run_yield(false), "cross-authenticated osYieldThread throttle + slow-path guard must admit");
        assert!(!run_yield(true), "unauthenticated helper in throttle branch must fail closed");
    }

    #[test]
    fn wave4a_r2_blockers_b1_through_b6_regression() {
        let base = 0x8000_0400u32;
        let pi_va = base + 0x040;
        let recv_va = base + 0x060;
        let hang_va = base + 0x080;
        let dis_va = base + 0x0a0;
        let enq_va = base + 0x0a8;
        let res_va = base + 0x0b0;
        let yield_va = base + 0x0c0;
        let w_va = base + 0x140;
        let idx = |va: u32| ((va - base) / 4) as usize;
        let run = |body: &[u32]| {
            let mut words = vec![NOP; 0x160];
            words[idx(pi_va)] = JR_RA;
            let recv = [jal(dis_va), NOP, jal(enq_va), NOP, jal(res_va), NOP];
            words[idx(recv_va)..idx(recv_va) + 6].copy_from_slice(&recv);
            words[idx(recv_va) + 6] = 0x4200_0018;
            words[idx(hang_va)] = (0x02 << 26) | ((hang_va >> 2) & 0x03ff_ffff);
            for v in [dis_va, enq_va, res_va] {
                words[idx(v)] = JR_RA;
            }
            let y = [
                i_type(0x09, 29, 29, -0x18),
                i_type(0x2b, 29, 31, 0x14),
                jal(dis_va),
                NOP,
                i_type(0x0f, 0, 9, 0x8001u16 as i16),
                i_type(0x23, 9, 9, 0),
                i_type(0x09, 0, 8, 2),
                i_type(0x29, 9, 8, 16),
                jal(enq_va),
                NOP,
                jal(res_va),
                NOP,
                i_type(0x23, 29, 31, 0x14),
                JR_RA,
                i_type(0x09, 29, 29, 0x18),
            ];
            words[idx(yield_va)..idx(yield_va) + y.len()].copy_from_slice(&y);
            words[idx(w_va)..idx(w_va) + body.len()].copy_from_slice(body);
            words[0] = jal(w_va);
            words[2] = JR_RA;
            let ctx = DmaWrapperContext {
                os_recv_mesg: Some(VirtualAddress::new(recv_va)),
                os_start_thread: None,
            };
            infer_pi_start_dma_wrappers_with_context(&words, base, VirtualAddress::new(pi_va), ctx)
                .into_iter()
                .find(|w| w.entry_va == w_va)
        };

        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        enum Case {
            Control,
            B1EarlyEnableFlag,
            B1EarlyDevZero,
            B2StaleChunkBne,
            B2StaleChunkBeql,
            B2GoodBeql,
            B2GoodDeadSizeCopyBeqBothArms,
            B2HeaderReadChunkBeforeWrite,
            B3BeqAlignHang,
            B3BeqFlagHang,
            B3BneFlagHangRejected,
            B3SizeCmpHangBne,
            B3SizeCmpHangBeq,
            B3OrAlignHang,
            B3TwoRegHang,
            B3SrlHang,
            B3MmioHang,
            B3ArgLoadHang,
            B3GlobalStoreSwA2Hang,
            B3GlobalStoreSwA3BneHang,
            B3GlobalStoreSbA1Hang,
            B3GlobalFlagHangOk,
            B4StaleMinClampSlti,
            B4StaleCmpHeaderMove,
            B4EntryBackedgeCmpControl,
            B2BeqOneArm,
            B2BeqlPrefixOther,
            B2BneFallOnly,
            B5ThrottleCtl,
            B5ThrottleTempClobber,
            B6StackSlotAcrossRecv,
        }

        let build_min_clamp = |c: Case| -> Vec<u32> {
            let slti = i_type(0x0b, 18, 2, 0x1001);
            let mut b = vec![
                i_type(0x09, 29, 29, -64),
                i_type(0x2b, 29, 31, 60),
                r_type(4, 0, 16, 0x21), // $s0 = dev
                r_type(5, 0, 17, 0x21), // $s1 = dram
                r_type(6, 0, 18, 0x21), // $s2 = rem
            ];
            let mut exits = Vec::new();
            match c {
                Case::B1EarlyEnableFlag => {
                    exits.push((b.len(), 7u32));
                    b.extend([NOP, NOP]);
                }
                Case::B1EarlyDevZero => {
                    exits.push((b.len(), 4u32));
                    b.extend([NOP, NOP]);
                }
                Case::B3BeqAlignHang => {
                    b.extend([
                        i_type(0x0c, 5, 8, 7),
                        i_type(0x04, 8, 0, 3),
                        NOP,
                        jal(hang_va),
                        NOP,
                    ]);
                }
                Case::B3BeqFlagHang => {
                    b.extend([i_type(0x04, 7, 0, 3), NOP, jal(hang_va), NOP]);
                }
                Case::B3BneFlagHangRejected => {
                    b.extend([i_type(0x05, 7, 0, 3), NOP, jal(hang_va), NOP]);
                }
                Case::B3SizeCmpHangBne => {
                    b.extend([
                        i_type(0x0b, 6, 8, 0x1001),
                        i_type(0x05, 8, 0, 3),
                        NOP,
                        jal(hang_va),
                        NOP,
                    ]);
                }
                Case::B3SizeCmpHangBeq => {
                    b.extend([
                        i_type(0x0b, 6, 8, 0x1001),
                        i_type(0x04, 8, 0, 3),
                        NOP,
                        jal(hang_va),
                        NOP,
                    ]);
                }
                Case::B3OrAlignHang => {
                    b.extend([
                        r_type(4, 5, 8, 0x25),
                        i_type(0x0c, 8, 8, 7),
                        i_type(0x04, 8, 0, 3),
                        NOP,
                        jal(hang_va),
                        NOP,
                    ]);
                }
                Case::B3TwoRegHang => {
                    b.extend([i_type(0x05, 4, 5, 3), NOP, jal(hang_va), NOP]);
                }
                Case::B3SrlHang => {
                    b.extend([
                        (5 << 16) | (8 << 11) | (31 << 6) | 2,
                        i_type(0x05, 8, 0, 3),
                        NOP,
                        jal(hang_va),
                        NOP,
                    ]);
                }
                Case::B3MmioHang => {
                    b.extend([
                        i_type(0x0f, 0, 8, 0xa440u16 as i16),
                        i_type(0x23, 8, 8, 0x10),
                        i_type(0x04, 8, 0, 3),
                        NOP,
                        jal(hang_va),
                        NOP,
                    ]);
                }
                Case::B3ArgLoadHang => {
                    b.extend([
                        i_type(0x23, 4, 8, 0),
                        i_type(0x04, 8, 0, 3),
                        NOP,
                        jal(hang_va),
                        NOP,
                    ]);
                }
                Case::B3GlobalStoreSwA2Hang => {
                    b.extend([
                        i_type(0x0f, 0, 9, 0x8004u16 as i16),
                        i_type(0x2b, 9, 6, 0x0ce0), // sw $a2, G
                        i_type(0x23, 9, 8, 0x0ce0), // lw $t0, G
                        i_type(0x04, 8, 0, 3),      // beq $t0, $0, skip
                        NOP,
                        jal(hang_va),
                        NOP,
                    ]);
                }
                Case::B3GlobalStoreSwA3BneHang => {
                    b.extend([
                        i_type(0x0f, 0, 9, 0x8004u16 as i16),
                        i_type(0x2b, 9, 7, 0x0ce0), // sw $a3, G
                        i_type(0x23, 9, 8, 0x0ce0), // lw $t0, G
                        i_type(0x05, 8, 0, 3),      // bne $t0, $0, skip
                        NOP,
                        jal(hang_va),
                        NOP,
                    ]);
                }
                Case::B3GlobalStoreSbA1Hang => {
                    b.extend([
                        i_type(0x0f, 0, 9, 0x8004u16 as i16),
                        i_type(0x28, 9, 5, 0x0ce3), // sb $a1, G+3
                        i_type(0x23, 9, 8, 0x0ce0), // lw $t0, G
                        i_type(0x04, 8, 0, 3),      // beq $t0, $0, skip
                        NOP,
                        jal(hang_va),
                        NOP,
                    ]);
                }
                Case::B3GlobalFlagHangOk => {
                    b.extend([
                        i_type(0x0f, 0, 8, 0x8004u16 as i16),
                        i_type(0x23, 8, 8, 0x0ce0),
                        i_type(0x04, 8, 0, 3),
                        NOP,
                        jal(hang_va),
                        NOP,
                    ]);
                }
                Case::B4StaleCmpHeaderMove => {
                    b.push(i_type(0x0b, 18, 22, 0x1001));
                }
                Case::B2BeqOneArm | Case::B2BeqlPrefixOther | Case::B2BneFallOnly => {
                    b.push(r_type(18, 0, 19, 0x21));
                }
                Case::B2StaleChunkBne
                | Case::B2StaleChunkBeql
                | Case::B2GoodDeadSizeCopyBeqBothArms => {
                    b.push(r_type(18, 0, 19, 0x21));
                }
                Case::B2HeaderReadChunkBeforeWrite => {
                    b.push(r_type(4, 0, 19, 0x21));
                }
                Case::B4StaleMinClampSlti => {
                    b.push(r_type(6, 0, 3, 0x21)); // $v1 = pre-decrement rem
                }
                _ => {}
            }
            exits.push((b.len(), 18));
            b.push(NOP);
            let stale_slti = i_type(0x0b, 3, 2, 0x1001);
            let split_cmp = matches!(
                c,
                Case::B4StaleCmpHeaderMove | Case::B4EntryBackedgeCmpControl
            );
            b.push(if c == Case::B4StaleMinClampSlti {
                stale_slti
            } else if split_cmp {
                slti
            } else {
                NOP
            });
            let head = b.len();
            if c == Case::B2HeaderReadChunkBeforeWrite {
                b.push(r_type(19, 0, 20, 0x21));
            }
            if c == Case::B4StaleCmpHeaderMove {
                b.push(r_type(22, 0, 2, 0x21));
            }
            if c != Case::B4StaleMinClampSlti && !split_cmp {
                b.push(slti);
            }
            match c {
                Case::B2StaleChunkBne => {
                    b.extend([i_type(0x05, 2, 0, 2), NOP, i_type(0x09, 0, 19, 0x1000)]);
                }
                Case::B2StaleChunkBeql => {
                    b.extend([i_type(0x14, 2, 0, 1), i_type(0x09, 0, 19, 0x1000)]);
                }
                Case::B2BeqOneArm => {
                    b.extend([i_type(0x04, 2, 0, 2), i_type(0x09, 0, 19, 0x1000), NOP]);
                }
                Case::B2BeqlPrefixOther => {
                    let s = b.pop().unwrap();
                    b.extend([
                        r_type(18, 0, 20, 0x21),
                        s,
                        i_type(0x14, 2, 0, 1),
                        i_type(0x09, 0, 19, 0x1000),
                    ]);
                }
                Case::B2BneFallOnly => {
                    b.extend([
                        i_type(0x05, 2, 0, 2),
                        r_type(18, 0, 20, 0x21),
                        i_type(0x09, 0, 19, 0x1000),
                    ]);
                }
                Case::B2GoodBeql => {
                    let s = b.pop().unwrap();
                    b.extend([
                        r_type(18, 0, 19, 0x21),
                        s,
                        i_type(0x14, 2, 0, 1),
                        i_type(0x09, 0, 19, 0x1000),
                    ]);
                }
                Case::B2GoodDeadSizeCopyBeqBothArms => {
                    b.extend([
                        i_type(0x04, 2, 0, 2),
                        i_type(0x09, 0, 19, 0x1000),
                        r_type(18, 0, 19, 0x21),
                    ]);
                }
                _ => {
                    b.extend([
                        i_type(0x05, 2, 0, 2),
                        r_type(18, 0, 19, 0x21),
                        i_type(0x09, 0, 19, 0x1000),
                    ]);
                }
            }
            b.extend([
                r_type(0, 0, 6, 0x21),
                r_type(
                    if c == Case::B2HeaderReadChunkBeforeWrite {
                        20
                    } else {
                        16
                    },
                    0,
                    7,
                    0x21,
                ),
                i_type(0x2b, 29, 17, 16),
            ]);
            if c == Case::B6StackSlotAcrossRecv {
                b.push(i_type(0x2b, 29, 19, 40));
            }
            b.extend([jal(pi_va), i_type(0x2b, 29, 19, 20)]);
            if c == Case::B6StackSlotAcrossRecv {
                b.push(i_type(0x09, 29, 5, 40));
            }
            b.extend([jal(recv_va), i_type(0x09, 0, 6, 1)]);
            if matches!(c, Case::B5ThrottleCtl | Case::B5ThrottleTempClobber) {
                b.extend([jal(yield_va), i_type(0x09, 21, 21, 1)]);
                if c == Case::B5ThrottleTempClobber {
                    b.push(r_type(16, 19, 9, 0x21));
                }
                b.extend([
                    i_type(0x0a, 21, 2, 17),
                    i_type(0x05, 2, 0, 3),
                    NOP,
                    r_type(0, 0, 21, 0x21),
                    i_type(0x0f, 0, 9, 0x1234),
                ]);
            }
            if c == Case::B6StackSlotAcrossRecv {
                b.push(i_type(0x23, 29, 9, 40));
            }
            b.push(match c {
                Case::B5ThrottleTempClobber => r_type(9, 0, 16, 0x21),
                Case::B6StackSlotAcrossRecv => r_type(16, 9, 16, 0x21),
                _ => r_type(16, 19, 16, 0x21),
            });
            b.push(r_type(17, 19, 17, 0x21));
            if c == Case::B4StaleMinClampSlti {
                b.push(r_type(18, 0, 3, 0x21));
            }
            b.push(r_type(18, 19, 18, 0x23));
            let bi = b.len();
            b.push(i_type(
                0x05,
                18,
                0,
                (head as isize - (bi as isize + 1)) as i16,
            ));
            b.push(if c == Case::B4StaleMinClampSlti {
                stale_slti
            } else if split_cmp {
                slti
            } else {
                NOP
            });
            let e = b.len();
            for (at, r) in exits {
                b[at] = i_type(0x04, r, 0, (e - at - 1) as i16);
            }
            b.extend([i_type(0x23, 29, 31, 60), JR_RA, i_type(0x09, 29, 29, 64)]);
            b
        };

        assert!(run(&build_min_clamp(Case::Control)).is_some(), "control must admit");
        assert!(run(&build_min_clamp(Case::B2GoodBeql)).is_some(), "valid in-loop beql must admit");
        assert!(
            run(&build_min_clamp(Case::B2GoodDeadSizeCopyBeqBothArms)).is_some(),
            "dead pre-loop size copy overwritten on BOTH beq clamp arms must admit"
        );
        assert!(run(&build_min_clamp(Case::B5ThrottleCtl)).is_some(), "valid yield throttle must admit");
        let align_w = run(&build_min_clamp(Case::B3BeqAlignHang))
            .expect("beq align hang must admit with required_align_mask");
        assert_eq!(align_w.required_align_mask, 7);
        let flag_w = run(&build_min_clamp(Case::B3BeqFlagHang))
            .expect("beq flag hang must admit with required_zero_arg");
        assert_eq!(flag_w.required_zero_arg, Some(7));
        assert!(
            run(&build_min_clamp(Case::B3GlobalFlagHangOk)).is_some(),
            "constant KSEG0 global-flag error-latch hang must admit"
        );
        assert!(
            run(&build_min_clamp(Case::B4EntryBackedgeCmpControl)).is_some(),
            "valid entry+backedge delay-slot sltiu without header clobber must admit"
        );

        for bad in [
            Case::B1EarlyEnableFlag,
            Case::B1EarlyDevZero,
            Case::B2StaleChunkBne,
            Case::B2StaleChunkBeql,
            Case::B2HeaderReadChunkBeforeWrite,
            Case::B2BeqOneArm,
            Case::B2BeqlPrefixOther,
            Case::B2BneFallOnly,
            Case::B3BneFlagHangRejected,
            Case::B3SizeCmpHangBne,
            Case::B3SizeCmpHangBeq,
            Case::B3OrAlignHang,
            Case::B3TwoRegHang,
            Case::B3SrlHang,
            Case::B3MmioHang,
            Case::B3ArgLoadHang,
            Case::B3GlobalStoreSwA2Hang,
            Case::B3GlobalStoreSwA3BneHang,
            Case::B3GlobalStoreSbA1Hang,
            Case::B4StaleMinClampSlti,
            Case::B4StaleCmpHeaderMove,
            Case::B5ThrottleTempClobber,
            Case::B6StackSlotAcrossRecv,
        ] {
            assert!(
                run(&build_min_clamp(bad)).is_none(),
                "adversarial case {bad:?} must fail closed"
            );
        }

        // B4 on two-phase fixed+rem loop: backedge compare before decrement must fail closed.
        let run_fixed_stale = |stale: bool| -> bool {
            let mut b = vec![
                i_type(0x09, 29, 29, -64),
                i_type(0x2b, 29, 31, 60),
                r_type(4, 0, 16, 0x21),
                r_type(5, 0, 17, 0x21),
                r_type(6, 0, 18, 0x21),
                i_type(0x09, 0, 20, 0x1000),
                r_type(18, 20, 2, 0x2b),
            ];
            let pre = b.len();
            b.extend([NOP, NOP]);
            let head = b.len();
            b.extend([
                r_type(0, 0, 6, 0x21),
                r_type(16, 0, 7, 0x21),
                i_type(0x2b, 29, 17, 16),
                jal(pi_va),
                i_type(0x2b, 29, 20, 20),
                jal(recv_va),
                i_type(0x09, 0, 6, 1),
                r_type(16, 20, 16, 0x21),
                r_type(17, 20, 17, 0x21),
            ]);
            if !stale {
                b.push(r_type(18, 20, 18, 0x23));
            }
            b.push(r_type(18, 20, 2, 0x2b));
            let bi = b.len();
            b.push(i_type(
                0x04,
                2,
                0,
                (head as isize - (bi as isize + 1)) as i16,
            ));
            b.push(if stale {
                r_type(18, 20, 18, 0x23)
            } else {
                NOP
            });
            let rp = b.len();
            b[pre] = i_type(0x05, 2, 0, (rp - pre - 1) as i16);
            let rb = b.len();
            b.extend([NOP, NOP]);
            b.extend([
                r_type(0, 0, 6, 0x21),
                r_type(16, 0, 7, 0x21),
                i_type(0x2b, 29, 17, 16),
                jal(pi_va),
                i_type(0x2b, 29, 18, 20),
                jal(recv_va),
                i_type(0x09, 0, 6, 1),
            ]);
            let e = b.len();
            b[rb] = i_type(0x04, 18, 0, (e - rb - 1) as i16);
            b.extend([i_type(0x23, 29, 31, 60), JR_RA, i_type(0x09, 29, 29, 64)]);
            run(&b).is_some()
        };
        assert!(run_fixed_stale(false), "fixed+rem post-decrement compare must admit");
        assert!(!run_fixed_stale(true), "B4: fixed+rem pre-decrement backedge compare must fail closed");
    }
}

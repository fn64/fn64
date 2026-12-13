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
    /// both `device_register` and `dram_register` while reducing remaining size.
    pub chunked: bool,
    pub nested_dma_call_pc: u32,
    pub callers: Vec<u32>,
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
///    any chunked loop advances both cursors while reducing the remaining size.
pub fn infer_pi_start_dma_wrappers(
    words: &[u32],
    image_va_start: u32,
    os_pi_start_dma: VirtualAddress,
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

    for (entry_va, caller_sites) in callers {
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
            &words[entry_index..window_end],
            entry_va,
            os_pi_start_dma.get(),
        ) {
            wrapper.callers = caller_sites;
            admitted.push(wrapper);
        }
    }

    admitted
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WrapVal {
    Bottom,
    Const(u32),
    Stack(i32),
    Arg(u8),
    Cursor(u8),
    EndMinusStart { start: u8, end: u8 },
    Chunk(u8),
    ChunkEndMinusStart { start: u8, end: u8 },
    Unknown,
}

fn is_chunk_cap(c: u32) -> bool {
    c > 0 && c <= MAX_CHUNK_CAP_BYTES && c.is_multiple_of(4)
}

impl WrapVal {
    fn join(self, other: Self) -> Self {
        use WrapVal::*;
        match (self, other) {
            (Bottom, x) | (x, Bottom) => x,
            (a, b) if a == b => a,
            (Arg(l), Chunk(l2)) | (Chunk(l2), Arg(l)) if l == l2 => Chunk(l),
            (Arg(l), Const(c)) | (Const(c), Arg(l)) if is_chunk_cap(c) => Chunk(l),
            (Chunk(l), Const(c)) | (Const(c), Chunk(l)) if is_chunk_cap(c) => Chunk(l),
            (
                EndMinusStart { start, end },
                ChunkEndMinusStart {
                    start: s2,
                    end: e2,
                },
            )
            | (
                ChunkEndMinusStart {
                    start: s2,
                    end: e2,
                },
                EndMinusStart { start, end },
            ) if start == s2 && end == e2 => ChunkEndMinusStart { start, end },
            (EndMinusStart { start, end }, Const(c))
            | (Const(c), EndMinusStart { start, end })
            | (ChunkEndMinusStart { start, end }, Const(c))
            | (Const(c), ChunkEndMinusStart { start, end })
                if is_chunk_cap(c) =>
            {
                ChunkEndMinusStart { start, end }
            }
            (Arg(p), Cursor(p2)) | (Cursor(p2), Arg(p)) if p == p2 => Cursor(p),
            _ => Unknown,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WrapState {
    regs: [WrapVal; 32],
    stack: BTreeMap<i32, WrapVal>,
}

impl WrapState {
    fn entry() -> Self {
        let mut regs = [WrapVal::Unknown; 32];
        regs[0] = WrapVal::Const(0);
        for reg in 4..=7 {
            regs[reg] = WrapVal::Arg(reg as u8);
        }
        regs[29] = WrapVal::Stack(0);
        Self {
            regs,
            stack: BTreeMap::new(),
        }
    }

    fn join(&self, other: &Self) -> Self {
        let mut regs = [WrapVal::Bottom; 32];
        for (idx, slot) in regs.iter_mut().enumerate() {
            *slot = self.regs[idx].join(other.regs[idx]);
        }
        regs[0] = WrapVal::Const(0);
        let mut stack = BTreeMap::new();
        for (&offset, &left) in &self.stack {
            if let Some(&right) = other.stack.get(&offset) {
                let merged = left.join(right);
                if merged != WrapVal::Unknown {
                    stack.insert(offset, merged);
                }
            }
        }
        Self { regs, stack }
    }

    fn stack_word(&self, offset: i32) -> WrapVal {
        let WrapVal::Stack(sp) = self.regs[29] else {
            return WrapVal::Unknown;
        };
        let Some(slot) = sp.checked_add(offset) else {
            return WrapVal::Unknown;
        };
        if !slot.rem_euclid(4).eq(&0) {
            return WrapVal::Unknown;
        }
        self.stack.get(&slot).copied().unwrap_or(WrapVal::Unknown)
    }

    fn clobber_call(&mut self, callee_arg_area_bytes: i32) {
        for reg in [
            1usize, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 24, 25, 31,
        ] {
            self.regs[reg] = WrapVal::Unknown;
        }
        // In MIPS o32, a callee may write to its own incoming argument area
        // (`$sp + 0 .. $sp + arg_area_bytes`) and below `$sp`, while preserving
        // the caller's saved frame locals at higher offsets.
        if let WrapVal::Stack(sp) = self.regs[29] {
            if let Some(preserved_floor) = sp.checked_add(callee_arg_area_bytes) {
                self.stack.retain(|&offset, _| offset >= preserved_floor);
            } else {
                self.stack.clear();
            }
        } else {
            self.stack.clear();
        }
    }

    fn invalidate_stack_range(&mut self, start: i32, byte_len: i32) {
        let Some(end) = start.checked_add(byte_len) else {
            self.stack.clear();
            return;
        };
        self.stack
            .retain(|&slot, _| slot + 4 <= start || slot >= end);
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
    dma_call_block: usize,
    dma_call_pc: u32,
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
            if matches!(decoded, Instruction::Unknown { .. }) {
                return None;
            }
            let pc = entry_va.wrapping_add((cursor as u32).wrapping_mul(4));
            let term = match classify_control(word) {
                ControlOp::Plain => {
                    cursor += 1;
                    if leaders.contains(&cursor) {
                        Some((cursor, WrapTerm::Fallthrough(cursor)))
                    } else {
                        None
                    }
                }
                ControlOp::Trap | ControlOp::Invalid { .. } => return None,
                ControlOp::Jalr { .. } => return None,
                ControlOp::Jr { rs } => {
                    if rs != 31 {
                        return None;
                    }
                    let delay = window.get(cursor + 1).copied()?;
                    let delay_inst = decode(delay);
                    if matches!(delay_inst, Instruction::Unknown { .. })
                        || delay_inst.is_prohibited_in_delay_slot()
                    {
                        return None;
                    }
                    saw_return = true;
                    Some((cursor + 2, WrapTerm::Return))
                }
                ControlOp::J { target } => {
                    let delay = window.get(cursor + 1).copied()?;
                    let delay_inst = decode(delay);
                    if matches!(delay_inst, Instruction::Unknown { .. })
                        || delay_inst.is_prohibited_in_delay_slot()
                    {
                        return None;
                    }
                    let target_va = ((pc.wrapping_add(4)) & 0xf000_0000) | (target << 2);
                    let target_idx = target_word_index(target_va, entry_va, window.len())?;
                    Some((cursor + 2, WrapTerm::Jump(target_idx)))
                }
                ControlOp::UnconditionalBranch { target } => {
                    let delay = window.get(cursor + 1).copied()?;
                    let delay_inst = decode(delay);
                    if matches!(delay_inst, Instruction::Unknown { .. })
                        || delay_inst.is_prohibited_in_delay_slot()
                    {
                        return None;
                    }
                    let target_va = pc.wrapping_add(4).wrapping_add(target.wrapping_mul(4));
                    let target_idx = target_word_index(target_va, entry_va, window.len())?;
                    Some((cursor + 2, WrapTerm::Jump(target_idx)))
                }
                ControlOp::Branch { target, link } => {
                    if link {
                        return None;
                    }
                    let delay = window.get(cursor + 1).copied()?;
                    let delay_inst = decode(delay);
                    if matches!(delay_inst, Instruction::Unknown { .. })
                        || delay_inst.is_prohibited_in_delay_slot()
                    {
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
                    let delay_inst = decode(delay);
                    if matches!(delay_inst, Instruction::Unknown { .. })
                        || delay_inst.is_prohibited_in_delay_slot()
                    {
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
                    let delay_inst = decode(delay);
                    if matches!(delay_inst, Instruction::Unknown { .. })
                        || delay_inst.is_prohibited_in_delay_slot()
                    {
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
                    WrapTerm::Return => {}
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
            // Re-walk from `split` must already exist in `raw_blocks` or be created.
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

    Some(WrapCfg {
        blocks,
        by_start,
        dma_call_block,
        dma_call_pc,
    })
}

#[derive(Default)]
struct StepEffects {
    reduced_regs: BTreeSet<u8>,
}

fn exec_wrap_word(state: &mut WrapState, word: u32, effects: &mut StepEffects) {
    let op = word >> 26;
    let rs = ((word >> 21) & 0x1f) as usize;
    let rt = ((word >> 16) & 0x1f) as usize;
    let rd = ((word >> 11) & 0x1f) as usize;
    let imm = (word & 0xffff) as i16 as i32;
    let uimm = word & 0xffff;

    match op {
        0x00 => {
            let funct = word & 0x3f;
            match funct {
                0x21 | 0x25 | 0x2d => {
                    // addu / or / daddu
                    let a = state.regs[rs];
                    let b = state.regs[rt];
                    let value = if rs == 0 {
                        b
                    } else if rt == 0 {
                        a
                    } else {
                        match (a, b) {
                            (WrapVal::Const(x), WrapVal::Const(y)) if funct == 0x21 => {
                                WrapVal::Const(x.wrapping_add(y))
                            }
                            (WrapVal::Const(x), WrapVal::Const(y)) if funct == 0x25 => {
                                WrapVal::Const(x | y)
                            }
                            (
                                WrapVal::Arg(p) | WrapVal::Cursor(p),
                                WrapVal::Chunk(_)
                                | WrapVal::EndMinusStart { .. }
                                | WrapVal::ChunkEndMinusStart { .. }
                                | WrapVal::Const(_),
                            )
                            | (
                                WrapVal::Chunk(_)
                                | WrapVal::EndMinusStart { .. }
                                | WrapVal::ChunkEndMinusStart { .. }
                                | WrapVal::Const(_),
                                WrapVal::Arg(p) | WrapVal::Cursor(p),
                            ) if funct == 0x21 => WrapVal::Cursor(p),
                            (WrapVal::Cursor(p), WrapVal::Arg(q))
                            | (WrapVal::Arg(q), WrapVal::Cursor(p))
                                if funct == 0x21 && p != q =>
                            {
                                WrapVal::Cursor(p)
                            }
                            (WrapVal::Arg(a_reg), WrapVal::Arg(b_reg))
                                if funct == 0x21 && a_reg != b_reg =>
                            {
                                if rd == rs {
                                    WrapVal::Cursor(a_reg)
                                } else if rd == rt {
                                    WrapVal::Cursor(b_reg)
                                } else {
                                    WrapVal::Unknown
                                }
                            }
                            _ => WrapVal::Unknown,
                        }
                    };
                    if rd != 0 {
                        state.regs[rd] = value;
                    }
                }
                0x23 => {
                    // subu
                    let a = state.regs[rs];
                    let b = state.regs[rt];
                    let value = match (a, b) {
                        (WrapVal::Const(x), WrapVal::Const(y)) => {
                            WrapVal::Const(x.wrapping_sub(y))
                        }
                        (WrapVal::Arg(end), WrapVal::Arg(start)) if end != start => {
                            WrapVal::EndMinusStart { start, end }
                        }
                        (WrapVal::Arg(l) | WrapVal::Chunk(l), WrapVal::Arg(l2) | WrapVal::Chunk(l2))
                            if l == l2 =>
                        {
                            effects.reduced_regs.insert(l);
                            WrapVal::Chunk(l)
                        }
                        (WrapVal::Arg(l) | WrapVal::Chunk(l), WrapVal::Const(c))
                            if is_chunk_cap(c) =>
                        {
                            effects.reduced_regs.insert(l);
                            WrapVal::Chunk(l)
                        }
                        (
                            WrapVal::EndMinusStart { start, end }
                            | WrapVal::ChunkEndMinusStart { start, end },
                            WrapVal::EndMinusStart {
                                start: s2,
                                end: e2,
                            }
                            | WrapVal::ChunkEndMinusStart {
                                start: s2,
                                end: e2,
                            },
                        ) if start == s2 && end == e2 => {
                            effects.reduced_regs.insert(end);
                            WrapVal::ChunkEndMinusStart { start, end }
                        }
                        (
                            WrapVal::EndMinusStart { start, end }
                            | WrapVal::ChunkEndMinusStart { start, end },
                            WrapVal::Const(c),
                        ) if is_chunk_cap(c) => {
                            effects.reduced_regs.insert(end);
                            WrapVal::ChunkEndMinusStart { start, end }
                        }
                        _ => WrapVal::Unknown,
                    };
                    if rd != 0 {
                        state.regs[rd] = value;
                    }
                }
                // Non-GPR-writing SPECIAL instructions (jr/mult/div/mtlo/mthi/sync)
                0x08 | 0x0f | 0x11 | 0x13 | 0x18..=0x1f => {}
                _ => {
                    if rd != 0 {
                        state.regs[rd] = WrapVal::Unknown;
                    }
                }
            }
        }
        0x08 | 0x09 => {
            // addi / addiu
            let value = match state.regs[rs] {
                WrapVal::Stack(sp) => sp
                    .checked_add(imm)
                    .map_or(WrapVal::Unknown, WrapVal::Stack),
                WrapVal::Const(c) => WrapVal::Const(c.wrapping_add(imm as u32)),
                val @ (WrapVal::Arg(_)
                | WrapVal::Cursor(_)
                | WrapVal::Chunk(_)
                | WrapVal::EndMinusStart { .. }
                | WrapVal::ChunkEndMinusStart { .. })
                    if imm == 0 =>
                {
                    val
                }
                WrapVal::Arg(p) | WrapVal::Cursor(p) if imm > 0 => WrapVal::Cursor(p),
                WrapVal::Arg(l) | WrapVal::Chunk(l) if imm < 0 && is_chunk_cap(imm.unsigned_abs()) => {
                    effects.reduced_regs.insert(l);
                    WrapVal::Chunk(l)
                }
                WrapVal::EndMinusStart { start, end }
                | WrapVal::ChunkEndMinusStart { start, end }
                    if imm < 0 && is_chunk_cap(imm.unsigned_abs()) =>
                {
                    effects.reduced_regs.insert(end);
                    WrapVal::ChunkEndMinusStart { start, end }
                }
                _ => WrapVal::Unknown,
            };
            if rt != 0 {
                state.regs[rt] = value;
            }
        }
        0x0d => {
            // ori
            let value = match state.regs[rs] {
                WrapVal::Const(c) => WrapVal::Const(c | uimm),
                val if uimm == 0 => val,
                _ => WrapVal::Unknown,
            };
            if rt != 0 {
                state.regs[rt] = value;
            }
        }
        0x0f => {
            // lui
            if rt != 0 {
                state.regs[rt] = WrapVal::Const(uimm << 16);
            }
        }
        0x23 => {
            // lw
            let value = match state.regs[rs] {
                WrapVal::Stack(sp) => sp
                    .checked_add(imm)
                    .filter(|slot| slot.rem_euclid(4) == 0)
                    .and_then(|slot| state.stack.get(&slot).copied())
                    .unwrap_or(WrapVal::Unknown),
                _ => WrapVal::Unknown,
            };
            if rt != 0 {
                state.regs[rt] = value;
            }
        }
        0x2b => {
            // sw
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
                        } else {
                            state.invalidate_stack_range(slot, 4);
                        }
                    } else {
                        state.stack.clear();
                    }
                }
                WrapVal::Const(_) => {
                    // Static global store (e.g. global OSIoMesg); disjoint from stack.
                }
                _ => {
                    state.stack.clear();
                }
            }
        }
        // Sub-word / unaligned / doubleword stores: invalidate overlapping stack slots.
        0x28 | 0x29 | 0x2a | 0x2e | 0x38 | 0x3f => {
            let width = match op {
                0x28 => 1,
                0x29 => 2,
                0x3f => 8,
                _ => 4,
            };
            match state.regs[rs] {
                WrapVal::Stack(sp) => {
                    if let Some(slot) = sp.checked_add(imm) {
                        state.invalidate_stack_range(slot, width);
                    } else {
                        state.stack.clear();
                    }
                }
                WrapVal::Const(_) => {}
                _ => state.stack.clear(),
            }
        }
        // Coprocessor / FP stores: same stack invalidation discipline.
        0x39 | 0x3d => {
            let width = if op == 0x3d { 8 } else { 4 };
            match state.regs[rs] {
                WrapVal::Stack(sp) => {
                    if let Some(slot) = sp.checked_add(imm) {
                        state.invalidate_stack_range(slot, width);
                    } else {
                        state.stack.clear();
                    }
                }
                WrapVal::Const(_) => {}
                _ => state.stack.clear(),
            }
        }
        // Other GPR-writing I-type / load / cop-move instructions.
        0x0a | 0x0b | 0x0c | 0x0e | 0x18..=0x27 | 0x30 | 0x37 => {
            if rt != 0 {
                state.regs[rt] = WrapVal::Unknown;
            }
        }
        0x10 | 0x11 => {
            // mfc0/dmfc0/mfc1/dmfc1/cfc1 write `rt`
            if matches!((word >> 21) & 0x1f, 0x00 | 0x01 | 0x02) && rt != 0 {
                state.regs[rt] = WrapVal::Unknown;
            }
        }
        _ => {}
    }
}

struct PassResult {
    dma_call_state: WrapState,
    reduced_in_blocks: BTreeMap<usize, BTreeSet<u8>>,
}

fn run_wrapper_pass(
    cfg: &WrapCfg,
    window: &[u32],
    os_pi_start_dma: u32,
    allow_backedges: bool,
) -> Option<PassResult> {
    let mut incoming: Vec<Option<WrapState>> = vec![None; cfg.blocks.len()];
    incoming[0] = Some(WrapState::entry());
    let mut worklist = VecDeque::from([0usize]);
    let mut dma_call_state: Option<WrapState> = None;
    let mut reduced_in_blocks: BTreeMap<usize, BTreeSet<u8>> = BTreeMap::new();
    let mut steps = 0usize;

    while let Some(block_idx) = worklist.pop_front() {
        steps += 1;
        if steps > MAX_FIXPOINT_STEPS {
            return None;
        }
        let block = &cfg.blocks[block_idx];
        let mut state = incoming[block_idx].clone()?;
        let mut effects = StepEffects::default();

        match &block.term {
            WrapTerm::Fallthrough(next) => {
                for &word in &window[block.start..block.end] {
                    exec_wrap_word(&mut state, word, &mut effects);
                }
                propagate_edge(
                    cfg,
                    block.start,
                    *next,
                    &state,
                    allow_backedges,
                    &mut incoming,
                    &mut worklist,
                );
            }
            WrapTerm::Jump(target) => {
                // Execute body + delay slot (skip the jump word itself at end-2).
                for &word in &window[block.start..block.end - 2] {
                    exec_wrap_word(&mut state, word, &mut effects);
                }
                exec_wrap_word(&mut state, window[block.end - 1], &mut effects);
                propagate_edge(
                    cfg,
                    block.start,
                    *target,
                    &state,
                    allow_backedges,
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
                    exec_wrap_word(&mut state, word, &mut effects);
                }
                let mut taken_state = state.clone();
                exec_wrap_word(&mut taken_state, window[block.end - 1], &mut effects);
                propagate_edge(
                    cfg,
                    block.start,
                    *target,
                    &taken_state,
                    allow_backedges,
                    &mut incoming,
                    &mut worklist,
                );
                let fall_state = if *likely { &state } else { &taken_state };
                propagate_edge(
                    cfg,
                    block.start,
                    *fallthrough,
                    fall_state,
                    allow_backedges,
                    &mut incoming,
                    &mut worklist,
                );
            }
            WrapTerm::Call { target_va, next } => {
                for &word in &window[block.start..block.end - 2] {
                    exec_wrap_word(&mut state, word, &mut effects);
                }
                exec_wrap_word(&mut state, window[block.end - 1], &mut effects);
                if *target_va == os_pi_start_dma {
                    dma_call_state = Some(match &dma_call_state {
                        Some(prev) => prev.join(&state),
                        None => state.clone(),
                    });
                    state.clobber_call(0x1c);
                } else {
                    state.clobber_call(0x10);
                }
                propagate_edge(
                    cfg,
                    block.start,
                    *next,
                    &state,
                    allow_backedges,
                    &mut incoming,
                    &mut worklist,
                );
            }
            WrapTerm::Return => {
                for &word in &window[block.start..block.end - 2] {
                    exec_wrap_word(&mut state, word, &mut effects);
                }
                exec_wrap_word(&mut state, window[block.end - 1], &mut effects);
            }
        }

        if !effects.reduced_regs.is_empty() {
            reduced_in_blocks
                .entry(block_idx)
                .or_default()
                .extend(effects.reduced_regs);
        }
    }

    Some(PassResult {
        dma_call_state: dma_call_state?,
        reduced_in_blocks,
    })
}

fn propagate_edge(
    cfg: &WrapCfg,
    source_word_start: usize,
    target_word_start: usize,
    outgoing: &WrapState,
    allow_backedges: bool,
    incoming: &mut [Option<WrapState>],
    worklist: &mut VecDeque<usize>,
) {
    if !allow_backedges && target_word_start <= source_word_start {
        return;
    }
    let Some(&succ_idx) = cfg.by_start.get(&target_word_start) else {
        return;
    };
    let changed = match &mut incoming[succ_idx] {
        Some(existing) => {
            let joined = existing.join(outgoing);
            if *existing == joined {
                false
            } else {
                *existing = joined;
                true
            }
        }
        slot @ None => {
            *slot = Some(outgoing.clone());
            true
        }
    };
    if changed {
        worklist.push_back(succ_idx);
    }
}

fn blocks_in_dma_loop(cfg: &WrapCfg) -> Option<BTreeSet<usize>> {
    let WrapTerm::Call { next, .. } = cfg.blocks[cfg.dma_call_block].term else {
        return None;
    };
    let &next_block = cfg.by_start.get(&next)?;
    // Forward reachability from `next_block`
    let mut from_next = BTreeSet::new();
    let mut queue = VecDeque::from([next_block]);
    while let Some(b) = queue.pop_front() {
        if !from_next.insert(b) {
            continue;
        }
        match cfg.blocks[b].term {
            WrapTerm::Fallthrough(t) | WrapTerm::Jump(t) | WrapTerm::Call { next: t, .. } => {
                if let Some(&idx) = cfg.by_start.get(&t) {
                    queue.push_back(idx);
                }
            }
            WrapTerm::Branch {
                target,
                fallthrough,
                ..
            } => {
                if let Some(&idx) = cfg.by_start.get(&target) {
                    queue.push_back(idx);
                }
                if let Some(&idx) = cfg.by_start.get(&fallthrough) {
                    queue.push_back(idx);
                }
            }
            WrapTerm::Return => {}
        }
    }
    if !from_next.contains(&cfg.dma_call_block) {
        return None;
    }
    // Backward reachability to `dma_call_block` within `from_next`
    let mut rev: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for &b in &from_next {
        match cfg.blocks[b].term {
            WrapTerm::Fallthrough(t) | WrapTerm::Jump(t) | WrapTerm::Call { next: t, .. } => {
                if let Some(&idx) = cfg.by_start.get(&t) {
                    rev.entry(idx).or_default().push(b);
                }
            }
            WrapTerm::Branch {
                target,
                fallthrough,
                ..
            } => {
                if let Some(&idx) = cfg.by_start.get(&target) {
                    rev.entry(idx).or_default().push(b);
                }
                if let Some(&idx) = cfg.by_start.get(&fallthrough) {
                    rev.entry(idx).or_default().push(b);
                }
            }
            WrapTerm::Return => {}
        }
    }
    let mut loop_blocks = BTreeSet::new();
    let mut bq = VecDeque::from([cfg.dma_call_block]);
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

fn verify_wrapper_candidate(
    window: &[u32],
    entry_va: u32,
    os_pi_start_dma: u32,
) -> Option<PiStartDmaWrapper> {
    let cfg = build_wrapper_cfg(window, entry_va, os_pi_start_dma)?;
    // Pass 1: acyclic entry iteration — guarantees zero pre-call base offsets.
    let entry_pass = run_wrapper_pass(&cfg, window, os_pi_start_dma, false)?;
    let e_dir = entry_pass.dma_call_state.regs[6];
    let e_dev = entry_pass.dma_call_state.regs[7];
    let e_dram = entry_pass.dma_call_state.stack_word(0x10);
    let e_len = entry_pass.dma_call_state.stack_word(0x14);
    if e_dir != WrapVal::Const(0) {
        return None;
    }
    let WrapVal::Arg(dev_reg) = e_dev else {
        return None;
    };
    let WrapVal::Arg(dram_reg) = e_dram else {
        return None;
    };
    let (size_reg, size_is_end) = match e_len {
        WrapVal::Arg(r) | WrapVal::Chunk(r) => (r, false),
        WrapVal::EndMinusStart { start, end } | WrapVal::ChunkEndMinusStart { start, end }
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
    let full_pass = run_wrapper_pass(&cfg, window, os_pi_start_dma, true)?;
    let f_dir = full_pass.dma_call_state.regs[6];
    let f_dev = full_pass.dma_call_state.regs[7];
    let f_dram = full_pass.dma_call_state.stack_word(0x10);
    let f_len = full_pass.dma_call_state.stack_word(0x14);
    if f_dir != WrapVal::Const(0) {
        return None;
    }

    let loop_blocks = blocks_in_dma_loop(&cfg);
    let chunked = if let Some(loop_blocks) = loop_blocks {
        // Chunked loop: both cursors must advance into `Cursor`, size must be a
        // chunk expression of the same register, and the loop body must reduce
        // remaining size.
        if f_dev != WrapVal::Cursor(dev_reg) || f_dram != WrapVal::Cursor(dram_reg) {
            return None;
        }
        let len_ok = if size_is_end {
            matches!(
                f_len,
                WrapVal::ChunkEndMinusStart { start, end } if start == dev_reg && end == size_reg
            )
        } else {
            f_len == WrapVal::Chunk(size_reg)
        };
        let reduces_size = loop_blocks.iter().any(|b| {
            full_pass
                .reduced_in_blocks
                .get(b)
                .is_some_and(|regs| regs.contains(&size_reg))
        });
        if !len_ok || !reduces_size {
            return None;
        }
        true
    } else {
        // Straight-line 1-shot wrapper: no cursor advance and exact unmodified size.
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
    })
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
        // 0-based cart ROM offset
        assert_eq!(
            normalize_cart_rom_device_address(0x0000_1000, 0x1000, rom_len),
            Some((0x0000_1000, 0x0000_2000))
        );
        // Physical PI_DOM1_ADDR2
        assert_eq!(
            normalize_cart_rom_device_address(0x1010_2000, 0x2000, rom_len),
            Some((0x0010_2000, 0x0010_4000))
        );
        // KSEG1 PHYS_TO_K1(PI_DOM1_ADDR2)
        assert_eq!(
            normalize_cart_rom_device_address(0xb014_f270, 0x1000, rom_len),
            Some((0x0014_f270, 0x0015_0270))
        );

        // Reject IPL3/header (< 0x1000)
        assert_eq!(normalize_cart_rom_device_address(0x0000_0000, 0x100, rom_len), None);
        assert_eq!(normalize_cart_rom_device_address(0x0000_0ffc, 0x100, rom_len), None);
        assert_eq!(normalize_cart_rom_device_address(0x1000_0000, 0x100, rom_len), None);
        assert_eq!(normalize_cart_rom_device_address(0xb000_0000, 0x100, rom_len), None);
        // Reject 64DD / SRAM / FlashRAM Domain 2
        assert_eq!(normalize_cart_rom_device_address(0x0500_0000, 0x100, rom_len), None);
        assert_eq!(normalize_cart_rom_device_address(0x0800_0000, 0x100, rom_len), None);
        // Reject PIF / out-of-domain
        assert_eq!(normalize_cart_rom_device_address(0x1fc0_0000, 0x100, rom_len), None);
        assert_eq!(normalize_cart_rom_device_address(0xbfc0_0000, 0x100, rom_len), None);
        // Reject unaligned, zero length, and EOF overflow
        assert_eq!(normalize_cart_rom_device_address(0x0000_1002, 0x100, rom_len), None);
        assert_eq!(normalize_cart_rom_device_address(0x0000_1000, 0x102, rom_len), None);
        assert_eq!(normalize_cart_rom_device_address(0x0000_1000, 0, rom_len), None);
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
            // Caller at base + 0x00 calls wrapper_va
            words[0] = jal(wrapper_va);
            words[1] = NOP;
            words[2] = JR_RA;
            words[3] = NOP;

            // Wrapper at word 8 (base + 0x20): dma(dev=$a0, dram=$a1, len=$a2)
            let w = 8;
            words[w] = i_type(0x09, 29, 29, -0x28); // addiu $sp, $sp, -0x28
            words[w + 1] = i_type(0x2b, 29, 31, 0x24); // sw $ra, 0x24($sp)
            words[w + 2] = i_type(0x2b, 29, 16, 0x18); // sw $s0, 0x18($sp)
            words[w + 3] = i_type(0x2b, 29, 17, 0x1c); // sw $s1, 0x1c($sp)
            words[w + 4] = i_type(0x2b, 29, 18, 0x20); // sw $s2, 0x20($sp)
            words[w + 5] = if add_pre_offset {
                i_type(0x09, 4, 16, 0x1000) // addiu $s0, $a0, 0x1000 (invalid pre-offset!)
            } else {
                r_type(4, 0, 16, 0x21) // addu $s0, $a0, $zero
            };
            words[w + 6] = r_type(5, 0, 17, 0x21); // addu $s1, $a1, $zero
            words[w + 7] = r_type(6, 0, 18, 0x21); // addu $s2, $a2, $zero
            words[w + 8] = jal(inval_va); // jal osInvalDCache
            words[w + 9] = NOP;
            words[w + 10] = r_type(0, 0, 6, 0x21); // addu $a2, $zero, $zero (OS_READ=0)
            words[w + 11] = r_type(16, 0, 7, 0x21); // addu $a3, $s0, $zero (devAddr)
            words[w + 12] = i_type(0x2b, 29, 17, 0x10); // sw $s1, 0x10($sp) (dramAddr)
            words[w + 13] = jal(pi_va); // jal osPiStartDma
            words[w + 14] = i_type(0x2b, 29, 18, 0x14); // sw $s2, 0x14($sp) (delay slot: len)
            words[w + 15] = i_type(0x23, 29, 31, 0x24); // lw $ra, 0x24($sp)
            words[w + 16] = JR_RA;
            words[w + 17] = i_type(0x09, 29, 29, 0x28); // addiu $sp, $sp, 0x28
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
        assert!(rejected.is_empty(), "pre-call offset wrapper must be rejected");
    }

    #[test]
    fn infers_chunked_loop_wrapper_and_rejects_conditional_write_direction() {
        let base = 0x8000_0400u32;
        let wrapper_va = base + 0x20;
        let recv_va = base + 0x140;
        let pi_va = base + 0x160;

        let make_image = |branch_to_write: bool| {
            let mut words = vec![NOP; 0x80];
            words[0] = jal(wrapper_va);
            words[1] = NOP;
            words[2] = JR_RA;
            words[3] = NOP;

            // Chunked loop wrapper at word 8 (base + 0x20):
            // dma(dev=$a0, dram=$a1, len=$a2) in <= 0x4000 chunks.
            let w = 8;
            words[w] = i_type(0x09, 29, 29, -0x30); // 0: addiu $sp, $sp, -0x30
            words[w + 1] = i_type(0x2b, 29, 31, 0x2c); // 1: sw $ra, 0x2c($sp)
            words[w + 2] = r_type(4, 0, 16, 0x21); // 2: $s0 = dev
            words[w + 3] = r_type(5, 0, 17, 0x21); // 3: $s1 = dram
            words[w + 4] = r_type(6, 0, 18, 0x21); // 4: $s2 = rem
            // Loop header at w + 5:
            words[w + 5] = i_type(0x0b, 18, 2, 0x4001); // 5: sltiu $v0, $s2, 0x4001
            words[w + 6] = i_type(0x05, 2, 0, 1); // 6: bne $v0, $zero, w+8
            words[w + 7] = r_type(18, 0, 19, 0x21); // 7: (delay) $s3 = rem
            words[w + 8] = i_type(0x09, 0, 19, 0x4000); // 8: $s3 = 0x4000 (Wait: target of bne is w+8!)
            // Fix branch target so bne skips w+8 and lands at w+9:
            words[w + 6] = i_type(0x05, 2, 0, 2); // 6: bne $v0, $zero, w+9
            // w + 9: merge block
            words[w + 9] = if branch_to_write {
                i_type(0x05, 7, 0, 2) // 9: bne $a3, $zero, w+12
            } else {
                NOP
            };
            words[w + 10] = i_type(0x09, 0, 6, 0); // 10: $a2 = 0 (OS_READ)
            words[w + 11] = if branch_to_write {
                i_type(0x09, 0, 6, 1) // 11: $a2 = 1 (OS_WRITE on fallthrough!)
            } else {
                NOP
            };
            // w + 12: osPiStartDma call
            words[w + 12] = r_type(16, 0, 7, 0x21); // 12: $a3 = $s0 (dev)
            words[w + 13] = i_type(0x2b, 29, 17, 0x10); // 13: sp+0x10 = $s1 (dram)
            words[w + 14] = jal(pi_va); // 14: jal osPiStartDma
            words[w + 15] = i_type(0x2b, 29, 19, 0x14); // 15: (delay) sp+0x14 = $s3 (chunk)
            words[w + 16] = jal(recv_va); // 16: jal osRecvMesg
            words[w + 17] = NOP;
            words[w + 18] = r_type(16, 19, 16, 0x21); // 18: $s0 += $s3
            words[w + 19] = r_type(17, 19, 17, 0x21); // 19: $s1 += $s3
            words[w + 20] = r_type(18, 19, 18, 0x23); // 20: $s2 -= $s3
            words[w + 21] = i_type(0x05, 18, 0, -17); // 21: bne $s2, $zero, w+5
            words[w + 22] = NOP;
            words[w + 23] = i_type(0x23, 29, 31, 0x2c); // 23: lw $ra, 0x2c($sp)
            words[w + 24] = JR_RA;
            words[w + 25] = i_type(0x09, 29, 29, 0x30); // 25: addiu $sp, $sp, 0x30
            words
        };

        let ok = infer_pi_start_dma_wrappers(&make_image(false), base, VirtualAddress::new(pi_va));
        assert_eq!(ok.len(), 1);
        assert!(ok[0].chunked);
        assert!(!ok[0].size_is_end);
        assert_eq!(ok[0].device_register, 4);
        assert_eq!(ok[0].dram_register, 5);
        assert_eq!(ok[0].size_register, 6);

        let rejected =
            infer_pi_start_dma_wrappers(&make_image(true), base, VirtualAddress::new(pi_va));
        assert!(
            rejected.is_empty(),
            "wrapper that can pass OS_WRITE on a branch must be rejected"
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

            // dma(dram=$a0, rom_start=$a1, rom_end=$a2)
            let w = 8;
            words[w] = i_type(0x09, 29, 29, -0x20);
            words[w + 1] = i_type(0x2b, 29, 31, 0x1c);
            words[w + 2] = r_type(6, 5, 8, 0x23); // subu $t0, $a2, $a1
            words[w + 3] = i_type(0x2b, 29, 4, 0x10); // sp+0x10 = $a0 (dram)
            words[w + 4] = i_type(0x2b, 29, 8, 0x14); // sp+0x14 = $t0 (len)
            words[w + 5] = r_type(5, 0, 7, 0x21); // $a3 = $a1 (dev)
            words[w + 6] = r_type(0, 0, 6, 0x21); // $a2 = 0 (OS_READ)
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
}

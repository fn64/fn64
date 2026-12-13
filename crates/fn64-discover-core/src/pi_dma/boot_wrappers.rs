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
    /// both `device_register` and `dram_register` by the exact chunk step
    /// passed to `osPiStartDma` while reducing remaining size by that same step.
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
///    any chunked loop advances both cursors and reduces remaining size by the
///    exact same contiguous chunk step passed to `osPiStartDma`.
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

/// The exact step size advancing cursors and reducing remaining byte count in a
/// chunked DMA loop. Both `dev` and `dram` cursors, the DMA `nbytes` argument,
/// and the loop size reduction must agree on one contiguous step.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ChunkStep {
    Fixed(u32),
    Reg { reg: u8, is_end: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WrapVal {
    Bottom,
    Const(u32),
    Stack(i32),
    Arg(u8),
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
    /// Clamped chunk size `min(rem, cap)` passed to `osPiStartDma` and added
    /// to cursors / subtracted from remainder.
    Chunk {
        reg: u8,
        cap: Option<u32>,
    },
    /// Remaining length tracked across loop iterations; `reduced == true` means
    /// it was already reduced ONCE since the preceding `osPiStartDma` call.
    Rem {
        reg: u8,
        cap: Option<u32>,
        reduced: bool,
    },
    ChunkEndMinusStart {
        start: u8,
        end: u8,
        cap: Option<u32>,
    },
    RemEndMinusStart {
        start: u8,
        end: u8,
        cap: Option<u32>,
        reduced: bool,
    },
    Unknown,
}

fn is_chunk_cap(c: u32) -> bool {
    c > 0 && c <= MAX_CHUNK_CAP_BYTES && c.is_multiple_of(4)
}

fn merge_optional_cap(a: Option<u32>, b: Option<u32>) -> Option<Option<u32>> {
    match (a, b) {
        (None, x) | (x, None) => Some(x),
        (Some(x), Some(y)) if x == y => Some(Some(x)),
        _ => None,
    }
}

impl WrapVal {
    fn join(self, other: Self) -> Self {
        use WrapVal::*;
        match (self, other) {
            (Bottom, x) | (x, Bottom) => x,
            (a, b) if a == b => a,
            // Join initial `Arg(l)` with `Rem` (preserving `reduced` so `reduced: false`
            // after DMA reset stays ready for 1 subtraction while `reduced: true` at
            // the loop header records the completed post-call reduction).
            (Arg(l), Rem { reg: l2, cap, reduced })
            | (Rem { reg: l2, cap, reduced }, Arg(l))
                if l == l2 =>
            {
                Rem {
                    reg: l,
                    cap,
                    reduced,
                }
            }
            (
                Rem {
                    reg: l,
                    cap: c1,
                    reduced: r1,
                },
                Rem {
                    reg: l2,
                    cap: c2,
                    reduced: r2,
                },
            ) if l == l2 && r1 == r2 => match merge_optional_cap(c1, c2) {
                Some(cap) => Rem {
                    reg: l,
                    cap,
                    reduced: r1,
                },
                None => Unknown,
            },
            // Joining a remaining-length value with a constant chunk cap models
            // `chunk = min(rem, cap)`, producing a clamped `Chunk`.
            (Arg(l), Const(c)) | (Const(c), Arg(l)) if is_chunk_cap(c) => Chunk {
                reg: l,
                cap: Some(c),
            },
            (Chunk { reg: l, cap } | Rem { reg: l, cap, .. }, Const(c))
            | (Const(c), Chunk { reg: l, cap } | Rem { reg: l, cap, .. })
                if is_chunk_cap(c) =>
            {
                match merge_optional_cap(cap, Some(c)) {
                    Some(merged) => Chunk {
                        reg: l,
                        cap: merged,
                    },
                    None => Unknown,
                }
            }
            (Arg(l), Chunk { reg: l2, cap }) | (Chunk { reg: l2, cap }, Arg(l)) if l == l2 => {
                Chunk { reg: l, cap }
            }
            (Chunk { reg: l, cap: c1 }, Chunk { reg: l2, cap: c2 })
            | (Chunk { reg: l, cap: c1 }, Rem { reg: l2, cap: c2, .. })
            | (Rem { reg: l, cap: c1, .. }, Chunk { reg: l2, cap: c2 })
                if l == l2 =>
            {
                match merge_optional_cap(c1, c2) {
                    Some(cap) => Chunk { reg: l, cap },
                    None => Unknown,
                }
            }
            // EndMinusStart / RemEndMinusStart / ChunkEndMinusStart counterparts
            (
                EndMinusStart { start, end },
                RemEndMinusStart {
                    start: s2,
                    end: e2,
                    cap,
                    reduced,
                },
            )
            | (
                RemEndMinusStart {
                    start: s2,
                    end: e2,
                    cap,
                    reduced,
                },
                EndMinusStart { start, end },
            ) if start == s2 && end == e2 => RemEndMinusStart {
                start,
                end,
                cap,
                reduced,
            },
            (
                RemEndMinusStart {
                    start,
                    end,
                    cap: c1,
                    reduced: r1,
                },
                RemEndMinusStart {
                    start: s2,
                    end: e2,
                    cap: c2,
                    reduced: r2,
                },
            ) if start == s2 && end == e2 && r1 == r2 => match merge_optional_cap(c1, c2) {
                Some(cap) => RemEndMinusStart {
                    start,
                    end,
                    cap,
                    reduced: r1,
                },
                None => Unknown,
            },
            (EndMinusStart { start, end }, Const(c)) | (Const(c), EndMinusStart { start, end })
                if is_chunk_cap(c) =>
            {
                ChunkEndMinusStart {
                    start,
                    end,
                    cap: Some(c),
                }
            }
            (
                ChunkEndMinusStart { start, end, cap }
                | RemEndMinusStart { start, end, cap, .. },
                Const(c),
            )
            | (
                Const(c),
                ChunkEndMinusStart { start, end, cap }
                | RemEndMinusStart { start, end, cap, .. },
            ) if is_chunk_cap(c) => match merge_optional_cap(cap, Some(c)) {
                Some(merged) => ChunkEndMinusStart {
                    start,
                    end,
                    cap: merged,
                },
                None => Unknown,
            },
            (
                EndMinusStart { start, end },
                ChunkEndMinusStart {
                    start: s2,
                    end: e2,
                    cap,
                },
            )
            | (
                ChunkEndMinusStart {
                    start: s2,
                    end: e2,
                    cap,
                },
                EndMinusStart { start, end },
            ) if start == s2 && end == e2 => ChunkEndMinusStart { start, end, cap },
            (
                ChunkEndMinusStart {
                    start,
                    end,
                    cap: c1,
                },
                ChunkEndMinusStart {
                    start: s2,
                    end: e2,
                    cap: c2,
                },
            )
            | (
                ChunkEndMinusStart {
                    start,
                    end,
                    cap: c1,
                },
                RemEndMinusStart {
                    start: s2,
                    end: e2,
                    cap: c2,
                    ..
                },
            )
            | (
                RemEndMinusStart {
                    start,
                    end,
                    cap: c1,
                    ..
                },
                ChunkEndMinusStart {
                    start: s2,
                    end: e2,
                    cap: c2,
                },
            ) if start == s2 && end == e2 => match merge_optional_cap(c1, c2) {
                Some(cap) => ChunkEndMinusStart { start, end, cap },
                None => Unknown,
            },
            // Join initial `Arg(p)` with `Cursor` preserving `stepped`:
            // `stepped: false` after DMA reset joins `Arg(p)` cleanly for the next
            // iteration's single advance, while `stepped: true` at the loop header
            // satisfies Pass 2's requirement that every backedge advanced once.
            (
                Arg(p),
                Cursor {
                    base: p2,
                    step,
                    stepped,
                },
            )
            | (
                Cursor {
                    base: p2,
                    step,
                    stepped,
                },
                Arg(p),
            ) if p == p2 => Cursor {
                base: p,
                step,
                stepped,
            },
            (
                Cursor {
                    base: p,
                    step: s1,
                    stepped: a,
                },
                Cursor {
                    base: p2,
                    step: s2,
                    stepped: b,
                },
            ) if p == p2 && s1 == s2 && a == b => Cursor {
                base: p,
                step: s1,
                stepped: a,
            },
            _ => Unknown,
        }
    }

    fn reset_after_dma_call(self) -> Self {
        match self {
            WrapVal::Cursor { base, step, .. } => WrapVal::Cursor {
                base,
                step,
                stepped: false,
            },
            WrapVal::Rem { reg, cap, .. } => WrapVal::Rem {
                reg,
                cap,
                reduced: false,
            },
            WrapVal::RemEndMinusStart {
                start, end, cap, ..
            } => WrapVal::RemEndMinusStart {
                start,
                end,
                cap,
                reduced: false,
            },
            other => other,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WrapState {
    regs: [WrapVal; 32],
    stack: BTreeMap<i32, WrapVal>,
    /// True once any stack address (`&local` / `$sp + imm`) has been
    /// materialized outside `$sp` or stored to memory. Any subsequent helper
    /// call could alias arbitrary frame slots and must clear tracked stack.
    stack_addr_escaped: bool,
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
            stack_addr_escaped: false,
        }
    }

    fn set_reg(&mut self, reg: usize, value: WrapVal) {
        if reg == 0 {
            return;
        }
        if reg != 29 && matches!(value, WrapVal::Stack(_)) {
            self.stack_addr_escaped = true;
        }
        self.regs[reg] = value;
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
        Self {
            regs,
            stack,
            stack_addr_escaped: self.stack_addr_escaped || other.stack_addr_escaped,
        }
    }

    fn stack_word(&self, offset: i32) -> WrapVal {
        let WrapVal::Stack(sp) = self.regs[29] else {
            return WrapVal::Unknown;
        };
        let Some(slot) = sp.checked_add(offset) else {
            return WrapVal::Unknown;
        };
        if slot.rem_euclid(4) != 0 {
            return WrapVal::Unknown;
        }
        self.stack.get(&slot).copied().unwrap_or(WrapVal::Unknown)
    }

    fn reset_stepped_after_dma_call(&mut self) {
        for slot in &mut self.regs {
            *slot = slot.reset_after_dma_call();
        }
        for slot in self.stack.values_mut() {
            *slot = slot.reset_after_dma_call();
        }
    }

    fn clobber_call(&mut self, callee_arg_area_bytes: i32) {
        for reg in [
            1usize, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 24, 25, 31,
        ] {
            self.regs[reg] = WrapVal::Unknown;
        }
        if self.stack_addr_escaped {
            self.stack.clear();
            return;
        }
        // Without an escaped stack pointer, MIPS o32 permits a callee to write
        // its own incoming argument area (`$sp + 0 .. $sp + arg_area_bytes`)
        // and below `$sp`, while preserving the caller's saved frame locals.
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

    fn apply_store_invalidation(&mut self, base: WrapVal, imm: i32, align_mask: i32, width: i32) {
        match base {
            WrapVal::Stack(sp) => {
                if let Some(slot) = sp.checked_add(imm) {
                    self.invalidate_stack_range(slot & align_mask, width);
                } else {
                    self.stack.clear();
                }
            }
            WrapVal::Const(_) => {}
            _ => self.stack.clear(),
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
    reduced_steps: BTreeSet<(u8, ChunkStep)>,
}

fn advance_cursor(base: WrapVal, step: ChunkStep) -> WrapVal {
    match base {
        WrapVal::Arg(p) => WrapVal::Cursor {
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

fn step_from_addend(val: WrapVal) -> Option<ChunkStep> {
    match val {
        // Only the clamped `Chunk` (never the un-clamped remaining length `Rem`)
        // is a valid per-iteration chunk step addend.
        WrapVal::Chunk { reg, .. } => Some(ChunkStep::Reg { reg, is_end: false }),
        WrapVal::EndMinusStart { end, .. } | WrapVal::ChunkEndMinusStart { end, .. } => {
            Some(ChunkStep::Reg {
                reg: end,
                is_end: true,
            })
        }
        WrapVal::Const(c) if is_chunk_cap(c) => Some(ChunkStep::Fixed(c)),
        _ => None,
    }
}

fn exec_wrap_word(state: &mut WrapState, word: u32, effects: &mut StepEffects) {
    let op = word >> 26;
    let rs = ((word >> 21) & 0x1f) as usize;
    let rt = ((word >> 16) & 0x1f) as usize;
    let rd = ((word >> 11) & 0x1f) as usize;
    let imm = (word & 0xffff) as i16 as i32;
    let uimm = word & 0xffff;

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
            0x10..=0x13 => matches!(state.regs[rt], WrapVal::Stack(_)),
            _ => matches!(state.regs[rs], WrapVal::Stack(_)),
        };
        if escaped {
            state.stack_addr_escaped = true;
        }
    }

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
                    } else if funct == 0x21 {
                        match (a, b) {
                            (WrapVal::Const(x), WrapVal::Const(y)) => {
                                WrapVal::Const(x.wrapping_add(y))
                            }
                            (WrapVal::Arg(_) | WrapVal::Cursor { .. }, other)
                                if step_from_addend(other).is_some() =>
                            {
                                advance_cursor(a, step_from_addend(other).unwrap())
                            }
                            (other, WrapVal::Arg(_) | WrapVal::Cursor { .. })
                                if step_from_addend(other).is_some() =>
                            {
                                advance_cursor(b, step_from_addend(other).unwrap())
                            }
                            (
                                WrapVal::Cursor {
                                    base: p,
                                    step,
                                    stepped: false,
                                },
                                WrapVal::Arg(q),
                            )
                            | (
                                WrapVal::Arg(q),
                                WrapVal::Cursor {
                                    base: p,
                                    step,
                                    stepped: false,
                                },
                            ) if p != q && step == ChunkStep::Reg { reg: q, is_end: false } => {
                                WrapVal::Cursor {
                                    base: p,
                                    step,
                                    stepped: true,
                                }
                            }
                            (WrapVal::Arg(a_reg), WrapVal::Arg(b_reg)) if a_reg != b_reg => {
                                if rd == rs {
                                    WrapVal::Cursor {
                                        base: a_reg,
                                        step: ChunkStep::Reg {
                                            reg: b_reg,
                                            is_end: false,
                                        },
                                        stepped: true,
                                    }
                                } else if rd == rt {
                                    WrapVal::Cursor {
                                        base: b_reg,
                                        step: ChunkStep::Reg {
                                            reg: a_reg,
                                            is_end: false,
                                        },
                                        stepped: true,
                                    }
                                } else {
                                    WrapVal::Unknown
                                }
                            }
                            _ => WrapVal::Unknown,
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
                        (WrapVal::Arg(l), WrapVal::Arg(l2)) if l == l2 => {
                            effects
                                .reduced_steps
                                .insert((l, ChunkStep::Reg { reg: l, is_end: false }));
                            WrapVal::Rem {
                                reg: l,
                                cap: None,
                                reduced: true,
                            }
                        }
                        (
                            WrapVal::Arg(l),
                            WrapVal::Chunk { reg: l2, cap } | WrapVal::Rem { reg: l2, cap, .. },
                        )
                        | (
                            WrapVal::Rem {
                                reg: l,
                                cap,
                                reduced: false,
                            },
                            WrapVal::Arg(l2),
                        ) if l == l2 => {
                            effects
                                .reduced_steps
                                .insert((l, ChunkStep::Reg { reg: l, is_end: false }));
                            WrapVal::Rem {
                                reg: l,
                                cap,
                                reduced: true,
                            }
                        }
                        (
                            WrapVal::Rem {
                                reg: l,
                                cap: c1,
                                reduced: false,
                            },
                            WrapVal::Chunk { reg: l2, cap: c2 }
                            | WrapVal::Rem {
                                reg: l2, cap: c2, ..
                            },
                        ) if l == l2 => {
                            if let Some(cap) = merge_optional_cap(c1, c2) {
                                effects
                                    .reduced_steps
                                    .insert((l, ChunkStep::Reg { reg: l, is_end: false }));
                                WrapVal::Rem {
                                    reg: l,
                                    cap,
                                    reduced: true,
                                }
                            } else {
                                WrapVal::Unknown
                            }
                        }
                        (WrapVal::Arg(l), WrapVal::Const(c)) if is_chunk_cap(c) => {
                            effects.reduced_steps.insert((l, ChunkStep::Fixed(c)));
                            WrapVal::Rem {
                                reg: l,
                                cap: Some(c),
                                reduced: true,
                            }
                        }
                        (
                            WrapVal::Rem {
                                reg: l,
                                cap,
                                reduced: false,
                            },
                            WrapVal::Const(c),
                        ) if is_chunk_cap(c) => {
                            if let Some(merged) = merge_optional_cap(cap, Some(c)) {
                                effects.reduced_steps.insert((l, ChunkStep::Fixed(c)));
                                WrapVal::Rem {
                                    reg: l,
                                    cap: merged,
                                    reduced: true,
                                }
                            } else {
                                WrapVal::Unknown
                            }
                        }
                        (
                            WrapVal::EndMinusStart { start, end },
                            WrapVal::EndMinusStart {
                                start: s2,
                                end: e2,
                            },
                        ) if start == s2 && end == e2 => {
                            effects.reduced_steps.insert((
                                end,
                                ChunkStep::Reg {
                                    reg: end,
                                    is_end: true,
                                },
                            ));
                            WrapVal::RemEndMinusStart {
                                start,
                                end,
                                cap: None,
                                reduced: true,
                            }
                        }
                        (
                            WrapVal::EndMinusStart { start, end },
                            WrapVal::ChunkEndMinusStart {
                                start: s2,
                                end: e2,
                                cap,
                            }
                            | WrapVal::RemEndMinusStart {
                                start: s2,
                                end: e2,
                                cap,
                                ..
                            },
                        )
                        | (
                            WrapVal::RemEndMinusStart {
                                start,
                                end,
                                cap,
                                reduced: false,
                            },
                            WrapVal::EndMinusStart {
                                start: s2,
                                end: e2,
                            },
                        ) if start == s2 && end == e2 => {
                            effects.reduced_steps.insert((
                                end,
                                ChunkStep::Reg {
                                    reg: end,
                                    is_end: true,
                                },
                            ));
                            WrapVal::RemEndMinusStart {
                                start,
                                end,
                                cap,
                                reduced: true,
                            }
                        }
                        (
                            WrapVal::RemEndMinusStart {
                                start,
                                end,
                                cap: c1,
                                reduced: false,
                            },
                            WrapVal::ChunkEndMinusStart {
                                start: s2,
                                end: e2,
                                cap: c2,
                            }
                            | WrapVal::RemEndMinusStart {
                                start: s2,
                                end: e2,
                                cap: c2,
                                ..
                            },
                        ) if start == s2 && end == e2 => {
                            if let Some(cap) = merge_optional_cap(c1, c2) {
                                effects.reduced_steps.insert((
                                    end,
                                    ChunkStep::Reg {
                                        reg: end,
                                        is_end: true,
                                    },
                                ));
                                WrapVal::RemEndMinusStart {
                                    start,
                                    end,
                                    cap,
                                    reduced: true,
                                }
                            } else {
                                WrapVal::Unknown
                            }
                        }
                        (WrapVal::EndMinusStart { start, end }, WrapVal::Const(c))
                            if is_chunk_cap(c) =>
                        {
                            effects.reduced_steps.insert((end, ChunkStep::Fixed(c)));
                            WrapVal::RemEndMinusStart {
                                start,
                                end,
                                cap: Some(c),
                                reduced: true,
                            }
                        }
                        (
                            WrapVal::RemEndMinusStart {
                                start,
                                end,
                                cap,
                                reduced: false,
                            },
                            WrapVal::Const(c),
                        ) if is_chunk_cap(c) => {
                            if let Some(merged) = merge_optional_cap(cap, Some(c)) {
                                effects.reduced_steps.insert((end, ChunkStep::Fixed(c)));
                                WrapVal::RemEndMinusStart {
                                    start,
                                    end,
                                    cap: merged,
                                    reduced: true,
                                }
                            } else {
                                WrapVal::Unknown
                            }
                        }
                        _ => WrapVal::Unknown,
                    };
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
            let value = match state.regs[rs] {
                WrapVal::Stack(sp) => sp
                    .checked_add(imm)
                    .map_or(WrapVal::Unknown, WrapVal::Stack),
                WrapVal::Const(c) => WrapVal::Const(c.wrapping_add(imm as u32)),
                val @ (WrapVal::Arg(_)
                | WrapVal::Cursor { .. }
                | WrapVal::Chunk { .. }
                | WrapVal::Rem { .. }
                | WrapVal::EndMinusStart { .. }
                | WrapVal::ChunkEndMinusStart { .. }
                | WrapVal::RemEndMinusStart { .. })
                    if imm == 0 =>
                {
                    val
                }
                base @ (WrapVal::Arg(_) | WrapVal::Cursor { .. })
                    if imm > 0 && is_chunk_cap(imm as u32) =>
                {
                    advance_cursor(base, ChunkStep::Fixed(imm as u32))
                }
                WrapVal::Arg(l) if imm < 0 && is_chunk_cap(imm.unsigned_abs()) => {
                    let step = imm.unsigned_abs();
                    effects.reduced_steps.insert((l, ChunkStep::Fixed(step)));
                    WrapVal::Rem {
                        reg: l,
                        cap: Some(step),
                        reduced: true,
                    }
                }
                WrapVal::Rem {
                    reg: l,
                    cap,
                    reduced: false,
                } if imm < 0 && is_chunk_cap(imm.unsigned_abs()) => {
                    let step = imm.unsigned_abs();
                    if let Some(merged) = merge_optional_cap(cap, Some(step)) {
                        effects.reduced_steps.insert((l, ChunkStep::Fixed(step)));
                        WrapVal::Rem {
                            reg: l,
                            cap: merged,
                            reduced: true,
                        }
                    } else {
                        WrapVal::Unknown
                    }
                }
                WrapVal::EndMinusStart { start, end }
                    if imm < 0 && is_chunk_cap(imm.unsigned_abs()) =>
                {
                    let step = imm.unsigned_abs();
                    effects.reduced_steps.insert((end, ChunkStep::Fixed(step)));
                    WrapVal::RemEndMinusStart {
                        start,
                        end,
                        cap: Some(step),
                        reduced: true,
                    }
                }
                WrapVal::RemEndMinusStart {
                    start,
                    end,
                    cap,
                    reduced: false,
                } if imm < 0 && is_chunk_cap(imm.unsigned_abs()) => {
                    let step = imm.unsigned_abs();
                    if let Some(merged) = merge_optional_cap(cap, Some(step)) {
                        effects.reduced_steps.insert((end, ChunkStep::Fixed(step)));
                        WrapVal::RemEndMinusStart {
                            start,
                            end,
                            cap: merged,
                            reduced: true,
                        }
                    } else {
                        WrapVal::Unknown
                    }
                }
                _ => WrapVal::Unknown,
            };
            state.set_reg(rt, value);
        }
        0x0d => {
            // ori
            let value = match state.regs[rs] {
                WrapVal::Const(c) => WrapVal::Const(c | uimm),
                val if uimm == 0 => val,
                _ => WrapVal::Unknown,
            };
            state.set_reg(rt, value);
        }
        0x0f => {
            // lui
            state.set_reg(rt, WrapVal::Const(uimm << 16));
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
            state.set_reg(rt, value);
        }
        0x2b => {
            // sw
            if matches!(state.regs[rt], WrapVal::Stack(_)) {
                state.stack_addr_escaped = true;
            }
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
        // sb / sh / sd: aligned or sub-word/doubleword stores.
        0x28 => state.apply_store_invalidation(state.regs[rs], imm, !0, 1),
        0x29 => state.apply_store_invalidation(state.regs[rs], imm, !0, 2),
        0x3f => {
            if matches!(state.regs[rt], WrapVal::Stack(_)) {
                state.stack_addr_escaped = true;
            }
            state.apply_store_invalidation(state.regs[rs], imm, !0, 8);
        }
        // swl / swr: unaligned word stores affecting the enclosing 4-byte aligned word.
        0x2a | 0x2e => state.apply_store_invalidation(state.regs[rs], imm, !3, 4),
        // sdl / sdr: unaligned doubleword stores affecting the enclosing 8-byte doubleword.
        0x2c | 0x2d => {
            if matches!(state.regs[rt], WrapVal::Stack(_)) {
                state.stack_addr_escaped = true;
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
        0x0a | 0x0b | 0x0c | 0x0e | 0x18..=0x27 | 0x30 | 0x34 | 0x37 => {
            state.set_reg(rt, WrapVal::Unknown);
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

struct PassResult {
    dma_call_state: WrapState,
    reduced_in_blocks: BTreeMap<usize, BTreeSet<(u8, ChunkStep)>>,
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
    let mut reduced_in_blocks: BTreeMap<usize, BTreeSet<(u8, ChunkStep)>> = BTreeMap::new();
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
                    state.reset_stepped_after_dma_call();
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

        if !effects.reduced_steps.is_empty() {
            reduced_in_blocks
                .entry(block_idx)
                .or_default()
                .extend(effects.reduced_steps);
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
        // Chunked loop: both cursors must advance by the EXACT SAME contiguous
        // step, that step must match the DMA chunk size expression, and the
        // loop body must reduce remaining size by that exact step.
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
        let dma_chunk_cap = if size_is_end {
            match f_len {
                WrapVal::ChunkEndMinusStart { start, end, cap }
                | WrapVal::RemEndMinusStart {
                    start, end, cap, ..
                } if start == dev_reg && end == size_reg => cap,
                _ => return None,
            }
        } else {
            match f_len {
                WrapVal::Chunk { reg, cap } | WrapVal::Rem { reg, cap, .. } if reg == size_reg => {
                    cap
                }
                _ => return None,
            }
        };
        let step_matches_dma = match dev_step {
            ChunkStep::Reg { reg, is_end } => reg == size_reg && is_end == size_is_end,
            ChunkStep::Fixed(c) => dma_chunk_cap == Some(c),
        };
        let reduces_by_same_step = loop_blocks.iter().any(|b| {
            full_pass
                .reduced_in_blocks
                .get(b)
                .is_some_and(|steps| steps.contains(&(size_reg, dev_step)))
        });
        if !step_matches_dma || !reduces_by_same_step {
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
    fn infers_chunked_loop_wrapper_and_rejects_mismatched_step_and_write_branch() {
        let base = 0x8000_0400u32;
        let wrapper_va = base + 0x20;
        let recv_va = base + 0x140;
        let pi_va = base + 0x160;

        enum Variant {
            Valid,
            BranchToWrite,
            DevStepsByFour,
            BothStepByFour,
            DevStepsTwicePerIteration,
            DevStepsByRemainder,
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
            // Loop header at w + 5:
            words[w + 5] = i_type(0x0b, 18, 2, 0x4001); // sltiu $v0, $s2, 0x4001
            words[w + 6] = i_type(0x05, 2, 0, 2); // bne $v0, $zero, w+9
            words[w + 7] = r_type(18, 0, 19, 0x21); // (delay) $s3 = rem
            words[w + 8] = i_type(0x09, 0, 19, 0x4000); // $s3 = 0x4000
            words[w + 9] = if matches!(variant, Variant::BranchToWrite) {
                i_type(0x05, 7, 0, 2)
            } else {
                NOP
            };
            words[w + 10] = i_type(0x09, 0, 6, 0);
            words[w + 11] = if matches!(variant, Variant::BranchToWrite) {
                i_type(0x09, 0, 6, 1)
            } else {
                NOP
            };
            words[w + 12] = r_type(16, 0, 7, 0x21);
            words[w + 13] = i_type(0x2b, 29, 17, 0x10);
            words[w + 14] = jal(pi_va);
            words[w + 15] = i_type(0x2b, 29, 19, 0x14);
            words[w + 16] = jal(recv_va);
            words[w + 17] = NOP;
            words[w + 18] = match variant {
                Variant::DevStepsByFour | Variant::BothStepByFour => i_type(0x09, 16, 16, 4),
                Variant::DevStepsByRemainder => r_type(16, 18, 16, 0x21),
                _ => r_type(16, 19, 16, 0x21),
            };
            words[w + 19] = match variant {
                Variant::BothStepByFour => i_type(0x09, 17, 17, 4),
                _ => r_type(17, 19, 17, 0x21),
            };
            words[w + 20] = r_type(18, 19, 18, 0x23);
            words[w + 21] = i_type(0x05, 18, 0, -17);
            words[w + 22] = match variant {
                Variant::DevStepsTwicePerIteration => r_type(16, 19, 16, 0x21),
                _ => NOP,
            };
            words[w + 23] = i_type(0x23, 29, 31, 0x2c);
            words[w + 24] = JR_RA;
            words[w + 25] = i_type(0x09, 29, 29, 0x30);
            words
        };

        let ok = infer_pi_start_dma_wrappers(
            &make_image(Variant::Valid),
            base,
            VirtualAddress::new(pi_va),
        );
        assert_eq!(ok.len(), 1);
        assert!(ok[0].chunked);
        assert!(!ok[0].size_is_end);
        assert_eq!(ok[0].device_register, 4);
        assert_eq!(ok[0].dram_register, 5);
        assert_eq!(ok[0].size_register, 6);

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
}

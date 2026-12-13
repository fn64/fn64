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

/// Identifies the exact value being compared against a chunk cap (`rem <= cap`
/// vs `rem >= cap`), distinguishing the loop's reduced remaining length
/// (`from_rem == true`) from an unreduced entry argument (`from_rem == false`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum RemSubject {
    Arg { reg: u8, from_rem: bool },
    EndMinusStart { start: u8, end: u8, from_rem: bool },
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

/// The exact step size advancing cursors and reducing remaining byte count in a
/// chunked DMA loop. Both `dev` and `dram` cursors, the DMA `nbytes` argument,
/// and the loop size reduction must agree on one contiguous verified step.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ChunkStep {
    Fixed(u32),
    Chunk {
        reg: u8,
        is_end: bool,
        cap: u32,
        origin: ClampOrigin,
    },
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
    /// Result of comparing a remaining-length subject against a chunk cap via
    /// `slti`/`sltiu`/`slt`/`sltu`. `tested_regs` tracks GPRs still guaranteed
    /// equal to the compared value.
    Cmp {
        subject: RemSubject,
        bound: u32,
        kind: CmpKind,
        tested_regs: u32,
    },
    /// Verified `min(rem, cap)` chunk size synthesized at a controlling
    /// min-clamp branch merge (`origin`), passed to `osPiStartDma` and added to
    /// cursors / subtracted from remainder.
    Chunk {
        reg: u8,
        cap: u32,
        origin: ClampOrigin,
        from_rem: bool,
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
        cap: u32,
        origin: ClampOrigin,
        from_rem: bool,
    },
    RemEndMinusStart {
        start: u8,
        end: u8,
        cap: Option<u32>,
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
            from_rem: false,
        }),
        WrapVal::Rem { reg, .. } => Some(RemSubject::Arg {
            reg,
            from_rem: true,
        }),
        WrapVal::EndMinusStart { start, end } => Some(RemSubject::EndMinusStart {
            start,
            end,
            from_rem: false,
        }),
        WrapVal::RemEndMinusStart { start, end, .. } => Some(RemSubject::EndMinusStart {
            start,
            end,
            from_rem: true,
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
            // `Chunk` / `ChunkEndMinusStart` are NEVER fabricated by an
            // arbitrary `(Arg|Rem, Const)` join (which would admit `max(rem, cap)`
            // or unrelated branches). They are synthesized exclusively at a
            // verified min-clamp merge in `synthesize_min_clamp_chunks` and
            // only join with an identical `(reg, cap, origin)` chunk.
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
            (
                Chunk {
                    reg: l,
                    cap: c1,
                    origin: o1,
                    from_rem: f1,
                },
                Chunk {
                    reg: l2,
                    cap: c2,
                    origin: o2,
                    from_rem: f2,
                },
            ) if l == l2 && c1 == c2 && o1 == o2 => Chunk {
                reg: l,
                cap: c1,
                origin: o1,
                from_rem: f1 && f2,
            },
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
            (
                ChunkEndMinusStart {
                    start,
                    end,
                    cap: c1,
                    origin: o1,
                    from_rem: f1,
                },
                ChunkEndMinusStart {
                    start: s2,
                    end: e2,
                    cap: c2,
                    origin: o2,
                    from_rem: f2,
                },
            ) if start == s2 && end == e2 && c1 == c2 && o1 == o2 => ChunkEndMinusStart {
                start,
                end,
                cap: c1,
                origin: o1,
                from_rem: f1 && f2,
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
    /// Equivalence classes of GPRs guaranteed to hold the exact same 32-bit
    /// runtime value on all paths reaching this state (`copy_of[r]` always has
    /// bit `r` set).
    copy_of: [u32; 32],
    /// Path-local `rem <= cap` / `rem >= cap` guard from a controlling branch.
    rem_guard: Option<RemGuard>,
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
        let mut copy_of = [0u32; 32];
        for (idx, mask) in copy_of.iter_mut().enumerate() {
            *mask = 1u32 << idx;
        }
        Self {
            regs,
            stack: BTreeMap::new(),
            copy_of,
            rem_guard: None,
            stack_addr_escaped: false,
        }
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
        let mut copy_of = [0u32; 32];
        for (idx, slot) in copy_of.iter_mut().enumerate() {
            *slot = (self.copy_of[idx] & other.copy_of[idx]) | (1u32 << idx);
        }
        Self {
            regs,
            stack,
            copy_of,
            rem_guard: RemGuard::join(&self.rem_guard, &other.rem_guard),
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
        self.rem_guard = None;
    }

    fn clear_stack(&mut self) {
        self.stack.clear();
        if let Some(RemGuard::Le { stack_slots, .. }) = &mut self.rem_guard {
            stack_slots.clear();
        }
    }

    fn clobber_call(&mut self, callee_arg_area_bytes: i32) {
        for reg in [
            1usize, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 24, 25, 31,
        ] {
            self.detach_reg_aliases(reg);
            self.regs[reg] = WrapVal::Unknown;
        }
        if self.stack_addr_escaped {
            self.clear_stack();
            return;
        }
        // Without an escaped stack pointer, MIPS o32 permits a callee to write
        // its own incoming argument area (`$sp + 0 .. $sp + arg_area_bytes`)
        // and below `$sp`, while preserving the caller's saved frame locals.
        if let WrapVal::Stack(sp) = self.regs[29] {
            if let Some(preserved_floor) = sp.checked_add(callee_arg_area_bytes) {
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
        // Only a verified min-clamp `Chunk` / `ChunkEndMinusStart` (never raw
        // `Arg`, `EndMinusStart`, un-clamped `Rem`, or unverified joins) or a
        // matching fixed cap is a valid per-iteration chunk step addend.
        WrapVal::Chunk {
            reg, cap, origin, ..
        } => Some(ChunkStep::Chunk {
            reg,
            is_end: false,
            cap,
            origin,
        }),
        WrapVal::ChunkEndMinusStart {
            end, cap, origin, ..
        } => Some(ChunkStep::Chunk {
            reg: end,
            is_end: true,
            cap,
            origin,
        }),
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
                        (
                            WrapVal::Arg(l),
                            WrapVal::Chunk {
                                reg: l2,
                                cap,
                                origin,
                                ..
                            },
                        ) if l == l2 => {
                            reduced_rem = true;
                            effects.reduced_steps.insert((
                                l,
                                ChunkStep::Chunk {
                                    reg: l,
                                    is_end: false,
                                    cap,
                                    origin,
                                },
                            ));
                            WrapVal::Rem {
                                reg: l,
                                cap: Some(cap),
                                reduced: true,
                            }
                        }
                        (
                            WrapVal::Rem {
                                reg: l,
                                cap: c1,
                                reduced: false,
                            },
                            WrapVal::Chunk {
                                reg: l2,
                                cap: c2,
                                origin,
                                ..
                            },
                        ) if l == l2 => {
                            if let Some(cap_opt) = merge_optional_cap(c1, Some(c2)) {
                                reduced_rem = true;
                                effects.reduced_steps.insert((
                                    l,
                                    ChunkStep::Chunk {
                                        reg: l,
                                        is_end: false,
                                        cap: c2,
                                        origin,
                                    },
                                ));
                                WrapVal::Rem {
                                    reg: l,
                                    cap: cap_opt,
                                    reduced: true,
                                }
                            } else {
                                WrapVal::Unknown
                            }
                        }
                        (WrapVal::Arg(l), WrapVal::Const(c)) if is_chunk_cap(c) => {
                            reduced_rem = true;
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
                                reduced_rem = true;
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
                            WrapVal::ChunkEndMinusStart {
                                start: s2,
                                end: e2,
                                cap,
                                origin,
                                ..
                            },
                        ) if start == s2 && end == e2 => {
                            reduced_rem = true;
                            effects.reduced_steps.insert((
                                end,
                                ChunkStep::Chunk {
                                    reg: end,
                                    is_end: true,
                                    cap,
                                    origin,
                                },
                            ));
                            WrapVal::RemEndMinusStart {
                                start,
                                end,
                                cap: Some(cap),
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
                                origin,
                                ..
                            },
                        ) if start == s2 && end == e2 => {
                            if let Some(cap_opt) = merge_optional_cap(c1, Some(c2)) {
                                reduced_rem = true;
                                effects.reduced_steps.insert((
                                    end,
                                    ChunkStep::Chunk {
                                        reg: end,
                                        is_end: true,
                                        cap: c2,
                                        origin,
                                    },
                                ));
                                WrapVal::RemEndMinusStart {
                                    start,
                                    end,
                                    cap: cap_opt,
                                    reduced: true,
                                }
                            } else {
                                WrapVal::Unknown
                            }
                        }
                        (WrapVal::EndMinusStart { start, end }, WrapVal::Const(c))
                            if is_chunk_cap(c) =>
                        {
                            reduced_rem = true;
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
                                reduced_rem = true;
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
                    if reduced_rem {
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
                let mut reduced_rem = false;
                let value = match state.regs[rs] {
                    WrapVal::Stack(sp) => sp
                        .checked_add(imm)
                        .map_or(WrapVal::Unknown, WrapVal::Stack),
                    WrapVal::Const(c) => WrapVal::Const(c.wrapping_add(imm as u32)),
                    base @ (WrapVal::Arg(_) | WrapVal::Cursor { .. })
                        if imm > 0 && is_chunk_cap(imm as u32) =>
                    {
                        advance_cursor(base, ChunkStep::Fixed(imm as u32))
                    }
                    WrapVal::Arg(l) if imm < 0 && is_chunk_cap(imm.unsigned_abs()) => {
                        let step = imm.unsigned_abs();
                        reduced_rem = true;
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
                            reduced_rem = true;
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
                        reduced_rem = true;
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
                            reduced_rem = true;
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
                if reduced_rem {
                    state.rem_guard = None;
                }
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
            state.set_reg(rt, value);
            if from_le_slot && rt != 0 {
                if let Some(RemGuard::Le { regs, .. }) = &mut state.rem_guard {
                    *regs |= 1u32 << rt;
                }
            }
        }
        0x2b => {
            // sw
            if matches!(state.regs[rt], WrapVal::Stack(_)) {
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
                        }
                    } else {
                        state.clear_stack();
                    }
                }
                WrapVal::Const(_) => {
                    // Static global store (e.g. global OSIoMesg); disjoint from stack.
                }
                _ => {
                    state.clear_stack();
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
        0x0c | 0x0e | 0x18..=0x27 | 0x30 | 0x34 | 0x37 => {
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
            RemSubject::Arg { reg, from_rem } => WrapVal::Chunk {
                reg,
                cap,
                origin,
                from_rem,
            },
            RemSubject::EndMinusStart {
                start,
                end,
                from_rem,
            } => WrapVal::ChunkEndMinusStart {
                start,
                end,
                cap,
                origin,
                from_rem,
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
    reduced_in_blocks: BTreeMap<usize, BTreeSet<(u8, ChunkStep)>>,
}

fn run_wrapper_pass(
    cfg: &WrapCfg,
    window: &[u32],
    os_pi_start_dma: u32,
    allow_backedges: bool,
) -> Option<PassResult> {
    // Store per-predecessor-edge incoming states and recompute each block's
    // entry state cleanly as the join over its active incoming edges, avoiding
    // stale transient joins (so `Chunk` is only ever formed by joining an
    // unclamped length with a constant cap, never by joining `Arg` with `Chunk`).
    let mut edge_in: Vec<BTreeMap<(usize, u8), WrapState>> = vec![BTreeMap::new(); cfg.blocks.len()];
    edge_in[0].insert((usize::MAX, 0), WrapState::entry());
    let mut incoming: Vec<Option<WrapState>> = vec![None; cfg.blocks.len()];
    incoming[0] = Some(WrapState::entry());
    let mut worklist = BTreeSet::from([0usize]);
    let mut dma_call_state: Option<WrapState> = None;
    let mut reduced_in_blocks: BTreeMap<usize, BTreeSet<(u8, ChunkStep)>> = BTreeMap::new();
    let mut steps = 0usize;

    while let Some(block_idx) = worklist.pop_first() {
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
                    exec_wrap_word(&mut state, word, &mut effects);
                }
                exec_wrap_word(&mut state, window[block.end - 1], &mut effects);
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
                    exec_wrap_word(&mut state, word, &mut effects);
                }
                let branch_word = window[block.end - 2];
                let delay_word = window[block.end - 1];
                let guards = extract_branch_rem_guards(branch_word, block_idx, &state);
                let mut taken_state = state.clone();
                let mut fall_state = state;
                if let Some((taken_guard, fall_guard)) = guards {
                    taken_state.rem_guard = Some(taken_guard);
                    fall_state.rem_guard = Some(fall_guard);
                }
                exec_wrap_word(&mut taken_state, delay_word, &mut effects);
                if !*likely {
                    exec_wrap_word(&mut fall_state, delay_word, &mut effects);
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
                    exec_wrap_word(&mut state, word, &mut effects);
                }
                exec_wrap_word(&mut state, window[block.end - 1], &mut effects);
                if *target_va == os_pi_start_dma {
                    dma_call_state = Some(state.clone());
                    state.clobber_call(0x1c);
                    state.reset_stepped_after_dma_call();
                } else {
                    state.clobber_call(0x10);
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
            WrapTerm::Return => {
                for &word in &window[block.start..block.end - 2] {
                    exec_wrap_word(&mut state, word, &mut effects);
                }
                exec_wrap_word(&mut state, window[block.end - 1], &mut effects);
            }
        }

        if effects.reduced_steps.is_empty() {
            reduced_in_blocks.remove(&block_idx);
        } else {
            reduced_in_blocks.insert(block_idx, effects.reduced_steps);
        }
    }

    Some(PassResult {
        dma_call_state: dma_call_state?,
        reduced_in_blocks,
    })
}

#[allow(clippy::too_many_arguments)]
fn propagate_edge(
    cfg: &WrapCfg,
    source_block_idx: usize,
    edge_tag: u8,
    source_word_start: usize,
    target_word_start: usize,
    outgoing: &WrapState,
    allow_backedges: bool,
    edge_in: &mut [BTreeMap<(usize, u8), WrapState>],
    incoming: &mut [Option<WrapState>],
    worklist: &mut BTreeSet<usize>,
) {
    if !allow_backedges && target_word_start <= source_word_start {
        return;
    }
    let Some(&succ_idx) = cfg.by_start.get(&target_word_start) else {
        return;
    };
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
    let mut joined: Option<WrapState> = None;
    for state in edge_in[succ_idx].values() {
        joined = Some(match joined {
            Some(prev) => prev.join(state),
            None => state.clone(),
        });
    }
    if let Some(joined_state) = joined.as_mut() {
        synthesize_min_clamp_chunks(succ_idx, &edge_in[succ_idx], joined_state);
    }
    if incoming[succ_idx] != joined {
        incoming[succ_idx] = joined;
        worklist.insert(succ_idx);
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
        // In a chunked loop, `f_len` MUST be a verified min-clamp `Chunk`
        // derived from the loop's reduced remaining length (`from_rem == true`),
        // never an unclamped `Rem` or unreduced entry `Arg`.
        let (dma_chunk_cap, dma_chunk_origin) = if size_is_end {
            match f_len {
                WrapVal::ChunkEndMinusStart {
                    start,
                    end,
                    cap,
                    origin,
                    from_rem: true,
                } if start == dev_reg && end == size_reg => (cap, origin),
                _ => return None,
            }
        } else {
            match f_len {
                WrapVal::Chunk {
                    reg,
                    cap,
                    origin,
                    from_rem: true,
                } if reg == size_reg => (cap, origin),
                _ => return None,
            }
        };
        let expected_chunk_step = ChunkStep::Chunk {
            reg: size_reg,
            is_end: size_is_end,
            cap: dma_chunk_cap,
            origin: dma_chunk_origin,
        };
        let step_matches_dma = match dev_step {
            ChunkStep::Chunk { .. } => dev_step == expected_chunk_step,
            ChunkStep::Fixed(c) => c == dma_chunk_cap,
        };
        let reduces_by_same_step = loop_blocks.iter().any(|b| {
            full_pass.reduced_in_blocks.get(b).is_some_and(|steps| {
                steps.contains(&(size_reg, dev_step))
                    || (matches!(dev_step, ChunkStep::Fixed(_))
                        && steps.contains(&(size_reg, expected_chunk_step)))
            })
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
                _ => NOP,
            };
            words[w + 11] = i_type(0x09, 0, 6, 0);
            words[w + 12] = match variant {
                Variant::BranchToWrite => i_type(0x09, 0, 6, 1),
                Variant::DevStepsByConditionallyClampedArg => r_type(19, 0, 20, 0x21), // $s4 = $s3 only on fallthrough
                Variant::DevStepsByInverseClampMax => i_type(0x09, 0, 20, 0x4000), // $s4 = 0x4000 when rem <= 0x4000 -> max(rem, 0x4000)!
                _ => NOP,
            };
            words[w + 13] = r_type(16, 0, 7, 0x21);
            words[w + 14] = i_type(0x2b, 29, 17, 0x10);
            words[w + 15] = jal(pi_va);
            words[w + 16] = i_type(0x2b, 29, 19, 0x14);
            words[w + 17] = jal(recv_va);
            words[w + 18] = NOP;
            words[w + 19] = match variant {
                Variant::DevStepsByFour | Variant::BothStepByFour => i_type(0x09, 16, 16, 4),
                Variant::DevStepsByRemainder => r_type(16, 18, 16, 0x21),
                Variant::DevStepsByOriginalArg
                | Variant::DevStepsByConditionallyClampedArg
                | Variant::DevStepsByInverseClampMax => r_type(16, 20, 16, 0x21),
                _ => r_type(16, 19, 16, 0x21),
            };
            words[w + 20] = match variant {
                Variant::BothStepByFour => i_type(0x09, 17, 17, 4),
                _ => r_type(17, 19, 17, 0x21),
            };
            words[w + 21] = r_type(18, 19, 18, 0x23);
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

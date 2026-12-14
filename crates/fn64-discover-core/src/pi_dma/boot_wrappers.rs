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
            words,
            image_va_start,
            &words[entry_index..window_end],
            entry_va,
            os_pi_start_dma.get(),
            context,
        ) {
            wrapper.callers = caller_sites;
            admitted.push(wrapper);
        }
    }

    admitted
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

    fn join_strict(&self, other: &Self) -> Self {
        let mut regs = [WrapVal::Bottom; 32];
        for (idx, slot) in regs.iter_mut().enumerate() {
            *slot = self.regs[idx].join_strict(other.regs[idx]);
        }
        regs[0] = WrapVal::Const(0);
        let mut stack = BTreeMap::new();
        for (&offset, &left) in &self.stack {
            if let Some(&right) = other.stack.get(&offset) {
                let merged = left.join_strict(right);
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
            exit_proof: ExhaustedProof::join(self.exit_proof, other.exit_proof),
            stack_addr_escaped: self.stack_addr_escaped || other.stack_addr_escaped,
            min_escaped_stack_offset: match (
                self.min_escaped_stack_offset,
                other.min_escaped_stack_offset,
            ) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            },
        }
    }

    fn join_loop_header(&self, back: &Self) -> Self {
        let mut regs = [WrapVal::Bottom; 32];
        for (idx, slot) in regs.iter_mut().enumerate() {
            *slot = self.regs[idx].join_loop_header(back.regs[idx]);
        }
        regs[0] = WrapVal::Const(0);
        let mut stack = BTreeMap::new();
        for (&offset, &left) in &self.stack {
            if let Some(&right) = back.stack.get(&offset) {
                let merged = left.join_loop_header(right);
                if merged != WrapVal::Unknown {
                    stack.insert(offset, merged);
                }
            }
        }
        let mut copy_of = [0u32; 32];
        for (idx, slot) in copy_of.iter_mut().enumerate() {
            *slot = (self.copy_of[idx] & back.copy_of[idx]) | (1u32 << idx);
        }
        Self {
            regs,
            stack,
            copy_of,
            rem_guard: None,
            exit_proof: None,
            stack_addr_escaped: self.stack_addr_escaped || back.stack_addr_escaped,
            min_escaped_stack_offset: match (
                self.min_escaped_stack_offset,
                back.min_escaped_stack_offset,
            ) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            },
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
        self.stack.clear();
        if let Some(RemGuard::Le { stack_slots, .. }) = &mut self.rem_guard {
            stack_slots.clear();
        }
    }

    fn clobber_call(&mut self, callee_arg_area_bytes: i32) {
        // Clobber every register not proven preserved across verified callees
        // (`$s0..$s7` = 16..=23, `$sp` = 29, `$fp` = 30), including `$k0`, `$k1`, `$gp`, `$ra`.
        for reg in [
            1usize, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 24, 25, 26, 27, 28, 31,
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
                ControlOp::Trap | ControlOp::Invalid { .. } => return None,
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
        let escaped_off = if matches!(state.regs[rs], WrapVal::Stack(_)) {
            match state.regs[rt] {
                WrapVal::Stack(sp_off) => sp_off,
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
                                (WrapVal::Arg(_) | WrapVal::Cursor { .. }, other)
                                    if step_from_addend(other).is_some() =>
                                {
                                    let (step, looped) = step_from_addend(other).unwrap();
                                    advance_cursor(a, step, looped)
                                }
                                (other, WrapVal::Arg(_) | WrapVal::Cursor { .. })
                                    if step_from_addend(other).is_some() =>
                                {
                                    let (step, looped) = step_from_addend(other).unwrap();
                                    advance_cursor(b, step, looped)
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
    /// Caller-supplied pointer argument (`$a0..$a3`) plus a proven non-negative
    /// byte offset `<= 0x7fff`. Because every wrapper call proves
    /// `min_escaped_stack_offset >= caller_sp + 0x10` and `!sp_escaped`, stores
    /// at non-negative offsets from `CallerPtr` cannot alias `[current_sp, 0x10)`.
    CallerPtr(u32),
    /// Pointer loaded from a constant static address (e.g. `*__osRunningThread`)
    /// plus a proven non-negative byte offset `<= 0x7fff`.
    GlobalPtr(u32),
    Const(u32),
    Unknown,
}

impl CalleeVal {
    fn join(self, other: Self) -> Self {
        match (self, other) {
            (CalleeVal::Bottom, x) | (x, CalleeVal::Bottom) => x,
            (a, b) if a == b => a,
            (CalleeVal::CallerPtr(a), CalleeVal::CallerPtr(b)) => CalleeVal::CallerPtr(a.max(b)),
            (CalleeVal::GlobalPtr(a), CalleeVal::GlobalPtr(b)) => CalleeVal::GlobalPtr(a.max(b)),
            _ => CalleeVal::Unknown,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CalleeState {
    regs: [CalleeVal; 32],
    /// Aligned 4-byte slots in the callee's active frame and (when
    /// `allow_caller_ptr` is enabled) the o32 incoming arg save area `< 0x10`.
    own_frame: BTreeMap<i32, CalleeVal>,
    sp_escaped: bool,
    allow_caller_ptr: bool,
    /// Set if any instruction mutates a `CallerPtr` via a negative offset or
    /// non-offset arithmetic; clears `own_frame` across subsequent nested calls.
    caller_ptr_mutated: bool,
}

impl CalleeState {
    fn entry(allow_caller_ptr: bool) -> Self {
        let mut regs = [CalleeVal::Unknown; 32];
        regs[0] = CalleeVal::Const(0);
        if allow_caller_ptr {
            for reg in 4..=7 {
                regs[reg] = CalleeVal::CallerPtr(0);
            }
        }
        for reg in 16..=23 {
            regs[reg] = CalleeVal::Initial(reg as u8);
        }
        regs[29] = CalleeVal::Sp(0);
        regs[30] = CalleeVal::Initial(30);
        regs[31] = CalleeVal::Initial(31);
        Self {
            regs,
            own_frame: BTreeMap::new(),
            sp_escaped: false,
            allow_caller_ptr,
            caller_ptr_mutated: false,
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
    }

    fn join(&self, other: &Self) -> Self {
        let mut regs = [CalleeVal::Bottom; 32];
        for (idx, slot) in regs.iter_mut().enumerate() {
            *slot = self.regs[idx].join(other.regs[idx]);
        }
        regs[0] = CalleeVal::Const(0);
        let mut own_frame = BTreeMap::new();
        for (&offset, &left) in &self.own_frame {
            if let Some(&right) = other.own_frame.get(&offset) {
                let merged = left.join(right);
                if merged != CalleeVal::Unknown {
                    own_frame.insert(offset, merged);
                }
            }
        }
        Self {
            regs,
            own_frame,
            sp_escaped: self.sp_escaped || other.sp_escaped,
            allow_caller_ptr: self.allow_caller_ptr && other.allow_caller_ptr,
            caller_ptr_mutated: self.caller_ptr_mutated || other.caller_ptr_mutated,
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
                true
            }
            CalleeVal::Const(_) => true,
            CalleeVal::CallerPtr(off) | CalleeVal::GlobalPtr(off)
                if imm >= 0 && off.saturating_add(imm as u32) <= 0x7fff =>
            {
                if self.sp_escaped {
                    return false;
                }
                if let CalleeVal::Sp(sp) = self.regs[29] {
                    self.own_frame.retain(|&slot, _| slot >= sp && slot < 0x10);
                } else {
                    self.own_frame.clear();
                }
                true
            }
            _ => {
                if self.sp_escaped {
                    return false;
                }
                self.own_frame.clear();
                true
            }
        }
    }

    fn clobber_nested_call(&mut self) {
        // Clobber every register not proven preserved across verified callees
        // (`$s0..$s7` = 16..=23, `$sp` = 29, `$fp` = 30), including `$k0`, `$k1`, `$gp`, `$ra`.
        for reg in [
            1usize, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 24, 25, 26, 27, 28, 31,
        ] {
            self.regs[reg] = CalleeVal::Unknown;
        }
        if self.sp_escaped || self.caller_ptr_mutated {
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

    // Track any non-monotone mutation of a `CallerPtr` (negative offset, ALU
    // combining, or escaping through non-stack store) so a callee cannot craft
    // a below-caller-`$sp` pointer and pass it into a nested helper.
    if state.allow_caller_ptr {
        let reads_caller_ptr = match op {
            0x00 => {
                let funct = word & 0x3f;
                let safe_copy =
                    matches!(funct, 0x21 | 0x25 | 0x2d) && (rs == 0 || rt == 0);
                !safe_copy
                    && (matches!(state.regs[rs], CalleeVal::CallerPtr(_))
                        || matches!(state.regs[rt], CalleeVal::CallerPtr(_)))
            }
            0x08 | 0x09 => {
                matches!(state.regs[rs], CalleeVal::CallerPtr(off) if imm < 0 || off.checked_add(imm as u32).is_none_or(|s| s > 0x7fff))
            }
            0x01..=0x07 | 0x14..=0x17 => false,
            0x20..=0x27 | 0x30 | 0x34 | 0x37 => false,
            0x28..=0x2e | 0x38 | 0x39 | 0x3a | 0x3c | 0x3d | 0x3e | 0x3f => {
                matches!(state.regs[rs], CalleeVal::CallerPtr(_) if imm < 0)
                    || (!matches!(state.regs[rs], CalleeVal::Sp(_))
                        && matches!(state.regs[rt], CalleeVal::CallerPtr(_)))
            }
            _ => matches!(state.regs[rs], CalleeVal::CallerPtr(_)),
        };
        if reads_caller_ptr {
            state.caller_ptr_mutated = true;
        }
    }

    match op {
        0x00 => {
            let funct = word & 0x3f;
            match funct {
                0x21 | 0x25 | 0x2d => {
                    let value = if rs == 0 {
                        state.regs[rt]
                    } else if rt == 0 {
                        state.regs[rs]
                    } else if funct == 0x21 {
                        match (state.regs[rs], state.regs[rt]) {
                            (CalleeVal::Const(x), CalleeVal::Const(y)) => {
                                CalleeVal::Const(x.wrapping_add(y))
                            }
                            _ => CalleeVal::Unknown,
                        }
                    } else if funct == 0x25 {
                        match (state.regs[rs], state.regs[rt]) {
                            (CalleeVal::Const(x), CalleeVal::Const(y)) => CalleeVal::Const(x | y),
                            _ => CalleeVal::Unknown,
                        }
                    } else {
                        CalleeVal::Unknown
                    };
                    state.set_reg(rd, value);
                }
                0x08 | 0x0f | 0x11 | 0x13 | 0x18..=0x1f | 0x30..=0x37 => {}
                _ => state.set_reg(rd, CalleeVal::Unknown),
            }
        }
        0x08 | 0x09 => {
            let value = if imm == 0 {
                state.regs[rs]
            } else {
                match state.regs[rs] {
                    CalleeVal::Sp(sp) => sp
                        .checked_add(imm)
                        .map_or(CalleeVal::Unknown, CalleeVal::Sp),
                    CalleeVal::CallerPtr(off) if imm > 0 => off
                        .checked_add(imm as u32)
                        .filter(|&sum| sum <= 0x7fff)
                        .map_or(CalleeVal::Unknown, CalleeVal::CallerPtr),
                    CalleeVal::GlobalPtr(off) if imm > 0 => off
                        .checked_add(imm as u32)
                        .filter(|&sum| sum <= 0x7fff)
                        .map_or(CalleeVal::Unknown, CalleeVal::GlobalPtr),
                    CalleeVal::Const(c) => CalleeVal::Const(c.wrapping_add(imm as u32)),
                    _ => CalleeVal::Unknown,
                }
            };
            state.set_reg(rt, value);
        }
        0x0d => {
            let value = if uimm == 0 {
                state.regs[rs]
            } else {
                match state.regs[rs] {
                    CalleeVal::Const(c) => CalleeVal::Const(c | uimm),
                    _ => CalleeVal::Unknown,
                }
            };
            state.set_reg(rt, value);
        }
        0x0f => state.set_reg(rt, CalleeVal::Const(uimm << 16)),
        0x23 => {
            // lw: read tracked slots in `[callee_sp, 0x10)` (own frame + o32
            // incoming arg save area); loads from constant globals yield `GlobalPtr(0)`
            // only for recognized `osRecvMesg` / `osStartThread` callees.
            let frame_limit = if state.allow_caller_ptr { 0x10 } else { 0 };
            let value = match state.regs[rs] {
                CalleeVal::Sp(sp) => sp
                    .checked_add(imm)
                    .filter(|&slot| slot < frame_limit && slot.rem_euclid(4) == 0)
                    .and_then(|slot| state.own_frame.get(&slot).copied())
                    .unwrap_or(CalleeVal::Unknown),
                CalleeVal::Const(_) if state.allow_caller_ptr => CalleeVal::GlobalPtr(0),
                _ => CalleeVal::Unknown,
            };
            state.set_reg(rt, value);
        }
        0x2b => {
            // sw
            if matches!(state.regs[rt], CalleeVal::Sp(_)) {
                state.sp_escaped = true;
            }
            match state.regs[rs] {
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
                }
                CalleeVal::Const(_) => {}
                CalleeVal::CallerPtr(off) | CalleeVal::GlobalPtr(off)
                    if imm >= 0 && off.saturating_add(imm as u32) <= 0x7fff =>
                {
                    if state.sp_escaped {
                        return false;
                    }
                    if let CalleeVal::Sp(sp) = state.regs[29] {
                        state.own_frame.retain(|&slot, _| slot >= sp && slot < 0x10);
                    } else {
                        state.own_frame.clear();
                    }
                }
                _ => {
                    if state.sp_escaped {
                        return false;
                    }
                    state.own_frame.clear();
                }
            }
        }
        0x28 => return state.check_and_apply_store(state.regs[rs], imm, !0, 1),
        0x29 => return state.check_and_apply_store(state.regs[rs], imm, !0, 2),
        0x3f => {
            if matches!(state.regs[rt], CalleeVal::Sp(_)) {
                state.sp_escaped = true;
            }
            return state.check_and_apply_store(state.regs[rs], imm, !0, 8);
        }
        0x2a | 0x2e => return state.check_and_apply_store(state.regs[rs], imm, !3, 4),
        0x2c | 0x2d => {
            if matches!(state.regs[rt], CalleeVal::Sp(_)) {
                state.sp_escaped = true;
            }
            return state.check_and_apply_store(state.regs[rs], imm, !7, 8);
        }
        0x38 => {
            if !state.check_and_apply_store(state.regs[rs], imm, !0, 4) {
                return false;
            }
            state.set_reg(rt, CalleeVal::Unknown);
        }
        0x3c => {
            if !state.check_and_apply_store(state.regs[rs], imm, !0, 8) {
                return false;
            }
            state.set_reg(rt, CalleeVal::Unknown);
        }
        0x39 | 0x3a => return state.check_and_apply_store(state.regs[rs], imm, !0, 4),
        0x3d | 0x3e => return state.check_and_apply_store(state.regs[rs], imm, !0, 8),
        0x0a | 0x0b | 0x0c | 0x0e | 0x18..=0x27 | 0x30 | 0x34 | 0x37 => {
            state.set_reg(rt, CalleeVal::Unknown);
        }
        0x10 | 0x11 | 0x12 => {
            if matches!((word >> 21) & 0x1f, 0x00 | 0x01 | 0x02) {
                state.set_reg(rt, CalleeVal::Unknown);
            }
        }
        _ => {}
    }
    !state.sp_escaped
}

fn va_in_ranges(va: u32, ranges: &[(u32, u32)]) -> bool {
    ranges.iter().any(|&(start, end)| va >= start && va < end)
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
    /// Must-have-been-loaded registers (set by `lw`/`ld`, preserved by copy,
    /// intersected on join) required for `mtc0/dmtc0 EPC ($14)` so a yield
    /// primitive cannot redirect `eret` to a synthesized immediate or `$ra`.
    loaded_regs: u32,
    sp_stored: bool,
}

impl YieldSpState {
    fn entry() -> Self {
        Self {
            sp_direct: 1u32 << 29,
            sp_reloaded: 0,
            loaded_regs: 0,
            sp_stored: false,
        }
    }

    fn join(self, other: Self) -> Self {
        Self {
            sp_direct: self.sp_direct | other.sp_direct,
            sp_reloaded: self.sp_reloaded | other.sp_reloaded,
            loaded_regs: self.loaded_regs & other.loaded_regs,
            sp_stored: self.sp_stored || other.sp_stored,
        }
    }
}

fn step_yield_sp_state(state: &mut YieldSpState, word: u32) -> bool {
    let op = word >> 26;
    let rs = ((word >> 21) & 0x1f) as usize;
    let rt = ((word >> 16) & 0x1f) as usize;
    let rd = ((word >> 11) & 0x1f) as usize;
    let bit = |r: usize| -> u32 {
        if r == 0 {
            0
        } else {
            1u32 << r
        }
    };
    let has = |mask: u32, r: usize| -> bool { r != 0 && (mask & (1u32 << r)) != 0 };

    // Reject ANY store whose base register may hold a `$sp`-derived or
    // post-store reloaded pointer so a yield primitive cannot overwrite caller
    // stack locals directly or via `sw $sp; lw $t1; sw ($t1)`.
    if matches!(
        op,
        0x28..=0x2e | 0x38 | 0x39 | 0x3a | 0x3c | 0x3d | 0x3e | 0x3f
    ) {
        if has(state.sp_direct | state.sp_reloaded, rs) {
            return false;
        }
        if !matches!(op, 0x39 | 0x3a | 0x3d | 0x3e) && has(state.sp_direct | state.sp_reloaded, rt) {
            state.sp_stored = true;
        }
        // `sc`/`scd` write 0/1 to `rt` (never `$sp`-derived).
        if matches!(op, 0x38 | 0x3c) {
            state.sp_direct &= !bit(rt);
            state.sp_reloaded &= !bit(rt);
            state.loaded_regs &= !bit(rt);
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
                if propagate(state.sp_direct) {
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
                let copied_loaded = matches!(funct, 0x21 | 0x25 | 0x2d)
                    && ((rs == 0 && has(state.loaded_regs, rt))
                        || (rt == 0 && has(state.loaded_regs, rs)));
                if copied_loaded {
                    state.loaded_regs |= bit(rd);
                } else {
                    state.loaded_regs &= !bit(rd);
                }
            }
        }
        0x08 | 0x09 | 0x0c | 0x0d | 0x0e | 0x18 | 0x19 => {
            if rt != 0 {
                if has(state.sp_direct, rs) {
                    state.sp_direct |= bit(rt);
                } else {
                    state.sp_direct &= !bit(rt);
                }
                if has(state.sp_reloaded, rs) {
                    state.sp_reloaded |= bit(rt);
                } else {
                    state.sp_reloaded &= !bit(rt);
                }
                state.loaded_regs &= !bit(rt);
            }
        }
        0x0a | 0x0b | 0x0f => {
            state.sp_direct &= !bit(rt);
            state.sp_reloaded &= !bit(rt);
            state.loaded_regs &= !bit(rt);
        }
        0x1a | 0x1b | 0x20..=0x27 | 0x30 | 0x34 | 0x37 => {
            state.sp_direct &= !bit(rt);
            if state.sp_stored {
                state.sp_reloaded |= bit(rt);
            } else {
                state.sp_reloaded &= !bit(rt);
            }
            if matches!(op, 0x23 | 0x37) {
                state.loaded_regs |= bit(rt);
            } else {
                state.loaded_regs &= !bit(rt);
            }
        }
        0x10..=0x13 => {
            let sub = (word >> 21) & 0x1f;
            if matches!(sub, 0x04 | 0x05 | 0x06) && has(state.sp_direct, rt) {
                return false;
            }
            // Reject `mtc0`/`dmtc0` writing `EPC` ($14) unless loaded from thread context.
            if op == 0x10 && matches!(sub, 0x04 | 0x05) && rd == 14 && !has(state.loaded_regs, rt) {
                return false;
            }
            if matches!(sub, 0x00 | 0x01 | 0x02) {
                state.sp_direct &= !bit(rt);
                state.loaded_regs &= !bit(rt);
                if state.sp_stored {
                    state.sp_reloaded |= bit(rt);
                } else {
                    state.sp_reloaded &= !bit(rt);
                }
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
) -> bool {
    if callee_va == os_pi_start_dma || va_in_ranges(callee_va, wrapper_ranges) {
        return false;
    }
    if depth > MAX_CALLEE_DEPTH || !active_stack.insert(callee_va) {
        return false;
    }

    let ok = (|| -> bool {
        let Some(entry_idx) = target_word_index(callee_va, image_va_start, words.len()) else {
            return false;
        };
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
                return false;
            }
            let mut cursor = start;
            loop {
                if cursor >= words.len() {
                    return false;
                }
                let pc = image_va_start.wrapping_add((cursor as u32).wrapping_mul(4));
                if va_in_ranges(pc, wrapper_ranges) {
                    return false;
                }
                let word = words[cursor];
                let decoded = decode(word);
                if matches!(decoded, Instruction::Eret) {
                    saw_eret = true;
                    raw_blocks.insert(start, (cursor + 1, WrapTerm::Return));
                    break;
                }
                if is_non_eret_trap_instruction(&decoded) {
                    return false;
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
                    ControlOp::Trap
                    | ControlOp::Invalid { .. }
                    | ControlOp::Jalr { .. }
                    | ControlOp::Jr { .. } => {
                        return false;
                    }
                    ControlOp::J { target } => {
                        let Some(&delay) = words.get(cursor + 1) else {
                            return false;
                        };
                        if va_in_ranges(pc.wrapping_add(4), wrapper_ranges)
                            || !is_valid_delay_slot(delay)
                        {
                            return false;
                        }
                        let target_va = ((pc.wrapping_add(4)) & 0xf000_0000) | (target << 2);
                        if va_in_ranges(target_va, wrapper_ranges) {
                            return false;
                        }
                        let Some(target_idx) =
                            target_word_index(target_va, image_va_start, words.len())
                        else {
                            return false;
                        };
                        Some((cursor + 2, WrapTerm::Jump(target_idx)))
                    }
                    ControlOp::UnconditionalBranch { target } => {
                        let Some(&delay) = words.get(cursor + 1) else {
                            return false;
                        };
                        if va_in_ranges(pc.wrapping_add(4), wrapper_ranges)
                            || !is_valid_delay_slot(delay)
                        {
                            return false;
                        }
                        let target_va = pc.wrapping_add(4).wrapping_add(target.wrapping_mul(4));
                        if va_in_ranges(target_va, wrapper_ranges) {
                            return false;
                        }
                        let Some(target_idx) =
                            target_word_index(target_va, image_va_start, words.len())
                        else {
                            return false;
                        };
                        Some((cursor + 2, WrapTerm::Jump(target_idx)))
                    }
                    ControlOp::Branch { target, link } | ControlOp::BranchLikely { target, link } => {
                        if link {
                            return false;
                        }
                        let likely = matches!(classify_control(word), ControlOp::BranchLikely { .. });
                        let Some(&delay) = words.get(cursor + 1) else {
                            return false;
                        };
                        if va_in_ranges(pc.wrapping_add(4), wrapper_ranges)
                            || !is_valid_delay_slot(delay)
                        {
                            return false;
                        }
                        let target_va = pc.wrapping_add(4).wrapping_add(target.wrapping_mul(4));
                        if va_in_ranges(target_va, wrapper_ranges) {
                            return false;
                        }
                        let Some(target_idx) =
                            target_word_index(target_va, image_va_start, words.len())
                        else {
                            return false;
                        };
                        let fallthrough_idx = cursor + 2;
                        if fallthrough_idx >= words.len() {
                            return false;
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
                        let Some(&delay) = words.get(cursor + 1) else {
                            return false;
                        };
                        if va_in_ranges(pc.wrapping_add(4), wrapper_ranges)
                            || !is_valid_delay_slot(delay)
                        {
                            return false;
                        }
                        let target_va = ((pc.wrapping_add(4)) & 0xf000_0000) | (target << 2);
                        if target_va == os_pi_start_dma || va_in_ranges(target_va, wrapper_ranges) {
                            return false;
                        }
                        let next_idx = cursor + 2;
                        if next_idx >= words.len() {
                            return false;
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
            return false;
        }
        // Every helper called by the yield primitive (e.g. `__osEnqueueThread`,
        // `__osPopThread`) must pass strict returning-callee verification with
        // scheduler yield relaxation disabled.
        for &nested in &nested_calls {
            if !verify_returning_callee(
                words,
                image_va_start,
                nested,
                os_pi_start_dma,
                context,
                false,
                wrapper_ranges,
                depth + 1,
                active_stack,
            ) {
                return false;
            }
        }

        // Split interior leaders and run monotone `$sp`-derivation fixpoint.
        let mut blocks = Vec::new();
        let mut by_start = BTreeMap::new();
        for (&start, (end, term)) in &raw_blocks {
            if let Some(&split) = leaders.range((start + 1)..*end).next() {
                if !matches!(term, WrapTerm::Fallthrough(_) | WrapTerm::Return) && split == end - 1
                {
                    return false;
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
                            return false;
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

        let Some(&entry_block) = by_start.get(&entry_idx) else {
            return false;
        };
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
                return false;
            }
            let mut sp_state = incoming[block_idx].expect("queued block has state");
            let block = &blocks[block_idx];
            match &block.term {
                WrapTerm::Fallthrough(next) => {
                    for &word in &words[block.start..block.end] {
                        if !step_yield_sp_state(&mut sp_state, word) {
                            return false;
                        }
                    }
                    if !propagate(*next, sp_state, &by_start, &mut incoming, &mut q) {
                        return false;
                    }
                }
                WrapTerm::Jump(next) => {
                    for &word in &words[block.start..block.end - 2] {
                        if !step_yield_sp_state(&mut sp_state, word) {
                            return false;
                        }
                    }
                    if !step_yield_sp_state(&mut sp_state, words[block.end - 1]) {
                        return false;
                    }
                    if !propagate(*next, sp_state, &by_start, &mut incoming, &mut q) {
                        return false;
                    }
                }
                WrapTerm::Branch {
                    target,
                    fallthrough,
                    likely,
                } => {
                    for &word in &words[block.start..block.end - 2] {
                        if !step_yield_sp_state(&mut sp_state, word) {
                            return false;
                        }
                    }
                    let mut taken = sp_state;
                    let mut fall = sp_state;
                    if !step_yield_sp_state(&mut taken, words[block.end - 1]) {
                        return false;
                    }
                    if !*likely && !step_yield_sp_state(&mut fall, words[block.end - 1]) {
                        return false;
                    }
                    if !propagate(*target, taken, &by_start, &mut incoming, &mut q)
                        || !propagate(*fallthrough, fall, &by_start, &mut incoming, &mut q)
                    {
                        return false;
                    }
                }
                WrapTerm::Call { next, .. } => {
                    for &word in &words[block.start..block.end - 2] {
                        if !step_yield_sp_state(&mut sp_state, word) {
                            return false;
                        }
                    }
                    sp_state.sp_direct &= !(1u32 << 31);
                    sp_state.sp_reloaded &= !(1u32 << 31);
                    sp_state.loaded_regs &= !(1u32 << 31);
                    if !step_yield_sp_state(&mut sp_state, words[block.end - 1]) {
                        return false;
                    }
                    // Reject passing any `$sp`-derived register (other than `$sp`
                    // itself) or post-store reloaded argument into a nested callee.
                    const ARG_MASK: u32 = (1u32 << 4) | (1u32 << 5) | (1u32 << 6) | (1u32 << 7);
                    if (sp_state.sp_direct & !(1u32 << 29)) != 0
                        || (sp_state.sp_reloaded & ARG_MASK) != 0
                    {
                        return false;
                    }
                    sp_state.sp_direct &= !CALLER_SAVED_MASK;
                    sp_state.sp_reloaded &= !CALLER_SAVED_MASK;
                    sp_state.loaded_regs &= !CALLER_SAVED_MASK;
                    if !propagate(*next, sp_state, &by_start, &mut incoming, &mut q) {
                        return false;
                    }
                }
                WrapTerm::Return | WrapTerm::AbortTrap => {
                    // Terminated by `ERET` (no delay slot).
                    for &word in &words[block.start..block.end - 1] {
                        if !step_yield_sp_state(&mut sp_state, word) {
                            return false;
                        }
                    }
                }
            }
        }
        true
    })();

    active_stack.remove(&callee_va);
    ok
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
    wrapper_ranges: &[(u32, u32)],
    depth: usize,
    active_stack: &mut BTreeSet<u32>,
) -> bool {
    if callee_va == os_pi_start_dma || va_in_ranges(callee_va, wrapper_ranges) {
        return false;
    }
    if depth > MAX_CALLEE_DEPTH || !active_stack.insert(callee_va) {
        return false;
    }

    let ok = (|| -> bool {
        let Some(entry_idx) = target_word_index(callee_va, image_va_start, words.len()) else {
            return false;
        };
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
                return false;
            }
            let mut cursor = start;
            loop {
                if cursor >= words.len() {
                    return false;
                }
                let pc = image_va_start.wrapping_add((cursor as u32).wrapping_mul(4));
                if va_in_ranges(pc, wrapper_ranges) {
                    return false;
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
                    return false;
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
                    ControlOp::Trap | ControlOp::Invalid { .. } | ControlOp::Jalr { .. } => {
                        return false;
                    }
                    ControlOp::Jr { rs } => {
                        if rs != 31 {
                            return false;
                        }
                        let Some(&delay) = words.get(cursor + 1) else {
                            return false;
                        };
                        let delay_pc = pc.wrapping_add(4);
                        if va_in_ranges(delay_pc, wrapper_ranges) || !is_valid_delay_slot(delay) {
                            return false;
                        }
                        saw_return = true;
                        Some((cursor + 2, WrapTerm::Return))
                    }
                    ControlOp::J { target } => {
                        let Some(&delay) = words.get(cursor + 1) else {
                            return false;
                        };
                        if va_in_ranges(pc.wrapping_add(4), wrapper_ranges)
                            || !is_valid_delay_slot(delay)
                        {
                            return false;
                        }
                        let target_va = ((pc.wrapping_add(4)) & 0xf000_0000) | (target << 2);
                        if va_in_ranges(target_va, wrapper_ranges) {
                            return false;
                        }
                        let Some(target_idx) =
                            target_word_index(target_va, image_va_start, words.len())
                        else {
                            return false;
                        };
                        Some((cursor + 2, WrapTerm::Jump(target_idx)))
                    }
                    ControlOp::UnconditionalBranch { target } => {
                        let Some(&delay) = words.get(cursor + 1) else {
                            return false;
                        };
                        if va_in_ranges(pc.wrapping_add(4), wrapper_ranges)
                            || !is_valid_delay_slot(delay)
                        {
                            return false;
                        }
                        let target_va = pc.wrapping_add(4).wrapping_add(target.wrapping_mul(4));
                        if va_in_ranges(target_va, wrapper_ranges) {
                            return false;
                        }
                        let Some(target_idx) =
                            target_word_index(target_va, image_va_start, words.len())
                        else {
                            return false;
                        };
                        Some((cursor + 2, WrapTerm::Jump(target_idx)))
                    }
                    ControlOp::Branch { target, link } | ControlOp::BranchLikely { target, link } => {
                        if link {
                            return false;
                        }
                        let likely = matches!(classify_control(word), ControlOp::BranchLikely { .. });
                        let Some(&delay) = words.get(cursor + 1) else {
                            return false;
                        };
                        if va_in_ranges(pc.wrapping_add(4), wrapper_ranges)
                            || !is_valid_delay_slot(delay)
                        {
                            return false;
                        }
                        let target_va = pc.wrapping_add(4).wrapping_add(target.wrapping_mul(4));
                        if va_in_ranges(target_va, wrapper_ranges) {
                            return false;
                        }
                        let Some(target_idx) =
                            target_word_index(target_va, image_va_start, words.len())
                        else {
                            return false;
                        };
                        let fallthrough_idx = cursor + 2;
                        if fallthrough_idx >= words.len() {
                            return false;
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
                        let Some(&delay) = words.get(cursor + 1) else {
                            return false;
                        };
                        if va_in_ranges(pc.wrapping_add(4), wrapper_ranges)
                            || !is_valid_delay_slot(delay)
                        {
                            return false;
                        }
                        let target_va = ((pc.wrapping_add(4)) & 0xf000_0000) | (target << 2);
                        if target_va == os_pi_start_dma || va_in_ranges(target_va, wrapper_ranges) {
                            return false;
                        }
                        let next_idx = cursor + 2;
                        if next_idx >= words.len() {
                            return false;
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
            return false;
        }
        let child_allow_scheduler = (depth == 0
            && context.os_recv_mesg.map(|v| v.get()) == Some(callee_va))
            || (depth == 1
                && allow_scheduler_yield
                && context.os_start_thread.map(|v| v.get()) == Some(callee_va));
        for &nested in &nested_calls {
            let nested_ok = verify_returning_callee(
                words,
                image_va_start,
                nested,
                os_pi_start_dma,
                context,
                child_allow_scheduler,
                wrapper_ranges,
                depth + 1,
                active_stack,
            ) || (child_allow_scheduler
                && verify_scheduler_yield_primitive(
                    words,
                    image_va_start,
                    nested,
                    os_pi_start_dma,
                    context,
                    wrapper_ranges,
                    depth + 1,
                    active_stack,
                ));
            if !nested_ok {
                return false;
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
                    return false;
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
                            return false;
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

        let Some(&entry_block) = by_start.get(&entry_idx) else {
            return false;
        };
        let mut incoming: Vec<Option<CalleeState>> = vec![None; blocks.len()];
        incoming[entry_block] = Some(CalleeState::entry(child_allow_scheduler));
        let mut q = BTreeSet::from([entry_block]);
        let mut verified_returns = BTreeSet::new();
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
                return false;
            }
            let block = &blocks[block_idx];
            let Some(mut state) = incoming[block_idx].clone() else {
                return false;
            };
            match &block.term {
                WrapTerm::Fallthrough(next) => {
                    for &w in &words[block.start..block.end] {
                        if !exec_callee_word(&mut state, w) {
                            return false;
                        }
                    }
                    push_edge(*next, &state, &mut incoming, &mut q);
                }
                WrapTerm::Jump(target) => {
                    for &w in &words[block.start..block.end - 2] {
                        if !exec_callee_word(&mut state, w) {
                            return false;
                        }
                    }
                    if !exec_callee_word(&mut state, words[block.end - 1]) {
                        return false;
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
                            return false;
                        }
                    }
                    let mut taken = state.clone();
                    if !exec_callee_word(&mut taken, words[block.end - 1]) {
                        return false;
                    }
                    push_edge(*target, &taken, &mut incoming, &mut q);
                    let fall = if *likely { &state } else { &taken };
                    push_edge(*fallthrough, fall, &mut incoming, &mut q);
                }
                WrapTerm::Call { next, .. } => {
                    for &w in &words[block.start..block.end - 2] {
                        if !exec_callee_word(&mut state, w) {
                            return false;
                        }
                    }
                    let return_va = image_va_start.wrapping_add((block.end as u32).wrapping_mul(4));
                    state.set_reg(31, CalleeVal::Const(return_va));
                    if !exec_callee_word(&mut state, words[block.end - 1]) {
                        return false;
                    }
                    if state.regs[31] != CalleeVal::Const(return_va) || state.sp_escaped {
                        return false;
                    }
                    state.clobber_nested_call();
                    push_edge(*next, &state, &mut incoming, &mut q);
                }
                WrapTerm::Return => {
                    for &w in &words[block.start..block.end - 2] {
                        if !exec_callee_word(&mut state, w) {
                            return false;
                        }
                    }
                    // `jr $ra` latches `$ra` BEFORE executing its delay slot.
                    if state.regs[31] != CalleeVal::Initial(31) {
                        return false;
                    }
                    if !exec_callee_word(&mut state, words[block.end - 1]) {
                        return false;
                    }
                    if !state.callee_saved_restored() {
                        return false;
                    }
                    verified_returns.insert(block_idx);
                }
                WrapTerm::AbortTrap => {
                    for &w in &words[block.start..block.end - 1] {
                        if !exec_callee_word(&mut state, w) {
                            return false;
                        }
                    }
                }
            }
        }

        let total_returns = blocks
            .iter()
            .filter(|b| matches!(b.term, WrapTerm::Return))
            .count();
        total_returns > 0 && verified_returns.len() == total_returns
    })();

    active_stack.remove(&callee_va);
    ok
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
    for block in &cfg.blocks {
        if let WrapTerm::Call { target_va, .. } = block.term {
            if target_va != os_pi_start_dma
                && !verify_returning_callee(
                    words,
                    image_va_start,
                    target_va,
                    os_pi_start_dma,
                    context,
                    false,
                    &forbidden_ranges,
                    0,
                    &mut active_stack,
                )
            {
                return None;
            }
        }
    }
    // Pass 1: acyclic entry iteration — guarantees zero pre-call base offsets.
    let entry_pass = run_wrapper_pass(&cfg, window, entry_va, os_pi_start_dma, false)?;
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
    let full_pass = run_wrapper_pass(&cfg, window, entry_va, os_pi_start_dma, true)?;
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
        // calls strict returning helper `__osEnqueueThread`, loads `sr`/`lo` into
        // COP0/LO, and exits strictly via `eret`.
        let y = ((yield_va - base) / 4) as usize;
        words[y] = i_type(0x0f, 0, 5, 0x800f_u16 as i16);
        words[y + 1] = i_type(0x23, 5, 5, 0x100);
        words[y + 2] = i_type(0x3f, 5, 29, 240); // sd $sp, 240($a1)
        words[y + 3] = jal(enqueue_va);
        words[y + 4] = NOP;
        words[y + 5] = i_type(0x37, 26, 27, 264); // ld $k1, 264($k0) (reloaded)
        words[y + 6] = r_type(27, 0, 0, 0x13); // mtlo $k1 (reloaded OK)
        words[y + 7] = i_type(0x23, 26, 27, 280); // lw $k1, 280($k0)
        words[y + 8] = MTC0_K1_SR; // mtc0 $k1, $12 (reloaded OK)
        words[y + 9] = ERET;

        // `__osEnqueueThread`: strict returning leaf.
        let eq = ((enqueue_va - base) / 4) as usize;
        words[eq] = JR_RA;
        words[eq + 1] = NOP;

        // `osStartThread` (depth 1): saves `$ra`, calls `dispatch_va` (`eret`), restores `$ra`.
        let st = ((start_thread_va - base) / 4) as usize;
        words[st] = i_type(0x09, 29, 29, -0x18);
        words[st + 1] = i_type(0x2b, 29, 31, 0x14);
        words[st + 2] = jal(dispatch_va);
        words[st + 3] = NOP;
        words[st + 4] = i_type(0x23, 29, 31, 0x14);
        words[st + 5] = JR_RA;
        words[st + 6] = i_type(0x09, 29, 29, 0x18);

        // `__osDispatchThread`: eret-only primitive.
        let dp = ((dispatch_va - base) / 4) as usize;
        words[dp] = ERET;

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

    #[test]
    fn rejects_adversarial_recv_mesg_yield_and_caller_ptr_mutations() {
        const ERET: u32 = 0x4200_0018;
        const BREAK_DIV0: u32 = (0x1c00 << 6) | 0x0d;
        const BREAK_ZERO: u32 = 0x0000_000d;

        let base = 0x8000_0400u32;
        let wrapper_va = base + 0x20;
        let pi_va = base + 0x100;
        let recv_va = base + 0x120;
        let yield_va = base + 0x200;

        let build_valid = || {
            let mut words = vec![NOP; 0xc0];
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
            words[y] = ERET;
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
        yield_sp_store[y + 1] = ERET;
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
        yield_reload_store[y + 3] = ERET;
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
        yield_mult_sp[y + 1] = ERET;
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

        // 11. Yield primitive containing `jr $ra` alongside `eret` -> reject.
        let mut yield_jr = build_valid();
        yield_jr[y] = i_type(0x04, 4, 0, 2); // beq $a0, $zero, +2 -> eret
        yield_jr[y + 1] = NOP;
        yield_jr[y + 2] = JR_RA;
        yield_jr[y + 3] = NOP;
        yield_jr[y + 4] = ERET;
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
        let nested_va = base + 0x240;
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
        yield_sp_arg_call[y + 3] = ERET;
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
    }
}

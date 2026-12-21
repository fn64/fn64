//! Fail-closed recovery of secondary TLB-mapped code banks loaded from a
//! proven `boot_tlb_alias_0` bank via a verified `PI-DMA -> osMapTLB` pair.
//!
//! Every admitted secondary bank must clear six causal soundness gates:
//! 1. **Hardware PI-DMA proof:** `osPiRawStartDma(dir, dev, dram, size)` is
//!    verified inside `boot_tlb_alias_0` by tracing `a0..a3` to the VR4300 PI
//!    MMIO registers (`PI_DRAM_ADDR_REG = 0xa460_0000`,
//!    `PI_CART_ADDR_REG = 0xa460_0004`, `PI_WR_LEN_REG = 0xa460_000c` on
//!    `dir == 0`).
//! 2. **Worker-queue layout proof:** a worker function inside
//!    `boot_tlb_alias_0` receives a request pointer via the host-bound
//!    `osRecvMesg` from a specific queue (`Global(addr)` or `ParamOffset(off)`)
//!    and passes `req->dev`, `req->dram`, `req->size` (and `0` or `req->dir`)
//!    to the verified `osPiRawStartDma`.
//! 3. **Submitter/wrapper proof:** a submitter (or 1-level `OS_READ` wrapper)
//!    populates those exact request offsets from its `(dev, dram, size)`
//!    arguments (1-shot or chunked) and sends the request to the matching queue.
//! 4. **Behavioral `osMapTLB` proof:** the TLB mapper callee is behaviorally
//!    verified via [`super::BootPrefixEvaluator`] on concrete 1-page and 2-page
//!    probes (checking `PageMask`, `EntryHi`, `EntryLo0`, `EntryLo1`, `tlbwi`,
//!    and `EntryHi` restoration).
//! 5. **Coupled `DMA -> osMapTLB` buffer identity:** at an authoritative call
//!    site inside `boot_tlb_alias_0`, the DMA load's destination buffer matches
//!    `osMapTLB`'s physical backing (`evenPaddr` = concrete `phys(dram)` or
//!    symbolic KSEG0-to-physical `dram + 0x8000_0000`, with optional contiguous
//!    `oddPaddr = evenPaddr + page_size`), with a proven cartridge ROM interval
//!    `[rom_start, rom_end)` fitting within the mapped TLB pages, Global+Valid
//!    flags, a slot disjoint from the primary alias, and a VA span disjoint
//!    from `boot` and all other admitted banks.
//! 6. **Executable corroboration & clean decode:** at least one authoritative
//!    direct `Call` from `boot_tlb_alias_0` lands aligned inside the secondary
//!    bank, and `build_cfg_value_set_closed` decodes cleanly across all
//!    incoming roots.

use super::{
    alias_cfg_decodes_cleanly, is_tlb_mapped_code_va, BootPrefixEvaluator, RecordedTlbSlot,
    SymVal, ENTRY_LO_GLOBAL, ENTRY_LO_VALID, PAGE_MASK_BITS, SUPPORTED_PAGE_MASKS,
};
use crate::cfg::{BlockTerminator, Cfg, WordClass};
use crate::facts::{BankAddr, Fact, FactDb, ProofState, RomAddressSpace};
use crate::hardware_address::direct_mapped_physical_span;
use crate::host_bindings::discover_recv_mesg_host_binding;
use crate::pi_dma::normalize_cart_rom_device_address;
use crate::resolve::build_cfg_value_set_closed;
use crate::rom::NormalizedRom;
use fn64_cpu_runtime::decoder::{decode, Instruction};
use std::collections::{BTreeMap, BTreeSet};

const PI_DRAM_ADDR_REG: u32 = 0xa460_0000;
const PI_CART_ADDR_REG: u32 = 0xa460_0004;
const PI_WR_LEN_REG: u32 = 0xa460_000c;
const PI_STATUS_REG: u32 = 0xa460_0010;

const MAX_SCAN_WORDS: usize = 96;
const MAX_PAIR_LOOKBACK_WORDS: usize = 80;
const MAX_SECONDARY_BANKS: usize = 8;

/// Primary alias context passed from [`super::scan_boot_tlb_alias_banks`].
pub(super) struct PrimaryAliasContext<'a> {
    pub(super) rom: &'a NormalizedRom,
    pub(super) boot_va_start: u32,
    pub(super) boot_va_end: u32,
    pub(super) alias_bank: &'a str,
    pub(super) alias_bytes: &'a [u8],
    pub(super) alias_va_start: u32,
    pub(super) alias_va_end: u32,
    pub(super) alias_cfg: &'a Cfg,
    pub(super) primary_active_slots: BTreeSet<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum QueueId {
    Global(u32),
    ParamOffset(i16),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WorkerLayout {
    queue: QueueId,
    dev_off: i16,
    dram_off: i16,
    size_off: i16,
    dir_off: Option<i16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArgSlot {
    Reg(u8),
    Stack(i16),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParameterizedSubmitter {
    entry_va: u32,
    dev_slot: ArgSlot,
    dram_slot: ArgSlot,
    size_slot: ArgSlot,
    dir_slot: ArgSlot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VerifiedDmaSubmitter {
    entry_va: u32,
    dev_reg: u8,
    dram_reg: u8,
    size_reg: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BufferId {
    ConcretePhys(u32),
    SymbolicKseg0Reg(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct SecondaryCandidate {
    tlb_slot: u8,
    vaddr: u32,
    va_end: u32,
    rom_start: u32,
    rom_end: u32,
    dma_call_pc: u32,
    map_call_pc: u32,
}

fn read_word(bytes: &[u8], va_start: u32, pc: u32) -> Option<u32> {
    if !pc.is_multiple_of(4) || pc < va_start {
        return None;
    }
    let off = (pc - va_start) as usize;
    let slice = bytes.get(off..off + 4)?;
    Some(u32::from_be_bytes(slice.try_into().ok()?))
}

fn collect_in_bank_call_targets(cfg: &Cfg, va_start: u32, va_end: u32) -> BTreeSet<u32> {
    let mut targets = BTreeSet::new();
    for block in &cfg.blocks {
        if let BlockTerminator::Call { target, .. } = block.terminator {
            if target.is_multiple_of(4)
                && va_start <= target
                && target < va_end
                && cfg.word_class.get(&target) == Some(&WordClass::ProvenCode)
            {
                targets.insert(target);
            }
        }
    }
    targets
}

fn collect_authoritative_calls_to(cfg: &Cfg, target_va: u32) -> Vec<u32> {
    let mut out = Vec::new();
    for block in &cfg.blocks {
        if let BlockTerminator::Call { target, .. } = block.terminator {
            if target == target_va {
                if let Some(call_pc) = block.end_va.checked_sub(8) {
                    if cfg.word_class.get(&call_pc) == Some(&WordClass::ProvenCode)
                        && cfg.word_class.get(&(call_pc + 4)) == Some(&WordClass::ProvenCode)
                    {
                        out.push(call_pc);
                    }
                }
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// Gate 4: behaviorally verify `fn_va` as an `osMapTLB`-compatible leaf mapper
/// using concrete 1-page, 2-page, and non-global probes.
fn verify_os_map_tlb_callee(bytes: &[u8], va_start: u32, va_end: u32, fn_va: u32) -> bool {
    // Quick filter: function must contain `tlbwi` within 48 words before `jr ra`.
    let mut saw_tlbwi = false;
    for step in 0..48u32 {
        let Some(pc) = fn_va.checked_add(step * 4) else {
            break;
        };
        let Some(word) = read_word(bytes, va_start, pc) else {
            break;
        };
        match decode(word) {
            Instruction::Tlbwi => saw_tlbwi = true,
            Instruction::Jr { rs: 31 } => break,
            _ => {}
        }
    }
    if !saw_tlbwi {
        return false;
    }

    let run_probe = |index: u32,
                     page_mask: u32,
                     vaddr: u32,
                     even: u32,
                     odd: u32,
                     flags: u32|
     -> Option<RecordedTlbSlot> {
        let probe_sp = 0x8070_0000u32;
        let sentinel_ra = 0x807f_fff0u32;
        let mut eval = BootPrefixEvaluator::new(bytes, va_start, va_end, 0, 0);
        eval.seed_for_leaf_probe(
            [index, page_mask, vaddr, even],
            probe_sp,
            sentinel_ra,
            &[(16, odd), (20, flags)],
        )?;
        eval.run_leaf_until_return(fn_va, sentinel_ra, 96)?;
        // EntryHi must have been restored to its initial unknown value (or
        // explicitly preserved without leaking `vaddr`).
        if eval.cop0_entry_hi_value() != SymVal::Unknown {
            return None;
        }
        eval.tlb_slot(index as usize)
    };

    // Probe A: 1 MiB page, even=0x0060_0000, odd=-1, flags=7 (D=1,V=1,G=1).
    let Some(slot_a) = run_probe(0, 0x001f_e000, 0x0040_0000, 0x0060_0000, u32::MAX, 7) else {
        return false;
    };
    let expected_lo0_a = (0x0060_0000u32 >> 6) | 0x1f;
    if slot_a.page_mask != SymVal::Concrete(0x001f_e000)
        || slot_a.entry_hi != SymVal::Concrete(0x0040_0000)
        || slot_a.entry_lo0 != SymVal::Concrete(expected_lo0_a)
    {
        return false;
    }
    let Some(lo1_a) = slot_a.entry_lo1.concrete() else {
        return false;
    };
    if (lo1_a & ENTRY_LO_VALID) != 0 || (lo1_a & ENTRY_LO_GLOBAL) == 0 {
        return false;
    }

    // Probe B: 256 KiB pages, even=0x0060_0000, odd=0x0064_0000, flags=7.
    let Some(slot_b) = run_probe(1, 0x0007_e000, 0x0040_0000, 0x0060_0000, 0x0064_0000, 7) else {
        return false;
    };
    let expected_lo0_b = (0x0060_0000u32 >> 6) | 0x1f;
    let expected_lo1_b = (0x0064_0000u32 >> 6) | 0x1f;
    if slot_b.page_mask != SymVal::Concrete(0x0007_e000)
        || slot_b.entry_hi != SymVal::Concrete(0x0040_0000)
        || slot_b.entry_lo0 != SymVal::Concrete(expected_lo0_b)
        || slot_b.entry_lo1 != SymVal::Concrete(expected_lo1_b)
    {
        return false;
    }

    // Probe C: non-global flags=6 (G=0) must clear Global bit on EntryLo0.
    let Some(slot_c) = run_probe(0, 0x001f_e000, 0x0040_0000, 0x0060_0000, u32::MAX, 6) else {
        return false;
    };
    let Some(lo0_c) = slot_c.entry_lo0.concrete() else {
        return false;
    };
    (lo0_c & ENTRY_LO_GLOBAL) == 0 && (lo0_c & ENTRY_LO_VALID) != 0
}

fn find_verified_os_map_tlb_callees(
    cfg: &Cfg,
    bytes: &[u8],
    va_start: u32,
    va_end: u32,
) -> BTreeSet<u32> {
    let mut out = BTreeSet::new();
    for target in collect_in_bank_call_targets(cfg, va_start, va_end) {
        if verify_os_map_tlb_callee(bytes, va_start, va_end, target) {
            out.insert(target);
        }
    }
    out
}

/// Gate 1: verify `fn_va` as hardware `osPiRawStartDma(a0=dir, a1=dev, a2=dram, a3=size)`.
fn verify_pi_raw_start_dma(bytes: &[u8], va_start: u32, fn_va: u32) -> bool {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum RawVal {
        Unknown,
        Const(u32),
        Dir,
        Dev,
        Dram,
        Size,
        SizeMinusOne,
    }

    let mut reg = [RawVal::Unknown; 32];
    reg[0] = RawVal::Const(0);
    reg[4] = RawVal::Dir;
    reg[5] = RawVal::Dev;
    reg[6] = RawVal::Dram;
    reg[7] = RawVal::Size;

    let mut saw_status_poll = false;
    let mut saw_dram_write = false;
    let mut saw_cart_write = false;
    let mut saw_wr_len_write = false;
    let mut saw_dir_zero_branch_to_wr_len = false;
    let mut wr_len_reg: Option<u8> = None;

    for step in 0..64u32 {
        let Some(pc) = fn_va.checked_add(step * 4) else {
            break;
        };
        let Some(word) = read_word(bytes, va_start, pc) else {
            break;
        };
        let inst = decode(word);
        match inst {
            Instruction::Lui { rt, imm } => {
                if rt != 0 {
                    reg[rt as usize] = RawVal::Const(u32::from(imm) << 16);
                }
            }
            Instruction::Ori { rt, rs, imm } => {
                if rt != 0 {
                    reg[rt as usize] = match reg[rs as usize] {
                        RawVal::Const(v) => {
                            let val = v | u32::from(imm);
                            if val == PI_WR_LEN_REG {
                                wr_len_reg = Some(rt);
                            }
                            RawVal::Const(val)
                        }
                        _ => RawVal::Unknown,
                    };
                }
            }
            Instruction::Addiu { rt, rs, imm } => {
                if rt != 0 {
                    reg[rt as usize] = match reg[rs as usize] {
                        RawVal::Const(v) => RawVal::Const(v.wrapping_add(i32::from(imm) as u32)),
                        RawVal::Size if imm == -1 => RawVal::SizeMinusOne,
                        _ => RawVal::Unknown,
                    };
                }
            }
            Instruction::Addu { rd, rs, rt } | Instruction::Or { rd, rs, rt } => {
                if rd != 0 {
                    reg[rd as usize] = match (reg[rs as usize], reg[rt as usize]) {
                        (RawVal::Const(0), other) | (other, RawVal::Const(0)) => other,
                        (RawVal::Dev, _) | (_, RawVal::Dev) => RawVal::Dev,
                        (RawVal::Const(a), RawVal::Const(b)) => RawVal::Const(a | b),
                        _ => RawVal::Unknown,
                    };
                }
            }
            Instruction::And { rd, rs, rt } => {
                if rd != 0 {
                    reg[rd as usize] = match (reg[rs as usize], reg[rt as usize]) {
                        (RawVal::Dev, RawVal::Const(0x1fff_ffff))
                        | (RawVal::Const(0x1fff_ffff), RawVal::Dev) => RawVal::Dev,
                        _ => RawVal::Unknown,
                    };
                }
            }
            Instruction::Lw { rt, base, off } => {
                if let RawVal::Const(b) = reg[base as usize] {
                    if b.wrapping_add(i32::from(off) as u32) == PI_STATUS_REG {
                        saw_status_poll = true;
                    }
                }
                if rt != 0 {
                    reg[rt as usize] = RawVal::Unknown;
                }
            }
            Instruction::Sw { rt, base, off } => {
                if let RawVal::Const(b) = reg[base as usize] {
                    let addr = b.wrapping_add(i32::from(off) as u32);
                    match addr {
                        PI_DRAM_ADDR_REG if reg[rt as usize] == RawVal::Dram => {
                            saw_dram_write = true;
                        }
                        PI_CART_ADDR_REG if reg[rt as usize] == RawVal::Dev => {
                            saw_cart_write = true;
                        }
                        PI_WR_LEN_REG if reg[rt as usize] == RawVal::SizeMinusOne => {
                            saw_wr_len_write = true;
                        }
                        _ => {}
                    }
                }
                if off == 0
                    && wr_len_reg == Some(base)
                    && reg[rt as usize] == RawVal::SizeMinusOne
                {
                    saw_wr_len_write = true;
                }
            }
            Instruction::Beq { rs, rt, .. } | Instruction::Beql { rs, rt, .. } => {
                if (reg[rs as usize] == RawVal::Dir && reg[rt as usize] == RawVal::Const(0))
                    || (reg[rt as usize] == RawVal::Dir && reg[rs as usize] == RawVal::Const(0))
                {
                    saw_dir_zero_branch_to_wr_len = true;
                }
            }
            Instruction::Jal { .. } => {
                // `osVirtualToPhysical(dram)` takes `a0 = Dram` and returns `v0 = Dram`.
                let v0 = if reg[4] == RawVal::Dram {
                    RawVal::Dram
                } else {
                    RawVal::Unknown
                };
                // Execute delay slot before clobbering caller-saved registers.
                if let Some(dw) = read_word(bytes, va_start, pc + 4) {
                    if let Instruction::Addu { rd, rs, rt } = decode(dw) {
                        if rd != 0 {
                            reg[rd as usize] = match (reg[rs as usize], reg[rt as usize]) {
                                (RawVal::Const(0), other) | (other, RawVal::Const(0)) => other,
                                _ => RawVal::Unknown,
                            };
                        }
                    }
                }
                for clob in [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 24, 25, 31] {
                    reg[clob] = RawVal::Unknown;
                }
                reg[2] = v0;
            }
            Instruction::Jr { rs: 31 } => {
                break;
            }
            _ => {}
        }
    }
    saw_status_poll
        && saw_dram_write
        && saw_cart_write
        && saw_wr_len_write
        && saw_dir_zero_branch_to_wr_len
}

fn find_verified_pi_raw_start_dma(
    cfg: &Cfg,
    bytes: &[u8],
    va_start: u32,
    va_end: u32,
) -> BTreeSet<u32> {
    let mut out = BTreeSet::new();
    for target in collect_in_bank_call_targets(cfg, va_start, va_end) {
        if verify_pi_raw_start_dma(bytes, va_start, target) {
            out.insert(target);
        }
    }
    out
}

fn find_enclosing_function_start(cfg: &Cfg, bytes: &[u8], va_start: u32, pc: u32) -> Option<u32> {
    for back in 1..=128u32 {
        let cand = pc.checked_sub(back * 4)?;
        if cand < va_start {
            break;
        }
        if cfg.word_class.get(&cand) != Some(&WordClass::ProvenCode) {
            continue;
        }
        let word = read_word(bytes, va_start, cand)?;
        if let Instruction::Addiu {
            rt: 29,
            rs: 29,
            imm,
        } = decode(word)
        {
            if imm < 0 {
                return Some(cand);
            }
        }
    }
    None
}

/// Gate 2: derive proven `(queue_id, dev_off, dram_off, size_off, dir_off)`
/// request layouts from worker functions that call `osRecvMesg` -> `osPiRawStartDma`.
fn derive_pi_dma_worker_layouts(
    cfg: &Cfg,
    bytes: &[u8],
    va_start: u32,
    pi_raw_fns: &BTreeSet<u32>,
    os_recv_mesg: u32,
) -> Vec<WorkerLayout> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum WVal {
        Unknown,
        Const(u32),
        ParamOffset(i16),
        SpOffset(i16),
        MsgPtr,
        MsgField(i16),
    }

    let mut layouts = Vec::new();
    for &raw_fn in pi_raw_fns {
        for raw_call_pc in collect_authoritative_calls_to(cfg, raw_fn) {
            let Some(fn_start) = find_enclosing_function_start(cfg, bytes, va_start, raw_call_pc)
            else {
                continue;
            };
            let mut reg = [WVal::Unknown; 32];
            reg[0] = WVal::Const(0);
            reg[4] = WVal::ParamOffset(0);
            reg[29] = WVal::SpOffset(0);
            let mut msg_slots: BTreeMap<i16, QueueId> = BTreeMap::new();
            let mut active_queue: Option<QueueId> = None;

            let step_inst = |inst: Instruction,
                                 reg: &mut [WVal; 32],
                                 msg_slots: &BTreeMap<i16, QueueId>| {
                match inst {
                    Instruction::Lui { rt, imm } if rt != 0 => {
                        reg[rt as usize] = WVal::Const(u32::from(imm) << 16);
                    }
                    Instruction::Ori { rt, rs, imm } if rt != 0 => {
                        reg[rt as usize] = match reg[rs as usize] {
                            WVal::Const(v) => WVal::Const(v | u32::from(imm)),
                            _ => WVal::Unknown,
                        };
                    }
                    Instruction::Addiu { rt, rs, imm } if rt != 0 => {
                        reg[rt as usize] = match reg[rs as usize] {
                            WVal::Const(v) => WVal::Const(v.wrapping_add(i32::from(imm) as u32)),
                            WVal::ParamOffset(o) => o
                                .checked_add(imm)
                                .map_or(WVal::Unknown, WVal::ParamOffset),
                            WVal::SpOffset(o) => {
                                if rt == 29 && rs == 29 {
                                    // Keep frame base as SpOffset(0) after prologue allocation.
                                    WVal::SpOffset(0)
                                } else {
                                    o.checked_add(imm).map_or(WVal::Unknown, WVal::SpOffset)
                                }
                            }
                            _ => WVal::Unknown,
                        };
                    }
                    Instruction::Addu { rd, rs, rt } | Instruction::Or { rd, rs, rt }
                        if rd != 0 =>
                    {
                        reg[rd as usize] = match (reg[rs as usize], reg[rt as usize]) {
                            (WVal::Const(0), other) | (other, WVal::Const(0)) => other,
                            (WVal::Const(a), WVal::Const(b)) => WVal::Const(a.wrapping_add(b)),
                            _ => WVal::Unknown,
                        };
                    }
                    Instruction::Lw { rt, base, off } if rt != 0 => {
                        reg[rt as usize] = match reg[base as usize] {
                            WVal::SpOffset(0) if msg_slots.contains_key(&off) => WVal::MsgPtr,
                            WVal::MsgPtr => WVal::MsgField(off),
                            _ => WVal::Unknown,
                        };
                    }
                    _ => {}
                }
            };

            let mut pc = fn_start;
            while pc <= raw_call_pc {
                let Some(word) = read_word(bytes, va_start, pc) else {
                    break;
                };
                let inst = decode(word);
                if let Instruction::Jal { target } = inst {
                    let callee = ((pc.wrapping_add(4)) & 0xf000_0000) | ((target & 0x03ff_ffff) << 2);
                    // Execute delay slot first!
                    if let Some(dw) = read_word(bytes, va_start, pc + 4) {
                        step_inst(decode(dw), &mut reg, &msg_slots);
                    }
                    if pc == raw_call_pc {
                        if let (
                            Some(queue),
                            WVal::MsgField(dev_off),
                            WVal::MsgField(dram_off),
                            WVal::MsgField(size_off),
                        ) = (active_queue, reg[5], reg[6], reg[7])
                        {
                            let dir_off = match reg[4] {
                                WVal::Const(0) => Some(None),
                                WVal::MsgField(d) => Some(Some(d)),
                                _ => None,
                            };
                            if let Some(dir_off) = dir_off {
                                let layout = WorkerLayout {
                                    queue,
                                    dev_off,
                                    dram_off,
                                    size_off,
                                    dir_off,
                                };
                                if !layouts.contains(&layout) {
                                    layouts.push(layout);
                                }
                            }
                        }
                        break;
                    }
                    if callee == os_recv_mesg {
                        let q = match reg[4] {
                            WVal::Const(addr) => Some(QueueId::Global(addr)),
                            WVal::ParamOffset(off) => Some(QueueId::ParamOffset(off)),
                            _ => None,
                        };
                        if let (Some(queue), WVal::SpOffset(slot)) = (q, reg[5]) {
                            msg_slots.insert(slot, queue);
                            active_queue = Some(queue);
                        }
                    }
                    // Clobber caller-saved regs on non-final call.
                    for clob in [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 24, 25, 31] {
                        reg[clob] = WVal::Unknown;
                    }
                    pc = pc.wrapping_add(8);
                    continue;
                }
                step_inst(inst, &mut reg, &msg_slots);
                pc = pc.wrapping_add(4);
            }
        }
    }
    layouts
}

/// Gate 3: identify verified `OS_READ` submitter/wrapper functions matching a
/// derived [`WorkerLayout`].
fn derive_verified_dma_submitters(
    cfg: &Cfg,
    bytes: &[u8],
    va_start: u32,
    va_end: u32,
    layouts: &[WorkerLayout],
) -> Vec<VerifiedDmaSubmitter> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum SVal {
        Unknown,
        Const(u32),
        Arg(ArgSlot),
        ArgPlusChunk(ArgSlot),
        SizeChunkOf(ArgSlot),
        ParamOffset(i16),
        SpOffset(i16),
        ReqPtr,
    }

    let mut direct_submitters = Vec::new();
    let mut parameterized = Vec::new();

    for fn_va in collect_in_bank_call_targets(cfg, va_start, va_end) {
        let mut reg = [SVal::Unknown; 32];
        reg[0] = SVal::Const(0);
        reg[4] = SVal::Arg(ArgSlot::Reg(4));
        reg[5] = SVal::Arg(ArgSlot::Reg(5));
        reg[6] = SVal::Arg(ArgSlot::Reg(6));
        reg[7] = SVal::Arg(ArgSlot::Reg(7));
        reg[29] = SVal::SpOffset(0);
        let mut frame_size: i16 = 0;
        let mut req_fields: BTreeMap<i16, SVal> = BTreeMap::new();
        let mut rem_of: Option<ArgSlot> = None;

        let step_s = |inst: Instruction,
                      reg: &mut [SVal; 32],
                      frame_size: &mut i16,
                      req_fields: &mut BTreeMap<i16, SVal>,
                      rem_of: &mut Option<ArgSlot>| {
            match inst {
                Instruction::Lui { rt, imm } if rt != 0 => {
                    reg[rt as usize] = SVal::Const(u32::from(imm) << 16);
                }
                Instruction::Ori { rt, rs, imm } if rt != 0 => {
                    reg[rt as usize] = match reg[rs as usize] {
                        SVal::Const(v) => SVal::Const(v | u32::from(imm)),
                        _ => SVal::Unknown,
                    };
                }
                Instruction::Addiu { rt, rs, imm } if rt != 0 => {
                    if rt == 29 && rs == 29 && imm < 0 && *frame_size == 0 {
                        *frame_size = -imm;
                        reg[29] = SVal::SpOffset(0);
                    } else {
                        reg[rt as usize] = match reg[rs as usize] {
                            SVal::Const(v) => SVal::Const(v.wrapping_add(i32::from(imm) as u32)),
                            SVal::Arg(ArgSlot::Reg(4)) => SVal::ParamOffset(imm),
                            SVal::ParamOffset(o) => {
                                o.checked_add(imm).map_or(SVal::Unknown, SVal::ParamOffset)
                            }
                            SVal::SpOffset(o) => {
                                o.checked_add(imm).map_or(SVal::Unknown, SVal::SpOffset)
                            }
                            _ => SVal::Unknown,
                        };
                    }
                }
                Instruction::Addu { rd, rs, rt } | Instruction::Or { rd, rs, rt } if rd != 0 => {
                    reg[rd as usize] = match (reg[rs as usize], reg[rt as usize]) {
                        (SVal::Const(0), other) | (other, SVal::Const(0)) => other,
                        (SVal::Arg(slot), SVal::SizeChunkOf(_))
                        | (SVal::SizeChunkOf(_), SVal::Arg(slot)) => SVal::ArgPlusChunk(slot),
                        (SVal::Const(a), SVal::Const(b)) => SVal::Const(a.wrapping_add(b)),
                        _ => SVal::Unknown,
                    };
                }
                Instruction::Subu { rd, rs, rt } if rd != 0 => {
                    // `subu v0, size, rem` computes current chunk offset from `size`.
                    if let (SVal::Arg(slot), SVal::Arg(slot2)) = (reg[rs as usize], reg[rt as usize])
                    {
                        if slot == slot2 {
                            *rem_of = Some(slot);
                            reg[rd as usize] = SVal::SizeChunkOf(slot);
                        } else {
                            reg[rd as usize] = SVal::Unknown;
                        }
                    } else {
                        reg[rd as usize] = SVal::Unknown;
                    }
                }
                Instruction::Sltiu { rt, rs, imm } if rt != 0 && imm > 0 => {
                    if let SVal::Arg(slot) = reg[rs as usize] {
                        *rem_of = Some(slot);
                    }
                    reg[rt as usize] = SVal::Unknown;
                }
                Instruction::Lw { rt, base, off } if rt != 0 => {
                    if base == 29 && *frame_size > 0 && off >= *frame_size {
                        reg[rt as usize] = SVal::Arg(ArgSlot::Stack(off - *frame_size));
                    } else {
                        reg[rt as usize] = SVal::Unknown;
                    }
                }
                Instruction::Sw { rt, base, off } => {
                    if matches!(
                        reg[base as usize],
                        SVal::ReqPtr | SVal::Arg(ArgSlot::Reg(4))
                    ) {
                        let stored = match reg[rt as usize] {
                            SVal::Const(c) if c > 0 && rem_of.is_some() => {
                                SVal::SizeChunkOf(rem_of.unwrap())
                            }
                            other => other,
                        };
                        req_fields.insert(off, stored);
                    }
                }
                _ => {}
            }
        };

        let mut pc = fn_va;
        let end_pc = fn_va.saturating_add((MAX_SCAN_WORDS as u32) * 4);
        while pc < end_pc {
            let Some(word) = read_word(bytes, va_start, pc) else {
                break;
            };
            let inst = decode(word);
            match inst {
                Instruction::Jal { .. } => {
                    // Execute delay slot first!
                    if let Some(dw) = read_word(bytes, va_start, pc + 4) {
                        step_s(
                            decode(dw),
                            &mut reg,
                            &mut frame_size,
                            &mut req_fields,
                            &mut rem_of,
                        );
                    }
                    // Check if this call sends a populated request struct to any worker queue!
                    let queue_hit = match reg[4] {
                        SVal::Const(addr) => Some(QueueId::Global(addr)),
                        SVal::ParamOffset(off) => Some(QueueId::ParamOffset(off)),
                        _ => None,
                    };
                    let is_req_arg = matches!(reg[5], SVal::ReqPtr | SVal::Arg(ArgSlot::Reg(4)));
                    if let (Some(q), true) = (queue_hit, is_req_arg) {
                        for layout in layouts {
                            if layout.queue != q {
                                continue;
                            }
                            let dev_slot = match req_fields.get(&layout.dev_off).copied() {
                                Some(SVal::Arg(s) | SVal::ArgPlusChunk(s)) => Some(s),
                                _ => None,
                            };
                            let dram_slot = match req_fields.get(&layout.dram_off).copied() {
                                Some(SVal::Arg(s) | SVal::ArgPlusChunk(s)) => Some(s),
                                _ => None,
                            };
                            let size_slot = match req_fields.get(&layout.size_off).copied() {
                                Some(SVal::Arg(s) | SVal::SizeChunkOf(s)) => Some(s),
                                _ => None,
                            };
                            let (Some(dev_slot), Some(dram_slot), Some(size_slot)) =
                                (dev_slot, dram_slot, size_slot)
                            else {
                                continue;
                            };
                            match layout.dir_off {
                                None => {
                                    if let (
                                        ArgSlot::Reg(dev_reg),
                                        ArgSlot::Reg(dram_reg),
                                        ArgSlot::Reg(size_reg),
                                    ) = (dev_slot, dram_slot, size_slot)
                                    {
                                        let sub = VerifiedDmaSubmitter {
                                            entry_va: fn_va,
                                            dev_reg,
                                            dram_reg,
                                            size_reg,
                                        };
                                        if !direct_submitters.contains(&sub) {
                                            direct_submitters.push(sub);
                                        }
                                    }
                                }
                                Some(d_off) => match req_fields.get(&d_off).copied() {
                                    Some(SVal::Const(0)) => {
                                        if let (
                                            ArgSlot::Reg(dev_reg),
                                            ArgSlot::Reg(dram_reg),
                                            ArgSlot::Reg(size_reg),
                                        ) = (dev_slot, dram_slot, size_slot)
                                        {
                                            let sub = VerifiedDmaSubmitter {
                                                entry_va: fn_va,
                                                dev_reg,
                                                dram_reg,
                                                size_reg,
                                            };
                                            if !direct_submitters.contains(&sub) {
                                                direct_submitters.push(sub);
                                            }
                                        }
                                    }
                                    Some(SVal::Arg(dir_slot)) => {
                                        let p = ParameterizedSubmitter {
                                            entry_va: fn_va,
                                            dev_slot,
                                            dram_slot,
                                            size_slot,
                                            dir_slot,
                                        };
                                        if !parameterized.contains(&p) {
                                            parameterized.push(p);
                                        }
                                    }
                                    _ => {}
                                },
                            }
                        }
                    }
                    // A 1-arg helper call taking `Arg(a0)` (e.g. request pool alloc)
                    // returns a `ReqPtr` in `v0`.
                    let returns_req = matches!(reg[4], SVal::Arg(ArgSlot::Reg(4)));
                    for clob in [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 24, 25, 31] {
                        reg[clob] = SVal::Unknown;
                    }
                    if returns_req {
                        reg[2] = SVal::ReqPtr;
                    }
                    pc = pc.wrapping_add(8);
                    continue;
                }
                Instruction::Jr { rs: 31 } => break,
                other => {
                    step_s(
                        other,
                        &mut reg,
                        &mut frame_size,
                        &mut req_fields,
                        &mut rem_of,
                    );
                    pc = pc.wrapping_add(4);
                }
            }
        }
    }

    // Lift 1-level `OS_READ` wrappers around parameterized submitters (e.g.
    // wrapper passing `dir = 0` and forwarding `(dev, dram, size)`).
    for param_sub in &parameterized {
        for call_pc in collect_authoritative_calls_to(cfg, param_sub.entry_va) {
            let Some(wrap_va) = find_enclosing_function_start(cfg, bytes, va_start, call_pc) else {
                continue;
            };
            let mut reg = [SVal::Unknown; 32];
            reg[0] = SVal::Const(0);
            reg[4] = SVal::Arg(ArgSlot::Reg(4));
            reg[5] = SVal::Arg(ArgSlot::Reg(5));
            reg[6] = SVal::Arg(ArgSlot::Reg(6));
            reg[7] = SVal::Arg(ArgSlot::Reg(7));
            let mut stack_slots: BTreeMap<i16, SVal> = BTreeMap::new();

            let step_w = |inst: Instruction,
                          reg: &mut [SVal; 32],
                          stack_slots: &mut BTreeMap<i16, SVal>| {
                match inst {
                    Instruction::Addiu { rt, rs, imm } if rt != 0 => {
                        if rt == 29 && rs == 29 {
                            // stack frame alloc
                        } else {
                            reg[rt as usize] = match reg[rs as usize] {
                                SVal::Const(v) => SVal::Const(v.wrapping_add(i32::from(imm) as u32)),
                                _ => SVal::Unknown,
                            };
                        }
                    }
                    Instruction::Addu { rd, rs, rt } | Instruction::Or { rd, rs, rt }
                        if rd != 0 =>
                    {
                        reg[rd as usize] = match (reg[rs as usize], reg[rt as usize]) {
                            (SVal::Const(0), other) | (other, SVal::Const(0)) => other,
                            _ => SVal::Unknown,
                        };
                    }
                    Instruction::Sw { rt, base: 29, off } => {
                        stack_slots.insert(off, reg[rt as usize]);
                    }
                    _ => {}
                }
            };

            let mut pc = wrap_va;
            while pc <= call_pc {
                let Some(word) = read_word(bytes, va_start, pc) else {
                    break;
                };
                let inst = decode(word);
                if let Instruction::Jal { .. } = inst {
                    if let Some(dw) = read_word(bytes, va_start, pc + 4) {
                        step_w(decode(dw), &mut reg, &mut stack_slots);
                    }
                    if pc == call_pc {
                        let read_slot = |slot: ArgSlot| -> SVal {
                            match slot {
                                ArgSlot::Reg(r) => reg[r as usize],
                                ArgSlot::Stack(off) => {
                                    stack_slots.get(&off).copied().unwrap_or(SVal::Unknown)
                                }
                            }
                        };
                        if read_slot(param_sub.dir_slot) == SVal::Const(0) {
                            if let (
                                SVal::Arg(ArgSlot::Reg(dev_reg)),
                                SVal::Arg(ArgSlot::Reg(dram_reg)),
                                SVal::Arg(ArgSlot::Reg(size_reg)),
                            ) = (
                                read_slot(param_sub.dev_slot),
                                read_slot(param_sub.dram_slot),
                                read_slot(param_sub.size_slot),
                            ) {
                                let sub = VerifiedDmaSubmitter {
                                    entry_va: wrap_va,
                                    dev_reg,
                                    dram_reg,
                                    size_reg,
                                };
                                if !direct_submitters.contains(&sub) {
                                    direct_submitters.push(sub);
                                }
                            }
                        }
                        break;
                    }
                    for clob in [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 24, 25, 31] {
                        reg[clob] = SVal::Unknown;
                    }
                    pc = pc.wrapping_add(8);
                    continue;
                }
                step_w(inst, &mut reg, &mut stack_slots);
                pc = pc.wrapping_add(4);
            }
        }
    }

    direct_submitters
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PairExpr {
    Unknown,
    Concrete(u32),
    RegPlusConst { reg: u8, offset: u32 },
}

#[derive(Debug, Clone, Copy)]
struct ObservedDmaCall {
    call_pc: u32,
    dev: PairExpr,
    dram: PairExpr,
    size: PairExpr,
}

/// Gate 5: pair a verified `osMapTLB` call site with the immediately preceding
/// verified `OS_READ` DMA call sharing the exact same destination buffer.
fn pair_dma_and_map_tlb_sites(
    ctx: &PrimaryAliasContext<'_>,
    map_callees: &BTreeSet<u32>,
    submitters: &[VerifiedDmaSubmitter],
) -> Vec<SecondaryCandidate> {
    let rom_len = match u32::try_from(ctx.rom.bytes.len()) {
        Ok(len) => len,
        Err(_) => return Vec::new(),
    };
    let submitter_by_va: BTreeMap<u32, VerifiedDmaSubmitter> = submitters
        .iter()
        .copied()
        .map(|s| (s.entry_va, s))
        .collect();

    let mut candidates = Vec::new();
    let mut conflicting_slots: BTreeSet<u8> = BTreeSet::new();
    let mut slot_claims: BTreeMap<u8, (u32, u32, u32)> = BTreeMap::new();

    for &map_callee in map_callees {
        for map_call_pc in collect_authoritative_calls_to(ctx.alias_cfg, map_callee) {
            let prefix_start = find_enclosing_function_start(
                ctx.alias_cfg,
                ctx.alias_bytes,
                ctx.alias_va_start,
                map_call_pc,
            )
            .map_or_else(
                || {
                    map_call_pc
                        .saturating_sub((MAX_PAIR_LOOKBACK_WORDS as u32) * 4)
                        .max(ctx.alias_va_start)
                },
                |fn_start| {
                    fn_start.max(
                        map_call_pc
                            .saturating_sub((MAX_PAIR_LOOKBACK_WORDS as u32) * 4)
                            .max(ctx.alias_va_start),
                    )
                },
            );

            #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
            enum MemKey {
                RegOff(u8, u32),
                Concrete(u32),
            }

            let mut reg = [PairExpr::Unknown; 32];
            for r in 1..32u8 {
                reg[r as usize] = PairExpr::RegPlusConst { reg: r, offset: 0 };
            }
            reg[0] = PairExpr::Concrete(0);
            let mut local_mem: BTreeMap<MemKey, PairExpr> = BTreeMap::new();
            let mut last_dma: Option<ObservedDmaCall> = None;

            let mem_key = |base_expr: PairExpr, off: i16| -> Option<MemKey> {
                match base_expr {
                    PairExpr::RegPlusConst { reg: b, offset } => {
                        Some(MemKey::RegOff(b, offset.wrapping_add(i32::from(off) as u32)))
                    }
                    PairExpr::Concrete(addr) => {
                        Some(MemKey::Concrete(addr.wrapping_add(i32::from(off) as u32)))
                    }
                    PairExpr::Unknown => None,
                }
            };

            let step_expr = |inst: Instruction,
                             reg: &mut [PairExpr; 32],
                             local_mem: &mut BTreeMap<MemKey, PairExpr>| {
                match inst {
                    Instruction::Lui { rt, imm } if rt != 0 => {
                        reg[rt as usize] = PairExpr::Concrete(u32::from(imm) << 16);
                    }
                    Instruction::Ori { rt, rs, imm } if rt != 0 => {
                        reg[rt as usize] = match reg[rs as usize] {
                            PairExpr::Concrete(v) => PairExpr::Concrete(v | u32::from(imm)),
                            _ => PairExpr::Unknown,
                        };
                    }
                    Instruction::Addiu { rt, rs, imm } if rt != 0 => {
                        reg[rt as usize] = match reg[rs as usize] {
                            PairExpr::Concrete(v) => {
                                PairExpr::Concrete(v.wrapping_add(i32::from(imm) as u32))
                            }
                            PairExpr::RegPlusConst { reg: base, offset } => PairExpr::RegPlusConst {
                                reg: base,
                                offset: offset.wrapping_add(i32::from(imm) as u32),
                            },
                            PairExpr::Unknown => PairExpr::Unknown,
                        };
                    }
                    Instruction::Addu { rd, rs, rt } if rd != 0 => {
                        reg[rd as usize] = match (reg[rs as usize], reg[rt as usize]) {
                            (PairExpr::Concrete(a), PairExpr::Concrete(b)) => {
                                PairExpr::Concrete(a.wrapping_add(b))
                            }
                            (PairExpr::RegPlusConst { reg: r, offset }, PairExpr::Concrete(c))
                            | (PairExpr::Concrete(c), PairExpr::RegPlusConst { reg: r, offset }) => {
                                PairExpr::RegPlusConst {
                                    reg: r,
                                    offset: offset.wrapping_add(c),
                                }
                            }
                            _ => PairExpr::Unknown,
                        };
                    }
                    Instruction::Subu { rd, rs, rt } if rd != 0 => {
                        reg[rd as usize] = match (reg[rs as usize], reg[rt as usize]) {
                            (PairExpr::Concrete(a), PairExpr::Concrete(b)) => {
                                PairExpr::Concrete(a.wrapping_sub(b))
                            }
                            _ => PairExpr::Unknown,
                        };
                    }
                    Instruction::Or { rd, rs, rt } if rd != 0 => {
                        reg[rd as usize] = match (reg[rs as usize], reg[rt as usize]) {
                            (PairExpr::Concrete(0), other) | (other, PairExpr::Concrete(0)) => other,
                            (PairExpr::Concrete(a), PairExpr::Concrete(b)) => {
                                PairExpr::Concrete(a | b)
                            }
                            _ => PairExpr::Unknown,
                        };
                    }
                    Instruction::Sll { rd, rt, sa } if rd != 0 => {
                        reg[rd as usize] = match reg[rt as usize] {
                            PairExpr::Concrete(v) => {
                                PairExpr::Concrete(v.wrapping_shl(u32::from(sa & 31)))
                            }
                            _ => PairExpr::Unknown,
                        };
                    }
                    Instruction::Srl { rd, rt, sa } if rd != 0 => {
                        reg[rd as usize] = match reg[rt as usize] {
                            PairExpr::Concrete(v) => {
                                PairExpr::Concrete(v.wrapping_shr(u32::from(sa & 31)))
                            }
                            _ => PairExpr::Unknown,
                        };
                    }
                    Instruction::Sw { rt, base, off } => {
                        if let Some(key) = mem_key(reg[base as usize], off) {
                            local_mem.insert(key, reg[rt as usize]);
                        }
                    }
                    Instruction::Sh { rt, base, off } => {
                        if let Some(key) = mem_key(reg[base as usize], off) {
                            let val = match reg[rt as usize] {
                                PairExpr::Concrete(v) => PairExpr::Concrete(v & 0xffff),
                                _ => PairExpr::Unknown,
                            };
                            local_mem.insert(key, val);
                        }
                    }
                    Instruction::Lw { rt, base, off } if rt != 0 => {
                        reg[rt as usize] = mem_key(reg[base as usize], off)
                            .and_then(|key| local_mem.get(&key).copied())
                            .unwrap_or(PairExpr::Unknown);
                    }
                    Instruction::Lhu { rt, base, off } if rt != 0 => {
                        reg[rt as usize] = match mem_key(reg[base as usize], off)
                            .and_then(|key| local_mem.get(&key).copied())
                        {
                            Some(PairExpr::Concrete(v)) => PairExpr::Concrete(v & 0xffff),
                            _ => PairExpr::Unknown,
                        };
                    }
                    Instruction::Sltu { rd, .. } | Instruction::Slt { rd, .. } if rd != 0 => {
                        reg[rd as usize] = PairExpr::Unknown;
                    }
                    _ => {}
                }
            };

            let mut pc = prefix_start;
            while pc <= map_call_pc {
                let Some(word) = read_word(ctx.alias_bytes, ctx.alias_va_start, pc) else {
                    break;
                };
                let inst = decode(word);
                if let Instruction::Jal { target } = inst {
                    let callee =
                        ((pc.wrapping_add(4)) & 0xf000_0000) | ((target & 0x03ff_ffff) << 2);
                    if let Some(dw) = read_word(ctx.alias_bytes, ctx.alias_va_start, pc + 4) {
                        step_expr(decode(dw), &mut reg, &mut local_mem);
                    }
                    if pc == map_call_pc {
                        break;
                    }
                    if let Some(sub) = submitter_by_va.get(&callee) {
                        last_dma = Some(ObservedDmaCall {
                            call_pc: pc,
                            dev: reg[sub.dev_reg as usize],
                            dram: reg[sub.dram_reg as usize],
                            size: reg[sub.size_reg as usize],
                        });
                    }
                    // MIPS o32: caller-saved registers clobbered across calls;
                    // callee-saved (`s0..s7`, `sp`, `fp`, `gp`) preserved.
                    for clob in [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 24, 25, 31] {
                        reg[clob] = PairExpr::Unknown;
                    }
                    pc = pc.wrapping_add(8);
                    continue;
                }
                step_expr(inst, &mut reg, &mut local_mem);
                pc = pc.wrapping_add(4);
            }

            // Validate `osMapTLB` arguments at `map_call_pc`.
            let PairExpr::Concrete(index_u32) = reg[4] else {
                continue;
            };
            if index_u32 >= 32 {
                continue;
            }
            let slot = index_u32 as u8;
            if ctx.primary_active_slots.contains(&slot) {
                continue;
            }
            let PairExpr::Concrete(page_mask) = reg[5] else {
                continue;
            };
            if (page_mask & !PAGE_MASK_BITS) != 0 || !SUPPORTED_PAGE_MASKS.contains(&page_mask) {
                continue;
            }
            let page_size = ((page_mask >> 13) + 1) * 0x1000;
            let PairExpr::Concrete(vaddr) = reg[6] else {
                continue;
            };
            if !is_tlb_mapped_code_va(vaddr) || !vaddr.is_multiple_of(page_size.saturating_mul(2)) {
                continue;
            }
            let even = reg[7];
            let odd = mem_key(reg[29], 16)
                .and_then(|key| local_mem.get(&key).copied())
                .unwrap_or(PairExpr::Unknown);
            let PairExpr::Concrete(flags) = mem_key(reg[29], 20)
                .and_then(|key| local_mem.get(&key).copied())
                .unwrap_or(PairExpr::Unknown)
            else {
                continue;
            };
            // Require Valid (bit 1) and Global (bit 0).
            if (flags & (ENTRY_LO_VALID | ENTRY_LO_GLOBAL)) != (ENTRY_LO_VALID | ENTRY_LO_GLOBAL) {
                continue;
            }

            let (buffer_id, mapped_bytes) = match (even, odd) {
                (PairExpr::Concrete(p), PairExpr::Concrete(u32::MAX))
                    if p.is_multiple_of(page_size) =>
                {
                    (BufferId::ConcretePhys(p), page_size)
                }
                (PairExpr::Concrete(p), PairExpr::Concrete(p2))
                    if p.is_multiple_of(page_size) && p.checked_add(page_size) == Some(p2) =>
                {
                    (BufferId::ConcretePhys(p), page_size.saturating_mul(2))
                }
                (
                    PairExpr::RegPlusConst {
                        reg: r,
                        offset: 0x8000_0000,
                    },
                    PairExpr::Concrete(u32::MAX),
                ) => (BufferId::SymbolicKseg0Reg(r), page_size),
                (
                    PairExpr::RegPlusConst {
                        reg: r,
                        offset: 0x8000_0000,
                    },
                    PairExpr::RegPlusConst { reg: r2, offset: o2 },
                ) if r == r2 && o2 == 0x8000_0000u32.wrapping_add(page_size) => {
                    (BufferId::SymbolicKseg0Reg(r), page_size.saturating_mul(2))
                }
                _ => continue,
            };

            let Some(dma) = last_dma else {
                continue;
            };
            let dram_matches = match (buffer_id, dma.dram) {
                (BufferId::ConcretePhys(p), PairExpr::Concrete(dram_va)) => {
                    dram_va.checked_add(4).and_then(|end| {
                        direct_mapped_physical_span(dram_va, end)
                    }).is_some_and(|span| span.start == p)
                }
                (
                    BufferId::SymbolicKseg0Reg(r),
                    PairExpr::RegPlusConst { reg: dr, offset: 0 },
                ) => r == dr,
                _ => false,
            };
            if !dram_matches {
                continue;
            }

            let (PairExpr::Concrete(raw_dev), PairExpr::Concrete(byte_len)) = (dma.dev, dma.size)
            else {
                continue;
            };
            if byte_len == 0 || !byte_len.is_multiple_of(4) || byte_len > mapped_bytes {
                continue;
            }
            let Some((rom_start, rom_end)) =
                normalize_cart_rom_device_address(raw_dev, byte_len, rom_len)
            else {
                continue;
            };
            let Some(va_end) = vaddr.checked_add(byte_len) else {
                continue;
            };

            if let Some(&prev) = slot_claims.get(&slot) {
                if prev != (vaddr, rom_start, rom_end) {
                    conflicting_slots.insert(slot);
                }
            } else {
                slot_claims.insert(slot, (vaddr, rom_start, rom_end));
            }

            candidates.push(SecondaryCandidate {
                tlb_slot: slot,
                vaddr,
                va_end,
                rom_start,
                rom_end,
                dma_call_pc: dma.call_pc,
                map_call_pc,
            });
        }
    }

    candidates.retain(|c| !conflicting_slots.contains(&c.tlb_slot));
    candidates.sort();
    candidates.dedup_by(|a, b| {
        a.tlb_slot == b.tlb_slot
            && a.vaddr == b.vaddr
            && a.rom_start == b.rom_start
            && a.rom_end == b.rom_end
    });
    candidates
}

fn collect_authoritative_direct_calls_into(cfg: &Cfg, va_start: u32, va_end: u32) -> Vec<u32> {
    let mut roots = BTreeSet::new();
    for block in &cfg.blocks {
        if let BlockTerminator::Call { target, .. } = block.terminator {
            if target.is_multiple_of(4) && va_start <= target && target < va_end {
                roots.insert(target);
            }
        }
    }
    roots.into_iter().collect()
}

/// Recover and admit non-overlapping secondary TLB-mapped banks loaded from
/// `boot_tlb_alias_0` via a proven `PI-DMA -> osMapTLB` pair.
pub(super) fn scan_secondary_tlb_mapped_banks(
    ctx: &PrimaryAliasContext<'_>,
    db: &mut FactDb,
) -> usize {
    let alias_words: Vec<u32> = ctx
        .alias_bytes
        .chunks_exact(4)
        .map(|chunk| u32::from_be_bytes(chunk.try_into().expect("four-byte word")))
        .collect();
    let Ok(Some(recv_binding)) = discover_recv_mesg_host_binding(&alias_words, ctx.alias_va_start)
    else {
        return 0;
    };
    let os_recv_mesg = recv_binding.vram;
    if !(ctx.alias_va_start <= os_recv_mesg && os_recv_mesg < ctx.alias_va_end) {
        return 0;
    }

    let map_callees = find_verified_os_map_tlb_callees(
        ctx.alias_cfg,
        ctx.alias_bytes,
        ctx.alias_va_start,
        ctx.alias_va_end,
    );
    if map_callees.is_empty() {
        return 0;
    }

    let pi_raw_fns = find_verified_pi_raw_start_dma(
        ctx.alias_cfg,
        ctx.alias_bytes,
        ctx.alias_va_start,
        ctx.alias_va_end,
    );
    if pi_raw_fns.is_empty() {
        return 0;
    }

    let layouts = derive_pi_dma_worker_layouts(
        ctx.alias_cfg,
        ctx.alias_bytes,
        ctx.alias_va_start,
        &pi_raw_fns,
        os_recv_mesg,
    );
    if layouts.is_empty() {
        return 0;
    }

    let submitters = derive_verified_dma_submitters(
        ctx.alias_cfg,
        ctx.alias_bytes,
        ctx.alias_va_start,
        ctx.alias_va_end,
        &layouts,
    );
    if submitters.is_empty() {
        return 0;
    }

    let candidates = pair_dma_and_map_tlb_sites(ctx, &map_callees, &submitters);
    if candidates.is_empty() {
        return 0;
    }

    let mut admitted_spans: Vec<(u32, u32)> = vec![
        (ctx.boot_va_start, ctx.boot_va_end),
        (ctx.alias_va_start, ctx.alias_va_end),
    ];
    let mut admitted = 0usize;

    for (idx, cand) in candidates.iter().enumerate() {
        if admitted >= MAX_SECONDARY_BANKS {
            break;
        }
        // Reject if this candidate overlaps any other candidate VA span.
        let overlaps_sibling = candidates.iter().enumerate().any(|(other_idx, other)| {
            other_idx != idx && cand.vaddr < other.va_end && other.vaddr < cand.va_end
        });
        if overlaps_sibling {
            continue;
        }
        let overlaps_existing = admitted_spans
            .iter()
            .any(|&(s, e)| cand.vaddr < e && s < cand.va_end);
        if overlaps_existing {
            continue;
        }

        // Gate 6: executable corroboration from `boot_tlb_alias_0` and clean decode.
        let incoming_roots =
            collect_authoritative_direct_calls_into(ctx.alias_cfg, cand.vaddr, cand.va_end);
        if incoming_roots.is_empty() {
            continue;
        }
        let Some(seg_bytes) = ctx
            .rom
            .bytes
            .get(cand.rom_start as usize..cand.rom_end as usize)
        else {
            continue;
        };
        if seg_bytes.len() as u32 != cand.va_end - cand.vaddr {
            continue;
        }

        let bank_ordinal = admitted + 1;
        let bank_name = format!("boot_tlb_alias_{bank_ordinal}");
        let closure =
            build_cfg_value_set_closed(&bank_name, seg_bytes, cand.vaddr, &incoming_roots);
        if !incoming_roots
            .iter()
            .all(|&root| alias_cfg_decodes_cleanly(&closure.cfg, seg_bytes, cand.vaddr, root))
        {
            continue;
        }

        let evidence_fact = db.insert(Fact::Evidence {
            subject: BankAddr::new(&bank_name, cand.vaddr),
            note: format!(
                "secondary TLB-mapped bank (slot {}) from {} DMA@0x{:08x} + osMapTLB@0x{:08x}: ROM [0x{:x},0x{:x}) -> VA [0x{:08x},0x{:08x}) corroborated by {} direct call(s)",
                cand.tlb_slot,
                ctx.alias_bank,
                cand.dma_call_pc,
                cand.map_call_pc,
                cand.rom_start,
                cand.rom_end,
                cand.vaddr,
                cand.va_end,
                incoming_roots.len(),
            ),
        });
        let mapping_fact = db.insert(Fact::RomMapping {
            bank: bank_name.clone(),
            rom_space: RomAddressSpace::Physical,
            rom_start: cand.rom_start,
            rom_end: cand.rom_end,
            va_start: cand.vaddr,
            va_end: cand.va_end,
        });
        db.conclude(
            format!("bank:{bank_name}"),
            ProofState::Proven,
            vec![evidence_fact, mapping_fact],
            "boot_tlb_alias_secondary_dma_mapped_bank",
        )
        .expect("first conclusion for secondary boot_tlb_alias bank");
        admitted_spans.push((cand.vaddr, cand.va_end));
        admitted += 1;
    }

    admitted
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::banks::BOOT_COPY_ROM_START;

    const NOP: u32 = 0x0000_0000;
    const TLBWI: u32 = 0x4200_0002;

    fn lui(rt: u32, imm: u16) -> u32 {
        (0x0f << 26) | (rt << 16) | u32::from(imm)
    }
    fn ori(rt: u32, rs: u32, imm: u16) -> u32 {
        (0x0d << 26) | (rs << 21) | (rt << 16) | u32::from(imm)
    }
    fn andi(rt: u32, rs: u32, imm: u16) -> u32 {
        (0x0c << 26) | (rs << 21) | (rt << 16) | u32::from(imm)
    }
    fn addiu(rt: u32, rs: u32, imm: i16) -> u32 {
        (0x09 << 26) | (rs << 21) | (rt << 16) | u32::from(imm as u16)
    }
    fn addi(rt: u32, rs: u32, imm: i16) -> u32 {
        (0x08 << 26) | (rs << 21) | (rt << 16) | u32::from(imm as u16)
    }
    fn addu(rd: u32, rs: u32, rt: u32) -> u32 {
        (rs << 21) | (rt << 16) | (rd << 11) | 0x21
    }
    fn subu(rd: u32, rs: u32, rt: u32) -> u32 {
        (rs << 21) | (rt << 16) | (rd << 11) | 0x23
    }
    fn and_r(rd: u32, rs: u32, rt: u32) -> u32 {
        (rs << 21) | (rt << 16) | (rd << 11) | 0x24
    }
    fn or_r(rd: u32, rs: u32, rt: u32) -> u32 {
        (rs << 21) | (rt << 16) | (rd << 11) | 0x25
    }
    fn sltiu(rt: u32, rs: u32, imm: i16) -> u32 {
        (0x0b << 26) | (rs << 21) | (rt << 16) | u32::from(imm as u16)
    }
    fn sll(rd: u32, rt: u32, sa: u32) -> u32 {
        (rt << 16) | (rd << 11) | ((sa & 31) << 6)
    }
    fn srl(rd: u32, rt: u32, sa: u32) -> u32 {
        (rt << 16) | (rd << 11) | ((sa & 31) << 6) | 0x02
    }
    fn lw(rt: u32, base: u32, off: i16) -> u32 {
        (0x23 << 26) | (base << 21) | (rt << 16) | u32::from(off as u16)
    }
    fn lhu(rt: u32, base: u32, off: i16) -> u32 {
        (0x25 << 26) | (base << 21) | (rt << 16) | u32::from(off as u16)
    }
    fn sw(rt: u32, base: u32, off: i16) -> u32 {
        (0x2b << 26) | (base << 21) | (rt << 16) | u32::from(off as u16)
    }
    fn sh(rt: u32, base: u32, off: i16) -> u32 {
        (0x29 << 26) | (base << 21) | (rt << 16) | u32::from(off as u16)
    }
    fn beq(rs: u32, rt: u32, off: i16) -> u32 {
        (0x04 << 26) | (rs << 21) | (rt << 16) | u32::from(off as u16)
    }
    fn bne(rs: u32, rt: u32, off: i16) -> u32 {
        (0x05 << 26) | (rs << 21) | (rt << 16) | u32::from(off as u16)
    }
    fn beql(rs: u32, rt: u32, off: i16) -> u32 {
        (0x14 << 26) | (rs << 21) | (rt << 16) | u32::from(off as u16)
    }
    fn j(target: u32) -> u32 {
        (0x02 << 26) | ((target >> 2) & 0x03ff_ffff)
    }
    fn jal(target: u32) -> u32 {
        (0x03 << 26) | ((target >> 2) & 0x03ff_ffff)
    }
    fn jr(rs: u32) -> u32 {
        (rs << 21) | 0x08
    }
    fn mfc0(rt: u32, cop0d: u32) -> u32 {
        (0x10 << 26) | (rt << 16) | (cop0d << 11)
    }
    fn mtc0(rt: u32, cop0d: u32) -> u32 {
        (0x10 << 26) | (0x04 << 21) | (rt << 16) | (cop0d << 11)
    }

    const ZERO: u32 = 0;
    const V0: u32 = 2;
    const V1: u32 = 3;
    const A0: u32 = 4;
    const A1: u32 = 5;
    const A2: u32 = 6;
    const A3: u32 = 7;
    const T0: u32 = 8;
    const T1: u32 = 9;
    const T5: u32 = 13;
    const T6: u32 = 14;
    const T7: u32 = 15;
    const S0: u32 = 16;
    const S1: u32 = 17;
    const S2: u32 = 18;
    const S3: u32 = 19;
    const S4: u32 = 20;
    const S5: u32 = 21;
    const S6: u32 = 22;
    const T8: u32 = 24;
    const T9: u32 = 25;
    const SP: u32 = 29;
    const RA: u32 = 31;

    fn os_map_tlb_words() -> Vec<u32> {
        vec![
            lw(T8, SP, 16),
            addi(T0, ZERO, 7),
            lw(T9, SP, 20),
            addi(T7, ZERO, -1),
            and_r(T9, T9, T0),
            ori(T9, T9, 0x0018),
            mfc0(T0, 10),
            mtc0(A0, 0),
            mtc0(A1, 5),
            mtc0(A2, 10),
            beq(A3, T7, 5),
            addi(T6, ZERO, 1),
            srl(T5, A3, 6),
            or_r(T5, T5, T9),
            beq(ZERO, ZERO, 2),
            mtc0(T5, 2),
            mtc0(T6, 2),
            beq(T8, T7, 4),
            mtc0(T6, 3),
            srl(T5, T8, 6),
            or_r(T5, T5, T9),
            mtc0(T5, 3),
            TLBWI,
            NOP,
            mtc0(T0, 10),
            jr(RA),
            NOP,
        ]
    }

    fn os_pi_raw_start_dma_words(v2p_va: u32) -> Vec<u32> {
        vec![
            addiu(SP, SP, -32),
            sw(S0, SP, 16),
            addu(S0, A0, ZERO),
            sw(S1, SP, 20),
            addu(S1, A1, ZERO),
            addu(A0, A2, ZERO),
            lui(V0, 0xa460),
            ori(V0, V0, 0x0010),
            sw(RA, SP, 28),
            sw(S2, SP, 24),
            lw(V0, V0, 0),
            andi(V0, V0, 0x0003),
            beq(V0, ZERO, 1),
            addu(S2, A3, ZERO),
            jal(v2p_va),
            NOP,
            lui(A2, 0xa460),
            ori(A2, A2, 0x0004),
            lui(A1, 0x1fff),
            ori(A1, A1, 0xffff),
            lui(A0, 0xa460),
            sw(V0, A0, 0),
            or_r(V1, ZERO, S1),
            and_r(V1, V1, A1),
            sw(V1, A2, 0),
            beql(S0, ZERO, 2),
            lui(V1, 0xa460),
            lui(V1, 0xa460),
            ori(V1, V1, 0x0008),
            j(0), // dummy; overwritten below
            ori(V1, V1, 0x000c),
            addiu(V0, S2, -1),
            sw(V0, V1, 0),
            lw(RA, SP, 28),
            lw(S2, SP, 24),
            lw(S1, SP, 20),
            lw(S0, SP, 16),
            jr(RA),
            addiu(SP, SP, 32),
        ]
    }

    #[test]
    fn verify_os_map_tlb_and_pi_raw_start_dma_accept_valid_and_reject_corrupted() {
        let va_start = 0x0020_0400u32;
        let map_va = 0x0020_0500u32;
        let v2p_va = 0x0020_0600u32;
        let raw_va = 0x0020_0620u32;
        let mut bytes = vec![0u8; 0x1000];

        fn place_words(bytes: &mut [u8], va_start: u32, va: u32, words: &[u32]) {
            let mut off = (va - va_start) as usize;
            for &word in words {
                bytes[off..off + 4].copy_from_slice(&word.to_be_bytes());
                off += 4;
            }
        }
        place_words(&mut bytes, va_start, map_va, &os_map_tlb_words());
        place_words(&mut bytes, va_start, v2p_va, &[addu(V0, A0, ZERO), jr(RA), NOP]);
        let mut raw_words = os_pi_raw_start_dma_words(v2p_va);
        // Patch the jump at index 29 to target index 31 (`addiu v0, s2, -1`)
        raw_words[29] = j(raw_va + 31 * 4);
        place_words(&mut bytes, va_start, raw_va, &raw_words);

        assert!(verify_os_map_tlb_callee(
            &bytes,
            va_start,
            va_start + bytes.len() as u32,
            map_va
        ));
        assert!(verify_pi_raw_start_dma(&bytes, va_start, raw_va));

        // Negative: corrupt PI_WR_LEN_REG to PI_RD_LEN_REG (0x0008) -> must refuse!
        let mut bad_raw = raw_words.clone();
        bad_raw[30] = ori(V1, V1, 0x0008);
        place_words(&mut bytes, va_start, raw_va, &bad_raw);
        assert!(!verify_pi_raw_start_dma(&bytes, va_start, raw_va));

        // Negative: corrupt osMapTLB to omit EntryHi restore -> must refuse!
        let mut bad_map = os_map_tlb_words();
        bad_map[24] = NOP;
        place_words(&mut bytes, va_start, map_va, &bad_map);
        assert!(!verify_os_map_tlb_callee(
            &bytes,
            va_start,
            va_start + bytes.len() as u32,
            map_va
        ));
    }

    #[test]
    fn pair_dma_and_map_tlb_supports_symbolic_kseg0_and_concrete_phys_and_rejects_mismatches() {
        // Construct a synthetic `boot_tlb_alias_0` bank containing:
        // - verified osMapTLB at 0x0020_0500
        // - two verified submitters:
        //   * sym_sub (0x0020_0600): dev=a1, dram=a3, size=a2
        //   * concrete_sub (0x0020_0620): dev=a0, dram=a1, size=a2
        // - caller_sym (0x0020_0700): loads ROM [0x120000, 0x124000) into s4 and maps 0x0040_0000 -> s4 + 0x8000_0000
        // - caller_conc (0x0020_0800): computes size via sh/lhu to s0, loads ROM [0x128000, 0x12c000) into 0x8060_0000 and maps 0x0060_0000 -> 0x0060_0000
        // - caller_bad_buf (0x0020_0900): DMA into 0x8060_0000 but maps 0x0070_0000 -> MUST NOT MATCH
        // - caller_bad_flags (0x0020_0a00): flags=6 (G=0) -> MUST NOT MATCH
        let alias_va_start = 0x0020_0400u32;
        let alias_len = 0x2000u32;
        let mut rom_bytes = vec![0u8; 0x14_0000];
        rom_bytes[0..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        rom_bytes[8..12].copy_from_slice(&0x8000_0400u32.to_be_bytes());

        let map_va = 0x0020_0500u32;
        let sym_sub_va = 0x0020_0600u32;
        let conc_sub_va = 0x0020_0620u32;
        let caller_sym = 0x0020_0700u32;
        let caller_conc = 0x0020_0800u32;
        let caller_bad_buf = 0x0020_0900u32;
        let caller_bad_flags = 0x0020_0a00u32;
        let entry_va = 0x0020_0400u32;

        let mut place = |va: u32, words: &[u32]| {
            let mut off = BOOT_COPY_ROM_START as usize + (va - alias_va_start) as usize;
            for &word in words {
                rom_bytes[off..off + 4].copy_from_slice(&word.to_be_bytes());
                off += 4;
            }
        };

        place(
            entry_va,
            &[
                addiu(SP, SP, -32),
                sw(RA, SP, 28),
                jal(caller_sym),
                NOP,
                jal(caller_conc),
                NOP,
                jal(caller_bad_buf),
                NOP,
                jal(caller_bad_flags),
                NOP,
                lw(RA, SP, 28),
                jr(RA),
                addiu(SP, SP, 32),
            ],
        );
        place(map_va, &os_map_tlb_words());
        place(sym_sub_va, &[jr(RA), NOP]);
        place(conc_sub_va, &[jr(RA), NOP]);

        // Symbolic KSEG0 buffer (s4): ROM 0x0012_0000, len 0x4000, mapped to 0x0040_0000 (slot 0)
        place(
            caller_sym,
            &[
                addiu(SP, SP, -32),
                sw(RA, SP, 28),
                lui(S2, 0x0012),
                addu(A1, S2, ZERO),
                lui(A2, 0x0000),
                ori(A2, A2, 0x4000),
                jal(sym_sub_va),
                addu(A3, S4, ZERO),
                addu(A0, ZERO, ZERO),
                lui(A1, 0x0007),
                ori(A1, A1, 0xe000),
                lui(A2, 0x0040),
                lui(A3, 0x8000),
                addu(A3, S4, A3),
                lui(V0, 0x8004),
                addu(V0, S4, V0),
                sw(V0, SP, 16),
                addiu(V0, ZERO, 7),
                jal(map_va),
                sw(V0, SP, 20),
                lw(RA, SP, 28),
                jr(RA),
                addiu(SP, SP, 32),
            ],
        );

        // Concrete physical buffer (0x8060_0000 -> 0x0060_0000) with sh/lhu size forwarding (slot 1)
        place(
            caller_conc,
            &[
                addiu(SP, SP, -32),
                sw(RA, SP, 28),
                lui(S0, 0x8005),
                lui(A1, 0xb012),
                ori(A1, A1, 0x8000),
                lui(V0, 0xb012),
                ori(V0, V0, 0xc000),
                subu(V0, V0, A1),
                srl(V0, V0, 12),
                sh(V0, S0, 0x100),
                addu(A0, A1, ZERO),
                lhu(A2, S0, 0x100),
                lui(A1, 0x8060),
                jal(conc_sub_va),
                sll(A2, A2, 12),
                addiu(A0, ZERO, 1),
                lui(A1, 0x001f),
                ori(A1, A1, 0xe000),
                lui(A2, 0x0060),
                addiu(V0, ZERO, -1),
                sw(V0, SP, 16),
                addiu(V0, ZERO, 7),
                lui(A3, 0x0060),
                jal(map_va),
                sw(V0, SP, 20),
                lw(RA, SP, 28),
                jr(RA),
                addiu(SP, SP, 32),
            ],
        );

        // Negative: mismatched buffer (DMA -> 0x8060_0000, map -> 0x0070_0000)
        place(
            caller_bad_buf,
            &[
                addiu(SP, SP, -32),
                sw(RA, SP, 28),
                lui(A0, 0xb012),
                ori(A0, A0, 0x8000),
                lui(A1, 0x8060),
                jal(conc_sub_va),
                ori(A2, ZERO, 0x4000),
                addiu(A0, ZERO, 2),
                lui(A1, 0x001f),
                ori(A1, A1, 0xe000),
                lui(A2, 0x0080),
                addiu(V0, ZERO, -1),
                sw(V0, SP, 16),
                addiu(V0, ZERO, 7),
                lui(A3, 0x0070),
                jal(map_va),
                sw(V0, SP, 20),
                lw(RA, SP, 28),
                jr(RA),
                addiu(SP, SP, 32),
            ],
        );

        // Negative: non-global flags=6 (G=0)
        place(
            caller_bad_flags,
            &[
                addiu(SP, SP, -32),
                sw(RA, SP, 28),
                lui(A0, 0xb012),
                ori(A0, A0, 0x8000),
                lui(A1, 0x8060),
                jal(conc_sub_va),
                ori(A2, ZERO, 0x4000),
                addiu(A0, ZERO, 3),
                lui(A1, 0x001f),
                ori(A1, A1, 0xe000),
                lui(A2, 0x00a0),
                addiu(V0, ZERO, -1),
                sw(V0, SP, 16),
                addiu(V0, ZERO, 6),
                lui(A3, 0x0060),
                jal(map_va),
                sw(V0, SP, 20),
                lw(RA, SP, 28),
                jr(RA),
                addiu(SP, SP, 32),
            ],
        );

        let rom = crate::normalize(&rom_bytes).unwrap();
        let alias_bytes = &rom.bytes[BOOT_COPY_ROM_START as usize..BOOT_COPY_ROM_START as usize + alias_len as usize];
        let closure = build_cfg_value_set_closed("boot_tlb_alias_0", alias_bytes, alias_va_start, &[entry_va]);
        let ctx = PrimaryAliasContext {
            rom: &rom,
            boot_va_start: 0x8000_0400,
            boot_va_end: 0x8010_0400,
            alias_bank: "boot_tlb_alias_0",
            alias_bytes,
            alias_va_start,
            alias_va_end: alias_va_start + alias_len,
            alias_cfg: &closure.cfg,
            primary_active_slots: BTreeSet::from([31u8]),
        };
        let map_callees = BTreeSet::from([map_va]);
        let submitters = vec![
            VerifiedDmaSubmitter {
                entry_va: sym_sub_va,
                dev_reg: 5,
                dram_reg: 7,
                size_reg: 6,
            },
            VerifiedDmaSubmitter {
                entry_va: conc_sub_va,
                dev_reg: 4,
                dram_reg: 5,
                size_reg: 6,
            },
        ];
        let candidates = pair_dma_and_map_tlb_sites(&ctx, &map_callees, &submitters);
        assert_eq!(candidates.len(), 2, "exactly the two valid pairs should match");
        assert_eq!(candidates[0].tlb_slot, 0);
        assert_eq!(candidates[0].vaddr, 0x0040_0000);
        assert_eq!(candidates[0].rom_start, 0x0012_0000);
        assert_eq!(candidates[0].rom_end, 0x0012_4000);
        assert_eq!(candidates[1].tlb_slot, 1);
        assert_eq!(candidates[1].vaddr, 0x0060_0000);
        assert_eq!(candidates[1].rom_start, 0x0012_8000);
        assert_eq!(candidates[1].rom_end, 0x0012_c000);
    }

    #[test]
    fn worker_layout_and_submitter_derivation_handles_both_queue_styles_and_rejects_write_or_mismatch()
    {
        let va_start = 0x0020_0400u32;
        let mut bytes = vec![0u8; 0x1000];
        let mut place = |va: u32, words: &[u32]| {
            let mut off = (va - va_start) as usize;
            for &word in words {
                bytes[off..off + 4].copy_from_slice(&word.to_be_bytes());
                off += 4;
            }
        };

        let entry_va = 0x0020_0400u32;
        let recv_va = 0x0020_0480u32;
        let send_va = 0x0020_0490u32;
        let alloc_va = 0x0020_04a0u32;
        let raw_va = 0x0020_04b0u32;
        let worker_param_va = 0x0020_0500u32;
        let worker_global_va = 0x0020_0580u32;
        let sub_chunked_va = 0x0020_0600u32;
        let sub_param_va = 0x0020_0700u32;
        let wrap_read_va = 0x0020_0780u32;
        let wrap_write_va = 0x0020_0800u32;
        let sub_wrong_queue_va = 0x0020_0880u32;

        // Stub targets so CFG marks all functions ProvenCode.
        place(
            entry_va,
            &[
                addiu(SP, SP, -32),
                sw(RA, SP, 28),
                jal(worker_param_va),
                NOP,
                jal(worker_global_va),
                NOP,
                jal(sub_chunked_va),
                NOP,
                jal(wrap_read_va),
                NOP,
                jal(wrap_write_va),
                NOP,
                jal(sub_wrong_queue_va),
                NOP,
                lw(RA, SP, 28),
                jr(RA),
                addiu(SP, SP, 32),
            ],
        );
        place(recv_va, &[jr(RA), NOP]);
        place(send_va, &[jr(RA), NOP]);
        place(alloc_va, &[jr(RA), NOP]);
        place(raw_va, &[jr(RA), NOP]);

        // Worker 1: ParamOffset(560), fixed OS_READ (a0=0), dev=0, dram=4, size=8.
        place(
            worker_param_va,
            &[
                addiu(SP, SP, -96),
                sw(RA, SP, 88),
                addu(S2, A0, ZERO),
                addiu(S1, S2, 560),
                addu(A0, S1, ZERO),
                addiu(A1, SP, 64),
                jal(recv_va),
                addiu(A2, ZERO, 1),
                lw(V0, SP, 64),
                lw(A1, V0, 0),
                lw(A2, V0, 4),
                lw(A3, V0, 8),
                jal(raw_va),
                addu(A0, ZERO, ZERO),
                lw(RA, SP, 88),
                jr(RA),
                addiu(SP, SP, 96),
            ],
        );

        // Worker 2: Global(0x8005_f0c8), dir=0, dev=12, dram=8, size=4.
        place(
            worker_global_va,
            &[
                addiu(SP, SP, -32),
                sw(RA, SP, 28),
                lui(S0, 0x8006),
                addiu(S0, S0, -3508),
                addiu(S0, S0, -388), // 0x8005_f0c8
                addu(A0, S0, ZERO),
                addiu(A1, SP, 16),
                jal(recv_va),
                addiu(A2, ZERO, 1),
                lw(V0, SP, 16),
                lw(A0, V0, 0),
                lw(A1, V0, 12),
                lw(A2, V0, 8),
                lw(A3, V0, 4),
                jal(raw_va),
                NOP,
                lw(RA, SP, 28),
                jr(RA),
                addiu(SP, SP, 32),
            ],
        );

        // Submitter 1: chunked queue submitter to ParamOffset(560).
        place(
            sub_chunked_va,
            &[
                addiu(SP, SP, -80),
                sw(RA, SP, 76),
                addu(S3, A0, ZERO),
                addu(S5, A1, ZERO),
                addu(S4, A2, ZERO),
                addu(S6, A3, ZERO),
                addu(S0, S4, ZERO),
                jal(alloc_va),
                addu(A0, S3, ZERO),
                addu(A1, V0, ZERO),
                addiu(S1, ZERO, 8192),
                subu(V0, S4, S0),
                addu(V1, S5, V0),
                addu(V0, S6, V0),
                sw(V0, A1, 4),
                sltiu(V0, S0, 0x2001),
                beq(V0, ZERO, 2),
                sw(V1, A1, 0),
                addu(S1, S0, ZERO),
                addiu(A0, S3, 560),
                sw(S1, A1, 8),
                jal(send_va),
                addiu(A2, ZERO, 1),
                lw(RA, SP, 76),
                jr(RA),
                addiu(SP, SP, 80),
            ],
        );

        // Parameterized submitter for Global(0x8005_f0c8) taking dir=a2, dev=a3, dram=16(sp), size=20(sp).
        place(
            sub_param_va,
            &[
                addiu(SP, SP, -24),
                addu(T0, A0, ZERO),
                lw(V1, SP, 40),
                lw(A0, SP, 44),
                sw(RA, SP, 16),
                sw(A2, T0, 0),
                sw(A3, T0, 12),
                sw(V1, T0, 8),
                sw(A0, T0, 4),
                lui(A0, 0x8006),
                addiu(A0, A0, -3896),
                addu(A1, T0, ZERO),
                jal(send_va),
                addu(A2, ZERO, ZERO),
                lw(RA, SP, 16),
                jr(RA),
                addiu(SP, SP, 24),
            ],
        );

        // 1-level OS_READ wrapper around sub_param_va (a0=dev, a1=dram, a2=size).
        place(
            wrap_read_va,
            &[
                addiu(SP, SP, -64),
                sw(RA, SP, 60),
                addu(S0, A0, ZERO),
                addu(S1, A1, ZERO),
                addu(S2, A2, ZERO),
                addiu(A0, SP, 32),
                addu(A1, ZERO, ZERO),
                addu(A2, A1, ZERO),
                addu(A3, S0, ZERO),
                sw(S1, SP, 16),
                sw(S2, SP, 20),
                jal(sub_param_va),
                NOP,
                lw(RA, SP, 60),
                jr(RA),
                addiu(SP, SP, 64),
            ],
        );

        // Negative: 1-level OS_WRITE wrapper (dir=1) must NOT be verified!
        place(
            wrap_write_va,
            &[
                addiu(SP, SP, -64),
                sw(RA, SP, 60),
                addu(S0, A0, ZERO),
                addu(S1, A1, ZERO),
                addu(S2, A2, ZERO),
                addiu(A0, SP, 32),
                addu(A1, ZERO, ZERO),
                addiu(A2, ZERO, 1), // OS_WRITE!
                addu(A3, S0, ZERO),
                sw(S1, SP, 16),
                sw(S2, SP, 20),
                jal(sub_param_va),
                NOP,
                lw(RA, SP, 60),
                jr(RA),
                addiu(SP, SP, 64),
            ],
        );

        // Negative: wrong queue offset (576 != 560) must NOT be verified!
        place(
            sub_wrong_queue_va,
            &[
                addiu(SP, SP, -80),
                sw(RA, SP, 76),
                addu(S3, A0, ZERO),
                addu(S5, A1, ZERO),
                addu(S4, A2, ZERO),
                addu(S6, A3, ZERO),
                jal(alloc_va),
                addu(A0, S3, ZERO),
                addu(A1, V0, ZERO),
                sw(S5, A1, 0),
                sw(S6, A1, 4),
                sw(S4, A1, 8),
                addiu(A0, S3, 576), // mismatched queue!
                jal(send_va),
                addiu(A2, ZERO, 1),
                lw(RA, SP, 76),
                jr(RA),
                addiu(SP, SP, 80),
            ],
        );

        let closure = build_cfg_value_set_closed("test_alias", &bytes, va_start, &[entry_va]);
        let pi_raw_fns = BTreeSet::from([raw_va]);
        let layouts =
            derive_pi_dma_worker_layouts(&closure.cfg, &bytes, va_start, &pi_raw_fns, recv_va);
        assert_eq!(layouts.len(), 2);
        assert!(layouts.contains(&WorkerLayout {
            queue: QueueId::ParamOffset(560),
            dev_off: 0,
            dram_off: 4,
            size_off: 8,
            dir_off: None,
        }));
        assert!(layouts.contains(&WorkerLayout {
            queue: QueueId::Global(0x8005_f0c8),
            dev_off: 12,
            dram_off: 8,
            size_off: 4,
            dir_off: Some(0),
        }));

        let submitters = derive_verified_dma_submitters(
            &closure.cfg,
            &bytes,
            va_start,
            va_start + bytes.len() as u32,
            &layouts,
        );
        assert_eq!(submitters.len(), 2, "only the two OS_READ matching submitters");
        assert!(submitters.contains(&VerifiedDmaSubmitter {
            entry_va: sub_chunked_va,
            dev_reg: 5,
            dram_reg: 7,
            size_reg: 6,
        }));
        assert!(submitters.contains(&VerifiedDmaSubmitter {
            entry_va: wrap_read_va,
            dev_reg: 4,
            dram_reg: 5,
            size_reg: 6,
        }));
        let _ = (T1, bne);
    }
}

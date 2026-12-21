//! Mechanical recovery of a boot-installed TLB execution view (`KUSEG`/`KSEG2`)
//! backed byte-for-byte by unmodified bytes of the proven IPL3 `boot` bank.
//!
//! Every admitted alias bank must clear all seven fail-closed soundness gates:
//! 1. `bank:boot` is `Proven` in `db` with a direct-mapped physical `RomMapping`
//!    and a proven hardware entry point inside `[boot_va_start, boot_va_end)`.
//! 2. Deterministic bounded evaluation from the proven boot entry point (with
//!    symbolic `Unknown` initial registers and no path merging or widening)
//!    reaches a concrete 4-byte-aligned indirect transfer (`jr` or `jalr`) into
//!    `KUSEG` (`0x0000_1000..0x8000_0000`) or `KSEG2` (`0xc000_0000..=u32::MAX`)
//!    without executing unknown branches, unsupported instructions, `tlbwr`,
//!    unaligned/MMIO accesses, or writes to executed instruction words.
//! 3. All 32 VR4300 TLB entries (`0..32`) are explicitly written via `tlbwi`
//!    before the transfer. Each entry is either:
//!    - a parked invalid KSEG0/KSEG1 entry (`0x8000_0000 <= EntryHi < 0xc000_0000`,
//!      `EntryLo0.V == 0`, `EntryLo1.V == 0`), which cannot match any `KUSEG` or
//!      `KSEG2` virtual address under any valid VR4300 `PageMask` or `ASID`
//!      (VR4300 User's Manual §6.3–6.4: `PageMask` masks at most bits `[24:13]`,
//!      leaving bits `[31:25]` unconditionally compared), or
//!    - an active entry with concrete `PageMask` in the 7 VR4300 page masks
//!      (zero reserved bits), concrete `EntryHi`, `EntryLo0`, and `EntryLo1`.
//! 4. Runtime-delegated address translation via
//!    [`fn64_cpu_runtime::runtime::RecompContext::translate_instruction_address_diagnostic_v1`]
//!    maps `target_va` uniquely to `target_physical` without faults, unsupported
//!    page masks, or competing TLB matches. When transfer-time `EntryHi` is
//!    `Unknown`, every non-parked entry must have Global (`G = 1` on both
//!    `EntryLo0` and `EntryLo1`) and translation invariance is verified across
//!    all 256 ASIDs (`0..=255`).
//! 5. Backing immutability: `target_physical` lies inside the proven `boot`
//!    physical span and the admitted alias is clipped to the maximal contiguous
//!    sub-interval of `boot` physical backing containing `target_physical` that
//!    is strictly disjoint from every physical byte written during the boot
//!    prefix (such as BSS zeroing or stack stores) and preserves exact
//!    VA-to-physical translation under the runtime translator.
//! 6. Executable corroboration: `boot`'s own authority CFG
//!    (`resolve::build_cfg_value_set_closed`) contains `transfer_pc` as
//!    `ProvenCode` terminating in `BlockTerminator::ResolvedIndirect` whose
//!    exhaustive targets include `target_va` with matching `via_call`.
//! 7. Clean decode: `resolve::build_cfg_value_set_closed` over the admitted
//!    alias bytes starting at `target_va` produces at least one proven basic
//!    block starting at `target_va` with no `InvalidInstruction`,
//!    `MissingDelaySlot`, `RanOffEnd`, `SelfReferentialBranch`, prohibited
//!    delay-slot instruction, `rejected_transfer_targets`, or
//!    `unsupported_delay_entries`.

use super::BOOT_BANK;
use crate::cfg::{BlockTerminator, Cfg, WordClass};
use crate::facts::{BankAddr, Fact, FactDb, ProofState, RomAddressSpace};
use crate::hardware_address::direct_mapped_physical_span;
use crate::resolve::build_cfg_value_set_closed;
use crate::rom::NormalizedRom;
use crate::snapshot::derive_boot_authority_roots;
use fn64_cpu_runtime::decoder::{decode, Instruction, Reg};
use fn64_cpu_runtime::runtime::RecompContext;
use std::collections::{BTreeMap, BTreeSet};

mod secondary;

const RDRAM_WINDOW_BYTES: u32 = 0x0080_0000;
const MIN_KUSEG_VA: u32 = 0x0000_1000;
const KSEG0_START: u32 = 0x8000_0000;
const KSEG2_START: u32 = 0xc000_0000;
const PAGE_MASK_BITS: u32 = 0x01ff_e000;
const ENTRY_LO_GLOBAL: u32 = 1 << 0;
const ENTRY_LO_VALID: u32 = 1 << 1;
const MIN_TLB_PAGE_BYTES: u32 = 0x1000;
const SUPPORTED_PAGE_MASKS: [u32; 7] = [
    0,
    0x0000_6000,
    0x0001_e000,
    0x0007_e000,
    0x001f_e000,
    0x007f_e000,
    0x01ff_e000,
];

/// Bounded deterministic step limit for the boot prefix (covers up to ~1 MiB
/// word-wise BSS clearing loops plus TLB initialization and leaf helpers).
const MAX_BOOT_PREFIX_STEPS: usize = 4_000_000;
const MAX_CALL_DEPTH: usize = 8;
const MAX_TRACKED_NONZERO_WORDS: usize = 4_096;

/// Summary returned by [`scan_boot_tlb_alias_banks`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BootTlbAliasReport {
    pub transfers_examined: usize,
    pub admitted_banks: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SymVal {
    Concrete(u32),
    Unknown,
}

impl SymVal {
    fn concrete(self) -> Option<u32> {
        match self {
            Self::Concrete(v) => Some(v),
            Self::Unknown => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RecordedTlbSlot {
    page_mask: SymVal,
    entry_hi: SymVal,
    entry_lo0: SymVal,
    entry_lo1: SymVal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ValidatedTlbSlot {
    /// Parked in KSEG0/KSEG1 with both `V` bits clear; mathematically disjoint
    /// from all `KUSEG`/`KSEG2` addresses under every valid VR4300 `PageMask`
    /// and every ASID.
    ParkedInvalid {
        entry_hi: u32,
        entry_lo0: u32,
        entry_lo1: u32,
    },
    /// Active mapping slot with concrete, supported `PageMask`.
    Active {
        page_mask: u32,
        entry_hi: u32,
        entry_lo0: u32,
        entry_lo1: u32,
    },
}

impl ValidatedTlbSlot {
    fn from_recorded(slot: RecordedTlbSlot) -> Option<Self> {
        let entry_hi = slot.entry_hi.concrete()?;
        let entry_lo0 = slot.entry_lo0.concrete()?;
        let entry_lo1 = slot.entry_lo1.concrete()?;
        let is_kseg0_or_kseg1 = (KSEG0_START..KSEG2_START).contains(&entry_hi);
        let both_invalid = (entry_lo0 & ENTRY_LO_VALID == 0) && (entry_lo1 & ENTRY_LO_VALID == 0);
        if is_kseg0_or_kseg1 && both_invalid {
            return Some(Self::ParkedInvalid {
                entry_hi,
                entry_lo0,
                entry_lo1,
            });
        }
        let page_mask = slot.page_mask.concrete()?;
        if (page_mask & !PAGE_MASK_BITS) != 0 || !SUPPORTED_PAGE_MASKS.contains(&page_mask) {
            return None;
        }
        Some(Self::Active {
            page_mask,
            entry_hi,
            entry_lo0,
            entry_lo1,
        })
    }

    fn is_global_if_active(self) -> bool {
        match self {
            Self::ParkedInvalid { .. } => true,
            Self::Active {
                entry_lo0,
                entry_lo1,
                ..
            } => (entry_lo0 & ENTRY_LO_GLOBAL != 0) && (entry_lo1 & ENTRY_LO_GLOBAL != 0),
        }
    }
}

/// Sorted, coalesced half-open physical byte spans `[start, end)`.
#[derive(Debug, Default, Clone)]
struct SpanSet {
    spans: Vec<(u32, u32)>,
}

impl SpanSet {
    fn insert(&mut self, start: u32, end: u32) {
        if start >= end {
            return;
        }
        // Fast path for monotonically increasing or decreasing contiguous loops
        // (e.g. BSS word-zeroing).
        if let Some(last) = self.spans.last_mut() {
            if start >= last.0 && start <= last.1 {
                if end > last.1 {
                    last.1 = end;
                }
                return;
            }
            if end == last.0 {
                last.0 = start;
                return;
            }
            if start > last.1 {
                self.spans.push((start, end));
                return;
            }
        } else {
            self.spans.push((start, end));
            return;
        }
        let pos = self.spans.partition_point(|&(s, _)| s < start);
        self.spans.insert(pos, (start, end));
        self.coalesce_from(pos.saturating_sub(1));
    }

    fn coalesce_from(&mut self, mut idx: usize) {
        while idx + 1 < self.spans.len() {
            if self.spans[idx].1 >= self.spans[idx + 1].0 {
                self.spans[idx].1 = self.spans[idx].1.max(self.spans[idx + 1].1);
                self.spans.remove(idx + 1);
            } else {
                idx += 1;
            }
        }
    }

    fn remove(&mut self, start: u32, end: u32) {
        if start >= end || self.spans.is_empty() {
            return;
        }
        let mut idx = self
            .spans
            .partition_point(|&(_, e)| e <= start);
        while idx < self.spans.len() && self.spans[idx].0 < end {
            let (s, e) = self.spans[idx];
            if s < start && e > end {
                self.spans[idx] = (s, start);
                self.spans.insert(idx + 1, (end, e));
                break;
            } else if s < start {
                self.spans[idx].1 = start;
                idx += 1;
            } else if e > end {
                self.spans[idx].0 = end;
                break;
            } else {
                self.spans.remove(idx);
            }
        }
    }

    fn contains_span(&self, start: u32, end: u32) -> bool {
        if start >= end {
            return false;
        }
        let idx = self.spans.partition_point(|&(s, _)| s <= start);
        idx > 0 && self.spans[idx - 1].1 >= end
    }

    fn overlaps(&self, start: u32, end: u32) -> bool {
        if start >= end {
            return false;
        }
        let idx = self.spans.partition_point(|&(_, e)| e <= start);
        idx < self.spans.len() && self.spans[idx].0 < end
    }

    /// Return the maximal sub-interval of `[outer_start, outer_end)` containing
    /// `point` (aligned to 4-byte words) that does not overlap any span in
    /// `self`. Returns `None` if `point` itself is outside or overlapped.
    fn maximal_unwritten_subspan(
        &self,
        outer_start: u32,
        outer_end: u32,
        point: u32,
    ) -> Option<(u32, u32)> {
        if !(outer_start <= point && point < outer_end) || self.overlaps(point, point.checked_add(4)?) {
            return None;
        }
        let mut lo = outer_start;
        let mut hi = outer_end;
        for &(ws, we) in &self.spans {
            if we <= point {
                lo = lo.max(we);
            } else if ws >= point + 4 {
                hi = hi.min(ws);
                break;
            } else {
                return None;
            }
        }
        let lo_aligned = (lo.checked_add(3)?) & !3;
        let hi_aligned = hi & !3;
        (lo_aligned <= point && point.checked_add(4)? <= hi_aligned).then_some((lo_aligned, hi_aligned))
    }
}

struct BootPrefixTransfer {
    transfer_pc: u32,
    target_va: u32,
    via_call: bool,
    tlb_slots: [Option<RecordedTlbSlot>; 32],
    entry_hi_at_transfer: SymVal,
    written_physical_spans: SpanSet,
}

struct BootPrefixEvaluator<'a> {
    boot_bytes: &'a [u8],
    boot_va_start: u32,
    boot_va_end: u32,
    boot_phys_start: u32,
    boot_phys_end: u32,
    gpr: [SymVal; 32],
    cop0_index: SymVal,
    cop0_entry_lo0: SymVal,
    cop0_entry_lo1: SymVal,
    cop0_page_mask: SymVal,
    cop0_wired: SymVal,
    cop0_entry_hi: SymVal,
    tlb_slots: [Option<RecordedTlbSlot>; 32],
    written_words: BTreeMap<u32, SymVal>,
    zeroed_spans: SpanSet,
    written_physical_spans: SpanSet,
    executed_physical_pcs: BTreeSet<u32>,
    call_depth: usize,
    steps: usize,
}

impl<'a> BootPrefixEvaluator<'a> {
    fn new(
        boot_bytes: &'a [u8],
        boot_va_start: u32,
        boot_va_end: u32,
        boot_phys_start: u32,
        boot_phys_end: u32,
    ) -> Self {
        let mut gpr = [SymVal::Unknown; 32];
        gpr[0] = SymVal::Concrete(0);
        Self {
            boot_bytes,
            boot_va_start,
            boot_va_end,
            boot_phys_start,
            boot_phys_end,
            gpr,
            cop0_index: SymVal::Unknown,
            cop0_entry_lo0: SymVal::Unknown,
            cop0_entry_lo1: SymVal::Unknown,
            cop0_page_mask: SymVal::Unknown,
            cop0_wired: SymVal::Unknown,
            cop0_entry_hi: SymVal::Unknown,
            tlb_slots: [None; 32],
            written_words: BTreeMap::new(),
            zeroed_spans: SpanSet::default(),
            written_physical_spans: SpanSet::default(),
            executed_physical_pcs: BTreeSet::new(),
            call_depth: 0,
            steps: 0,
        }
    }

    fn read_gpr(&self, reg: Reg) -> SymVal {
        let idx = reg as usize;
        if idx == 0 {
            SymVal::Concrete(0)
        } else {
            self.gpr[idx]
        }
    }

    fn write_gpr(&mut self, reg: Reg, val: SymVal) {
        let idx = reg as usize;
        if idx != 0 {
            self.gpr[idx] = val;
        }
    }

    fn fetch_boot_word(&mut self, pc: u32) -> Option<u32> {
        if !pc.is_multiple_of(4) || !(self.boot_va_start <= pc && pc < self.boot_va_end) {
            return None;
        }
        let offset = pc - self.boot_va_start;
        let phys = self.boot_phys_start.checked_add(offset)?;
        if self.written_physical_spans.overlaps(phys, phys.checked_add(4)?) {
            return None;
        }
        self.executed_physical_pcs.insert(phys);
        let slice = self.boot_bytes.get(offset as usize..offset as usize + 4)?;
        Some(u32::from_be_bytes(slice.try_into().ok()?))
    }

    fn read_mem_word(&self, addr: u32) -> Option<SymVal> {
        if !addr.is_multiple_of(4) {
            return None;
        }
        let phys = direct_mapped_physical_span(addr, addr.checked_add(4)?)?;
        if phys.end > RDRAM_WINDOW_BYTES {
            return None;
        }
        if let Some(&val) = self.written_words.get(&phys.start) {
            return Some(val);
        }
        if self.zeroed_spans.contains_span(phys.start, phys.end) {
            return Some(SymVal::Concrete(0));
        }
        if phys.start >= self.boot_phys_start
            && phys.end <= self.boot_phys_end
            && !self.written_physical_spans.overlaps(phys.start, phys.end)
        {
            let offset = (phys.start - self.boot_phys_start) as usize;
            let slice = self.boot_bytes.get(offset..offset + 4)?;
            return Some(SymVal::Concrete(u32::from_be_bytes(slice.try_into().ok()?)));
        }
        Some(SymVal::Unknown)
    }

    fn write_mem_word(&mut self, addr: u32, val: SymVal) -> Option<()> {
        if !addr.is_multiple_of(4) {
            return None;
        }
        let phys = direct_mapped_physical_span(addr, addr.checked_add(4)?)?;
        if phys.end > RDRAM_WINDOW_BYTES {
            return None;
        }
        if self.executed_physical_pcs.contains(&phys.start) {
            return None;
        }
        self.written_physical_spans.insert(phys.start, phys.end);
        if val == SymVal::Concrete(0) {
            self.written_words.remove(&phys.start);
            self.zeroed_spans.insert(phys.start, phys.end);
        } else {
            self.zeroed_spans.remove(phys.start, phys.end);
            if !self.written_words.contains_key(&phys.start)
                && self.written_words.len() >= MAX_TRACKED_NONZERO_WORDS
            {
                return None;
            }
            self.written_words.insert(phys.start, val);
        }
        Some(())
    }

    fn execute_non_control(&mut self, inst: Instruction) -> Option<()> {
        match inst {
            Instruction::Nop | Instruction::Sync | Instruction::Cache { .. } => Some(()),
            Instruction::Lui { rt, imm } => {
                self.write_gpr(rt, SymVal::Concrete(u32::from(imm) << 16));
                Some(())
            }
            Instruction::Addiu { rt, rs, imm } => {
                let val = self
                    .read_gpr(rs)
                    .concrete()
                    .map(|v| v.wrapping_add(i32::from(imm) as u32))
                    .map_or(SymVal::Unknown, SymVal::Concrete);
                self.write_gpr(rt, val);
                Some(())
            }
            Instruction::Addi { rt, rs, imm } => {
                let rs_val = self.read_gpr(rs).concrete()?;
                let sum = (rs_val as i32).checked_add(i32::from(imm))?;
                self.write_gpr(rt, SymVal::Concrete(sum as u32));
                Some(())
            }
            Instruction::Ori { rt, rs, imm } => {
                let val = self
                    .read_gpr(rs)
                    .concrete()
                    .map(|v| v | u32::from(imm))
                    .map_or(SymVal::Unknown, SymVal::Concrete);
                self.write_gpr(rt, val);
                Some(())
            }
            Instruction::Andi { rt, rs, imm } => {
                let val = self
                    .read_gpr(rs)
                    .concrete()
                    .map(|v| v & u32::from(imm))
                    .map_or(SymVal::Unknown, SymVal::Concrete);
                self.write_gpr(rt, val);
                Some(())
            }
            Instruction::Xori { rt, rs, imm } => {
                let val = self
                    .read_gpr(rs)
                    .concrete()
                    .map(|v| v ^ u32::from(imm))
                    .map_or(SymVal::Unknown, SymVal::Concrete);
                self.write_gpr(rt, val);
                Some(())
            }
            Instruction::Slti { rt, rs, imm } => {
                let val = self
                    .read_gpr(rs)
                    .concrete()
                    .map(|v| u32::from((v as i32) < i32::from(imm)))
                    .map_or(SymVal::Unknown, SymVal::Concrete);
                self.write_gpr(rt, val);
                Some(())
            }
            Instruction::Sltiu { rt, rs, imm } => {
                let val = self
                    .read_gpr(rs)
                    .concrete()
                    .map(|v| u32::from(v < (i32::from(imm) as u32)))
                    .map_or(SymVal::Unknown, SymVal::Concrete);
                self.write_gpr(rt, val);
                Some(())
            }
            Instruction::Addu { rd, rs, rt } => {
                let val = match (self.read_gpr(rs), self.read_gpr(rt)) {
                    (SymVal::Concrete(a), SymVal::Concrete(b)) => SymVal::Concrete(a.wrapping_add(b)),
                    _ => SymVal::Unknown,
                };
                self.write_gpr(rd, val);
                Some(())
            }
            Instruction::Add { rd, rs, rt } => {
                let a = self.read_gpr(rs).concrete()?;
                let b = self.read_gpr(rt).concrete()?;
                let sum = (a as i32).checked_add(b as i32)?;
                self.write_gpr(rd, SymVal::Concrete(sum as u32));
                Some(())
            }
            Instruction::Subu { rd, rs, rt } => {
                let val = match (self.read_gpr(rs), self.read_gpr(rt)) {
                    (SymVal::Concrete(a), SymVal::Concrete(b)) => SymVal::Concrete(a.wrapping_sub(b)),
                    _ => SymVal::Unknown,
                };
                self.write_gpr(rd, val);
                Some(())
            }
            Instruction::Sub { rd, rs, rt } => {
                let a = self.read_gpr(rs).concrete()?;
                let b = self.read_gpr(rt).concrete()?;
                let diff = (a as i32).checked_sub(b as i32)?;
                self.write_gpr(rd, SymVal::Concrete(diff as u32));
                Some(())
            }
            Instruction::And { rd, rs, rt } => {
                let val = match (self.read_gpr(rs), self.read_gpr(rt)) {
                    (SymVal::Concrete(0), _) | (_, SymVal::Concrete(0)) => SymVal::Concrete(0),
                    (SymVal::Concrete(a), SymVal::Concrete(b)) => SymVal::Concrete(a & b),
                    _ => SymVal::Unknown,
                };
                self.write_gpr(rd, val);
                Some(())
            }
            Instruction::Or { rd, rs, rt } => {
                let val = match (self.read_gpr(rs), self.read_gpr(rt)) {
                    (SymVal::Concrete(a), SymVal::Concrete(b)) => SymVal::Concrete(a | b),
                    (SymVal::Concrete(0), other) | (other, SymVal::Concrete(0)) => other,
                    _ => SymVal::Unknown,
                };
                self.write_gpr(rd, val);
                Some(())
            }
            Instruction::Xor { rd, rs, rt } => {
                let val = match (self.read_gpr(rs), self.read_gpr(rt)) {
                    (SymVal::Concrete(a), SymVal::Concrete(b)) => SymVal::Concrete(a ^ b),
                    _ => SymVal::Unknown,
                };
                self.write_gpr(rd, val);
                Some(())
            }
            Instruction::Nor { rd, rs, rt } => {
                let val = match (self.read_gpr(rs), self.read_gpr(rt)) {
                    (SymVal::Concrete(a), SymVal::Concrete(b)) => SymVal::Concrete(!(a | b)),
                    _ => SymVal::Unknown,
                };
                self.write_gpr(rd, val);
                Some(())
            }
            Instruction::Slt { rd, rs, rt } => {
                let val = match (self.read_gpr(rs), self.read_gpr(rt)) {
                    (SymVal::Concrete(a), SymVal::Concrete(b)) => {
                        SymVal::Concrete(u32::from((a as i32) < (b as i32)))
                    }
                    _ => SymVal::Unknown,
                };
                self.write_gpr(rd, val);
                Some(())
            }
            Instruction::Sltu { rd, rs, rt } => {
                let val = match (self.read_gpr(rs), self.read_gpr(rt)) {
                    (SymVal::Concrete(a), SymVal::Concrete(b)) => SymVal::Concrete(u32::from(a < b)),
                    _ => SymVal::Unknown,
                };
                self.write_gpr(rd, val);
                Some(())
            }
            Instruction::Sll { rd, rt, sa } => {
                let val = self
                    .read_gpr(rt)
                    .concrete()
                    .map(|v| v.wrapping_shl(u32::from(sa & 31)))
                    .map_or(SymVal::Unknown, SymVal::Concrete);
                self.write_gpr(rd, val);
                Some(())
            }
            Instruction::Srl { rd, rt, sa } => {
                let val = self
                    .read_gpr(rt)
                    .concrete()
                    .map(|v| v.wrapping_shr(u32::from(sa & 31)))
                    .map_or(SymVal::Unknown, SymVal::Concrete);
                self.write_gpr(rd, val);
                Some(())
            }
            Instruction::Sra { rd, rt, sa } => {
                let val = self
                    .read_gpr(rt)
                    .concrete()
                    .map(|v| ((v as i32).wrapping_shr(u32::from(sa & 31))) as u32)
                    .map_or(SymVal::Unknown, SymVal::Concrete);
                self.write_gpr(rd, val);
                Some(())
            }
            Instruction::Sllv { rd, rt, rs } => {
                let val = match (self.read_gpr(rt), self.read_gpr(rs)) {
                    (SymVal::Concrete(v), SymVal::Concrete(s)) => {
                        SymVal::Concrete(v.wrapping_shl(s & 31))
                    }
                    _ => SymVal::Unknown,
                };
                self.write_gpr(rd, val);
                Some(())
            }
            Instruction::Srlv { rd, rt, rs } => {
                let val = match (self.read_gpr(rt), self.read_gpr(rs)) {
                    (SymVal::Concrete(v), SymVal::Concrete(s)) => {
                        SymVal::Concrete(v.wrapping_shr(s & 31))
                    }
                    _ => SymVal::Unknown,
                };
                self.write_gpr(rd, val);
                Some(())
            }
            Instruction::Srav { rd, rt, rs } => {
                let val = match (self.read_gpr(rt), self.read_gpr(rs)) {
                    (SymVal::Concrete(v), SymVal::Concrete(s)) => {
                        SymVal::Concrete(((v as i32).wrapping_shr(s & 31)) as u32)
                    }
                    _ => SymVal::Unknown,
                };
                self.write_gpr(rd, val);
                Some(())
            }
            Instruction::Lw { rt, base, off } => {
                let base_addr = self.read_gpr(base).concrete()?;
                let addr = base_addr.wrapping_add(i32::from(off) as u32);
                let val = self.read_mem_word(addr)?;
                self.write_gpr(rt, val);
                Some(())
            }
            Instruction::Sw { rt, base, off } => {
                let base_addr = self.read_gpr(base).concrete()?;
                let addr = base_addr.wrapping_add(i32::from(off) as u32);
                let val = self.read_gpr(rt);
                self.write_mem_word(addr, val)
            }
            Instruction::Mfc0 { rt, cop0d } => {
                let val = match cop0d {
                    0 => self.cop0_index,
                    2 => self.cop0_entry_lo0,
                    3 => self.cop0_entry_lo1,
                    5 => self.cop0_page_mask,
                    6 => self.cop0_wired,
                    10 => self.cop0_entry_hi,
                    _ => return None,
                };
                self.write_gpr(rt, val);
                Some(())
            }
            Instruction::Mtc0 { rt, cop0d } => {
                let val = self.read_gpr(rt);
                match cop0d {
                    0 => self.cop0_index = val,
                    2 => self.cop0_entry_lo0 = val,
                    3 => self.cop0_entry_lo1 = val,
                    5 => self.cop0_page_mask = val,
                    6 => self.cop0_wired = val,
                    10 => self.cop0_entry_hi = val,
                    _ => return None,
                }
                Some(())
            }
            Instruction::Tlbwi => {
                let idx = self.cop0_index.concrete()?;
                if idx >= 32 {
                    return None;
                }
                self.tlb_slots[idx as usize] = Some(RecordedTlbSlot {
                    page_mask: self.cop0_page_mask,
                    entry_hi: self.cop0_entry_hi,
                    entry_lo0: self.cop0_entry_lo0,
                    entry_lo1: self.cop0_entry_lo1,
                });
                Some(())
            }
            // Any other instruction (including `Tlbwr`, `Eret`, MMIO/byte stores,
            // traps, FPU, or reserved encodings) fails closed immediately.
            _ => None,
        }
    }

    fn execute_delay_slot(&mut self, delay_pc: u32) -> Option<()> {
        let delay_word = self.fetch_boot_word(delay_pc)?;
        let delay_inst = decode(delay_word);
        if delay_inst.is_prohibited_in_delay_slot() {
            return None;
        }
        self.steps += 1;
        if self.steps > MAX_BOOT_PREFIX_STEPS {
            return None;
        }
        self.execute_non_control(delay_inst)
    }

    pub(super) fn seed_for_leaf_probe(
        &mut self,
        args: [u32; 4],
        sp: u32,
        ra: u32,
        stack_words: &[(i16, u32)],
    ) -> Option<()> {
        for (idx, &val) in args.iter().enumerate() {
            self.gpr[4 + idx] = SymVal::Concrete(val);
        }
        self.gpr[29] = SymVal::Concrete(sp);
        self.gpr[31] = SymVal::Concrete(ra);
        for &(off, val) in stack_words {
            let addr = sp.wrapping_add(i32::from(off) as u32);
            self.write_mem_word(addr, SymVal::Concrete(val))?;
        }
        Some(())
    }

    pub(super) fn cop0_entry_hi_value(&self) -> SymVal {
        self.cop0_entry_hi
    }

    pub(super) fn tlb_slot(&self, idx: usize) -> Option<RecordedTlbSlot> {
        self.tlb_slots.get(idx).copied().flatten()
    }

    pub(super) fn run_leaf_until_return(
        &mut self,
        entry_pc: u32,
        sentinel_ra: u32,
        max_steps: usize,
    ) -> Option<()> {
        let mut pc = entry_pc;
        let limit = self.steps.saturating_add(max_steps);
        while self.steps < limit {
            let word = self.fetch_boot_word(pc)?;
            let inst = decode(word);
            self.steps += 1;
            match inst {
                Instruction::Beq { rs, rt, off } => {
                    let taken = self.read_gpr(rs).concrete()? == self.read_gpr(rt).concrete()?;
                    let target = branch_target(pc, off)?;
                    self.execute_delay_slot(pc.checked_add(4)?)?;
                    pc = if taken { target } else { pc.checked_add(8)? };
                }
                Instruction::Bne { rs, rt, off } => {
                    let taken = self.read_gpr(rs).concrete()? != self.read_gpr(rt).concrete()?;
                    let target = branch_target(pc, off)?;
                    self.execute_delay_slot(pc.checked_add(4)?)?;
                    pc = if taken { target } else { pc.checked_add(8)? };
                }
                Instruction::Blez { rs, off } => {
                    let taken = (self.read_gpr(rs).concrete()? as i32) <= 0;
                    let target = branch_target(pc, off)?;
                    self.execute_delay_slot(pc.checked_add(4)?)?;
                    pc = if taken { target } else { pc.checked_add(8)? };
                }
                Instruction::Bgtz { rs, off } => {
                    let taken = (self.read_gpr(rs).concrete()? as i32) > 0;
                    let target = branch_target(pc, off)?;
                    self.execute_delay_slot(pc.checked_add(4)?)?;
                    pc = if taken { target } else { pc.checked_add(8)? };
                }
                Instruction::Bltz { rs, off } => {
                    let taken = (self.read_gpr(rs).concrete()? as i32) < 0;
                    let target = branch_target(pc, off)?;
                    self.execute_delay_slot(pc.checked_add(4)?)?;
                    pc = if taken { target } else { pc.checked_add(8)? };
                }
                Instruction::Bgez { rs, off } => {
                    let taken = (self.read_gpr(rs).concrete()? as i32) >= 0;
                    let target = branch_target(pc, off)?;
                    self.execute_delay_slot(pc.checked_add(4)?)?;
                    pc = if taken { target } else { pc.checked_add(8)? };
                }
                Instruction::J { target } => {
                    let dest = jump_target(pc, target);
                    self.execute_delay_slot(pc.checked_add(4)?)?;
                    pc = dest;
                }
                Instruction::Jr { rs: 31 } => {
                    let target = self.read_gpr(31).concrete()?;
                    if target != sentinel_ra {
                        return None;
                    }
                    self.execute_delay_slot(pc.checked_add(4)?)?;
                    return Some(());
                }
                Instruction::Jal { .. }
                | Instruction::Jr { .. }
                | Instruction::Jalr { .. }
                | Instruction::Beql { .. }
                | Instruction::Bnel { .. }
                | Instruction::Blezl { .. }
                | Instruction::Bgtzl { .. }
                | Instruction::Bltzl { .. }
                | Instruction::Bgezl { .. } => return None,
                other => {
                    self.execute_non_control(other)?;
                    pc = pc.checked_add(4)?;
                }
            }
        }
        None
    }

    fn run(mut self, entry_pc: u32) -> Option<BootPrefixTransfer> {
        let mut pc = entry_pc;
        while self.steps < MAX_BOOT_PREFIX_STEPS {
            let word = self.fetch_boot_word(pc)?;
            let inst = decode(word);
            self.steps += 1;

            match inst {
                Instruction::Beq { rs, rt, off } => {
                    let taken = self.read_gpr(rs).concrete()? == self.read_gpr(rt).concrete()?;
                    let target = branch_target(pc, off)?;
                    self.execute_delay_slot(pc.checked_add(4)?)?;
                    pc = if taken { target } else { pc.checked_add(8)? };
                }
                Instruction::Bne { rs, rt, off } => {
                    let taken = self.read_gpr(rs).concrete()? != self.read_gpr(rt).concrete()?;
                    let target = branch_target(pc, off)?;
                    self.execute_delay_slot(pc.checked_add(4)?)?;
                    pc = if taken { target } else { pc.checked_add(8)? };
                }
                Instruction::Blez { rs, off } => {
                    let taken = (self.read_gpr(rs).concrete()? as i32) <= 0;
                    let target = branch_target(pc, off)?;
                    self.execute_delay_slot(pc.checked_add(4)?)?;
                    pc = if taken { target } else { pc.checked_add(8)? };
                }
                Instruction::Bgtz { rs, off } => {
                    let taken = (self.read_gpr(rs).concrete()? as i32) > 0;
                    let target = branch_target(pc, off)?;
                    self.execute_delay_slot(pc.checked_add(4)?)?;
                    pc = if taken { target } else { pc.checked_add(8)? };
                }
                Instruction::Bltz { rs, off } => {
                    let taken = (self.read_gpr(rs).concrete()? as i32) < 0;
                    let target = branch_target(pc, off)?;
                    self.execute_delay_slot(pc.checked_add(4)?)?;
                    pc = if taken { target } else { pc.checked_add(8)? };
                }
                Instruction::Bgez { rs, off } => {
                    let taken = (self.read_gpr(rs).concrete()? as i32) >= 0;
                    let target = branch_target(pc, off)?;
                    self.execute_delay_slot(pc.checked_add(4)?)?;
                    pc = if taken { target } else { pc.checked_add(8)? };
                }
                Instruction::Beql { rs, rt, off } => {
                    let taken = self.read_gpr(rs).concrete()? == self.read_gpr(rt).concrete()?;
                    if taken {
                        let target = branch_target(pc, off)?;
                        self.execute_delay_slot(pc.checked_add(4)?)?;
                        pc = target;
                    } else {
                        pc = pc.checked_add(8)?;
                    }
                }
                Instruction::Bnel { rs, rt, off } => {
                    let taken = self.read_gpr(rs).concrete()? != self.read_gpr(rt).concrete()?;
                    if taken {
                        let target = branch_target(pc, off)?;
                        self.execute_delay_slot(pc.checked_add(4)?)?;
                        pc = target;
                    } else {
                        pc = pc.checked_add(8)?;
                    }
                }
                Instruction::Blezl { rs, off } => {
                    let taken = (self.read_gpr(rs).concrete()? as i32) <= 0;
                    if taken {
                        let target = branch_target(pc, off)?;
                        self.execute_delay_slot(pc.checked_add(4)?)?;
                        pc = target;
                    } else {
                        pc = pc.checked_add(8)?;
                    }
                }
                Instruction::Bgtzl { rs, off } => {
                    let taken = (self.read_gpr(rs).concrete()? as i32) > 0;
                    if taken {
                        let target = branch_target(pc, off)?;
                        self.execute_delay_slot(pc.checked_add(4)?)?;
                        pc = target;
                    } else {
                        pc = pc.checked_add(8)?;
                    }
                }
                Instruction::Bltzl { rs, off } => {
                    let taken = (self.read_gpr(rs).concrete()? as i32) < 0;
                    if taken {
                        let target = branch_target(pc, off)?;
                        self.execute_delay_slot(pc.checked_add(4)?)?;
                        pc = target;
                    } else {
                        pc = pc.checked_add(8)?;
                    }
                }
                Instruction::Bgezl { rs, off } => {
                    let taken = (self.read_gpr(rs).concrete()? as i32) >= 0;
                    if taken {
                        let target = branch_target(pc, off)?;
                        self.execute_delay_slot(pc.checked_add(4)?)?;
                        pc = target;
                    } else {
                        pc = pc.checked_add(8)?;
                    }
                }
                Instruction::J { target } => {
                    let dest = jump_target(pc, target);
                    self.execute_delay_slot(pc.checked_add(4)?)?;
                    pc = dest;
                }
                Instruction::Jal { target } => {
                    if self.call_depth >= MAX_CALL_DEPTH {
                        return None;
                    }
                    let dest = jump_target(pc, target);
                    let ret = pc.checked_add(8)?;
                    self.write_gpr(31, SymVal::Concrete(ret));
                    self.execute_delay_slot(pc.checked_add(4)?)?;
                    self.call_depth += 1;
                    pc = dest;
                }
                Instruction::Jr { rs } => {
                    let target = self.read_gpr(rs).concrete()?;
                    if !target.is_multiple_of(4) {
                        return None;
                    }
                    self.execute_delay_slot(pc.checked_add(4)?)?;
                    if self.boot_va_start <= target && target < self.boot_va_end {
                        if rs == 31 {
                            self.call_depth = self.call_depth.checked_sub(1)?;
                        }
                        pc = target;
                    } else if is_tlb_mapped_code_va(target) {
                        return Some(BootPrefixTransfer {
                            transfer_pc: pc,
                            target_va: target,
                            via_call: false,
                            tlb_slots: self.tlb_slots,
                            entry_hi_at_transfer: self.cop0_entry_hi,
                            written_physical_spans: self.written_physical_spans,
                        });
                    } else {
                        return None;
                    }
                }
                Instruction::Jalr { rd, rs } => {
                    let target = self.read_gpr(rs).concrete()?;
                    if !target.is_multiple_of(4) {
                        return None;
                    }
                    let ret = pc.checked_add(8)?;
                    self.write_gpr(rd, SymVal::Concrete(ret));
                    self.execute_delay_slot(pc.checked_add(4)?)?;
                    if self.boot_va_start <= target && target < self.boot_va_end {
                        if self.call_depth >= MAX_CALL_DEPTH {
                            return None;
                        }
                        self.call_depth += 1;
                        pc = target;
                    } else if is_tlb_mapped_code_va(target) {
                        return Some(BootPrefixTransfer {
                            transfer_pc: pc,
                            target_va: target,
                            via_call: rd != 0,
                            tlb_slots: self.tlb_slots,
                            entry_hi_at_transfer: self.cop0_entry_hi,
                            written_physical_spans: self.written_physical_spans,
                        });
                    } else {
                        return None;
                    }
                }
                other => {
                    self.execute_non_control(other)?;
                    pc = pc.checked_add(4)?;
                }
            }
        }
        None
    }
}

fn branch_target(pc: u32, off: i16) -> Option<u32> {
    let next = pc.checked_add(4)?;
    let delta = i64::from(off) * 4;
    u32::try_from(i64::from(next).checked_add(delta)?).ok()
}

fn jump_target(pc: u32, target: u32) -> u32 {
    ((pc.wrapping_add(4)) & 0xf000_0000) | ((target & 0x03ff_ffff) << 2)
}

fn is_tlb_mapped_code_va(va: u32) -> bool {
    (MIN_KUSEG_VA..KSEG0_START).contains(&va) || va >= KSEG2_START
}

fn same_tlb_segment(a: u32, b: u32) -> bool {
    ((MIN_KUSEG_VA..KSEG0_START).contains(&a) && (MIN_KUSEG_VA..KSEG0_START).contains(&b))
        || (a >= KSEG2_START && b >= KSEG2_START)
}

fn build_validated_runtime(
    slots: &[ValidatedTlbSlot; 32],
    entry_hi: u64,
) -> RecompContext {
    let mut runtime = RecompContext::new();
    for (index, slot) in slots.iter().copied().enumerate() {
        runtime.write_cop0(0, index as u32);
        match slot {
            ValidatedTlbSlot::ParkedInvalid {
                entry_hi,
                entry_lo0,
                entry_lo1,
            } => {
                runtime.write_cop0(2, entry_lo0);
                runtime.write_cop0(3, entry_lo1);
                runtime.write_cop0(5, 0);
                runtime.write_cop0(10, entry_hi);
            }
            ValidatedTlbSlot::Active {
                page_mask,
                entry_hi,
                entry_lo0,
                entry_lo1,
            } => {
                runtime.write_cop0(2, entry_lo0);
                runtime.write_cop0(3, entry_lo1);
                runtime.write_cop0(5, page_mask);
                runtime.write_cop0(10, entry_hi);
            }
        }
        runtime.tlbwi_record();
    }
    runtime.write_cop0_64(10, entry_hi);
    runtime
}

fn translate_for_proof(
    slots: &[ValidatedTlbSlot; 32],
    entry_hi_at_transfer: SymVal,
    va: u32,
) -> Option<u32> {
    match entry_hi_at_transfer {
        SymVal::Concrete(eh) => {
            let runtime = build_validated_runtime(slots, i64::from(eh as i32) as u64);
            runtime
                .translate_instruction_address_diagnostic_v1(va)
                .ok()
                .map(|addr| addr.get())
        }
        SymVal::Unknown => {
            // Every active slot must already have Global = 1; additionally
            // verify identical translation across all 256 ASIDs so no subtle
            // interaction can slip past.
            let mut runtime = build_validated_runtime(slots, 0);
            let first = runtime
                .translate_instruction_address_diagnostic_v1(va)
                .ok()?
                .get();
            for asid in 1u64..=255 {
                runtime.write_cop0_64(10, asid);
                let next = runtime
                    .translate_instruction_address_diagnostic_v1(va)
                    .ok()?
                    .get();
                if next != first {
                    return None;
                }
            }
            Some(first)
        }
    }
}

fn derive_contiguous_alias_span(
    slots: &[ValidatedTlbSlot; 32],
    entry_hi_at_transfer: SymVal,
    target_va: u32,
    target_physical: u32,
    unmod_phys_start: u32,
    unmod_phys_end: u32,
) -> Option<(u32, u32, u32, u32)> {
    // Verify translation page-by-page outward from `target_va`. The smallest
    // VR4300 TLB page is 4 KiB (`0x1000`), so every 4-byte word within a
    // 4 KiB page translates with the exact same VA-to-physical delta.
    let matches_page_or_word = |va: u32, expected_phys: u32| -> bool {
        same_tlb_segment(va, target_va)
            && translate_for_proof(slots, entry_hi_at_transfer, va) == Some(expected_phys)
    };

    if !matches_page_or_word(target_va, target_physical) {
        return None;
    }

    let max_back = target_physical - unmod_phys_start;
    let max_fwd = unmod_phys_end - target_physical;

    // Expand backward from `target_va` toward `unmod_phys_start`.
    let mut alias_va_start = target_va;
    let mut phys_start = target_physical;
    let target_page_offset = target_va & (MIN_TLB_PAGE_BYTES - 1);
    let first_back = max_back.min(target_page_offset);
    if first_back > 0 {
        let cand_va = target_va.checked_sub(first_back)?;
        let cand_phys = target_physical - first_back;
        if matches_page_or_word(cand_va, cand_phys) {
            alias_va_start = cand_va;
            phys_start = cand_phys;
        }
    }
    if alias_va_start & (MIN_TLB_PAGE_BYTES - 1) == 0 {
        while phys_start > unmod_phys_start {
            let step = (phys_start - unmod_phys_start).min(MIN_TLB_PAGE_BYTES);
            let Some(cand_va) = alias_va_start.checked_sub(step) else {
                break;
            };
            let cand_phys = phys_start - step;
            if matches_page_or_word(cand_va, cand_phys) {
                alias_va_start = cand_va;
                phys_start = cand_phys;
            } else {
                break;
            }
        }
    }

    // Expand forward from `target_va` toward `unmod_phys_end`.
    let mut alias_va_end = target_va.checked_add(4)?;
    let mut phys_end = target_physical.checked_add(4)?;
    let page_rem = MIN_TLB_PAGE_BYTES - (alias_va_end & (MIN_TLB_PAGE_BYTES - 1));
    let rem_to_page_end = if page_rem == MIN_TLB_PAGE_BYTES {
        0
    } else {
        page_rem
    };
    let first_fwd = (max_fwd - 4).min(rem_to_page_end);
    if first_fwd > 0 {
        let cand_end_va = alias_va_end.checked_add(first_fwd)?;
        let cand_end_phys = phys_end + first_fwd;
        if matches_page_or_word(cand_end_va - 4, cand_end_phys - 4) {
            alias_va_end = cand_end_va;
            phys_end = cand_end_phys;
        }
    }
    if alias_va_end & (MIN_TLB_PAGE_BYTES - 1) == 0 {
        while phys_end < unmod_phys_end {
            let step = (unmod_phys_end - phys_end).min(MIN_TLB_PAGE_BYTES);
            let Some(cand_end_va) = alias_va_end.checked_add(step) else {
                break;
            };
            let cand_end_phys = phys_end + step;
            // Verify both the start and last word of the new chunk.
            if matches_page_or_word(alias_va_end, phys_end)
                && matches_page_or_word(cand_end_va - 4, cand_end_phys - 4)
            {
                alias_va_end = cand_end_va;
                phys_end = cand_end_phys;
            } else {
                break;
            }
        }
    }

    // Final invariant verification on endpoints.
    if alias_va_start >= alias_va_end
        || (alias_va_end - alias_va_start) != (phys_end - phys_start)
        || !matches_page_or_word(alias_va_start, phys_start)
        || !matches_page_or_word(alias_va_end - 4, phys_end - 4)
    {
        return None;
    }

    Some((alias_va_start, alias_va_end, phys_start, phys_end))
}

fn proven_boot_mapping(db: &FactDb) -> Option<(u32, u32, u32, u32)> {
    db.proven_rom_mappings().into_iter().find_map(|fact| {
        let Fact::RomMapping {
            bank,
            rom_space: RomAddressSpace::Physical,
            rom_start,
            rom_end,
            va_start,
            va_end,
        } = fact
        else {
            return None;
        };
        (bank == BOOT_BANK).then_some((*rom_start, *rom_end, *va_start, *va_end))
    })
}

fn boot_cfg_corroborates_transfer(
    cfg: &Cfg,
    transfer_pc: u32,
    target_va: u32,
    via_call: bool,
) -> bool {
    let Some(expected_end_va) = transfer_pc.checked_add(8) else {
        return false;
    };
    if cfg.word_class.get(&transfer_pc) != Some(&WordClass::ProvenCode)
        || cfg.word_class.get(&(transfer_pc + 4)) != Some(&WordClass::ProvenCode)
    {
        return false;
    }
    cfg.blocks.iter().any(|block| {
        block.end_va == expected_end_va
            && matches!(
                &block.terminator,
                BlockTerminator::ResolvedIndirect { targets, via_call: block_via_call }
                    if *block_via_call == via_call && targets.contains(&target_va)
            )
    })
}

fn alias_cfg_decodes_cleanly(cfg: &Cfg, bank_bytes: &[u8], va_start: u32, root: u32) -> bool {
    if cfg.blocks.is_empty()
        || !cfg.blocks.iter().any(|block| block.start_va == root)
        || !cfg.rejected_transfer_targets.is_empty()
        || !cfg.unsupported_delay_entries.is_empty()
    {
        return false;
    }
    for block in &cfg.blocks {
        match block.terminator {
            BlockTerminator::InvalidInstruction { .. }
            | BlockTerminator::MissingDelaySlot { .. }
            | BlockTerminator::RanOffEnd
            | BlockTerminator::SelfReferentialBranch { .. } => return false,
            BlockTerminator::Call { .. }
            | BlockTerminator::Tail { .. }
            | BlockTerminator::UnconditionalBranch { .. }
            | BlockTerminator::Branch { .. }
            | BlockTerminator::BranchLikely { .. }
            | BlockTerminator::Return
            | BlockTerminator::Indirect { .. }
            | BlockTerminator::ResolvedIndirect { .. } => {
                let Some(delay_pc) = block.end_va.checked_sub(4) else {
                    return false;
                };
                let Some(offset) = delay_pc.checked_sub(va_start) else {
                    return false;
                };
                let Some(word_bytes) = bank_bytes.get(offset as usize..offset as usize + 4) else {
                    return false;
                };
                let delay_word =
                    u32::from_be_bytes(word_bytes.try_into().expect("four-byte delay word"));
                if decode(delay_word).is_prohibited_in_delay_slot() {
                    return false;
                }
            }
            BlockTerminator::Fallthrough { .. }
            | BlockTerminator::Eret
            | BlockTerminator::Trap
            | BlockTerminator::DataFence { .. } => {}
        }
    }
    true
}

/// Recover a proven boot-installed TLB execution view backed by unmodified
/// bytes of `boot`, when the boot prefix deterministically initializes all 32
/// TLB slots and transfers to a corroborated `KUSEG`/`KSEG2` entry point.
pub fn scan_boot_tlb_alias_banks(rom: &NormalizedRom, db: &mut FactDb) -> BootTlbAliasReport {
    let mut report = BootTlbAliasReport::default();
    let Some((boot_rom_start, boot_rom_end, boot_va_start, boot_va_end)) = proven_boot_mapping(db)
    else {
        return report;
    };
    let Some(boot_phys) = direct_mapped_physical_span(boot_va_start, boot_va_end) else {
        return report;
    };
    if boot_phys.end > RDRAM_WINDOW_BYTES {
        return report;
    }
    let Some(boot_bytes) = rom
        .bytes
        .get(boot_rom_start as usize..boot_rom_end as usize)
    else {
        return report;
    };
    if !boot_bytes.len().is_multiple_of(4) {
        return report;
    }

    // Use the proven hardware entry point (handles standard and relocated CIC
    // boot entries identically).
    let entry_point = if boot_va_start <= rom.header.entry_point
        && rom.header.entry_point < boot_va_end
        && rom.header.entry_point.is_multiple_of(4)
    {
        rom.header.entry_point
    } else if db.proven_function_entries(BOOT_BANK).contains(&boot_va_start)
        && boot_va_start.is_multiple_of(4)
    {
        boot_va_start
    } else {
        return report;
    };

    let evaluator = BootPrefixEvaluator::new(
        boot_bytes,
        boot_va_start,
        boot_va_end,
        boot_phys.start,
        boot_phys.end,
    );
    let Some(transfer) = evaluator.run(entry_point) else {
        return report;
    };
    report.transfers_examined = 1;

    // Gate 3: all 32 TLB slots must have been explicitly written via `tlbwi`
    // and every slot must validate as either parked-invalid or concrete-active.
    let mut validated_slots = [ValidatedTlbSlot::ParkedInvalid {
        entry_hi: KSEG0_START,
        entry_lo0: 0,
        entry_lo1: 0,
    }; 32];
    for (index, maybe_slot) in transfer.tlb_slots.iter().enumerate() {
        let Some(recorded) = *maybe_slot else {
            return report;
        };
        let Some(validated) = ValidatedTlbSlot::from_recorded(recorded) else {
            return report;
        };
        validated_slots[index] = validated;
    }

    // Gate 4: when transfer-time `EntryHi` is unknown, every non-parked slot
    // must be Global (`G = 1` on both EntryLo0 and EntryLo1).
    if transfer.entry_hi_at_transfer == SymVal::Unknown
        && !validated_slots
            .iter()
            .all(|slot| slot.is_global_if_active())
    {
        return report;
    }

    let Some(target_physical) = translate_for_proof(
        &validated_slots,
        transfer.entry_hi_at_transfer,
        transfer.target_va,
    ) else {
        return report;
    };

    // Gate 5: clip backing strictly to the maximal unmodified contiguous span
    // of `boot` containing `target_physical`.
    let Some((unmod_phys_start, unmod_phys_end)) = transfer
        .written_physical_spans
        .maximal_unwritten_subspan(boot_phys.start, boot_phys.end, target_physical)
    else {
        return report;
    };

    let Some((alias_va_start, alias_va_end, alias_phys_start, alias_phys_end)) =
        derive_contiguous_alias_span(
            &validated_slots,
            transfer.entry_hi_at_transfer,
            transfer.target_va,
            target_physical,
            unmod_phys_start,
            unmod_phys_end,
        )
    else {
        return report;
    };

    // Disjoint virtual ranges from `boot`.
    if alias_va_start < boot_va_end && boot_va_start < alias_va_end {
        return report;
    }

    let alias_rom_start = boot_rom_start + (alias_phys_start - boot_phys.start);
    let alias_rom_end = boot_rom_start + (alias_phys_end - boot_phys.start);
    let Some(alias_bytes) = rom
        .bytes
        .get(alias_rom_start as usize..alias_rom_end as usize)
    else {
        return report;
    };
    if alias_bytes.len() as u32 != alias_va_end - alias_va_start {
        return report;
    }

    // Gate 6: `boot`'s own authority CFG must independently prove the transfer
    // site as an exhaustive `ResolvedIndirect` targeting `transfer.target_va`.
    let Some(boot_roots) =
        derive_boot_authority_roots(boot_bytes, boot_va_start, boot_va_end, entry_point)
    else {
        return report;
    };
    let boot_closure = build_cfg_value_set_closed(BOOT_BANK, boot_bytes, boot_va_start, &boot_roots);
    if !boot_cfg_corroborates_transfer(
        &boot_closure.cfg,
        transfer.transfer_pc,
        transfer.target_va,
        transfer.via_call,
    ) {
        return report;
    }

    // Gate 7: the admitted alias view must decode cleanly from `target_va`
    // (and any `osCreateThread` / semantic-callback entries inside it).
    let bank_name = "boot_tlb_alias_0".to_owned();
    let alias_roots =
        derive_boot_authority_roots(alias_bytes, alias_va_start, alias_va_end, transfer.target_va)
            .unwrap_or_else(|| vec![transfer.target_va]);
    let alias_closure =
        build_cfg_value_set_closed(&bank_name, alias_bytes, alias_va_start, &alias_roots);
    if !alias_cfg_decodes_cleanly(
        &alias_closure.cfg,
        alias_bytes,
        alias_va_start,
        transfer.target_va,
    ) {
        return report;
    }

    let evidence_fact = db.insert(Fact::Evidence {
        subject: BankAddr::new(&bank_name, alias_va_start),
        note: format!(
            "boot complete-TLB (32/32 slots) view at boot 0x{:08x} -> 0x{:08x} (phys 0x{:08x}): ROM [0x{:x},0x{:x}) -> VA [0x{:08x},0x{:08x})",
            transfer.transfer_pc,
            transfer.target_va,
            target_physical,
            alias_rom_start,
            alias_rom_end,
            alias_va_start,
            alias_va_end,
        ),
    });
    let mapping_fact = db.insert(Fact::RomMapping {
        bank: bank_name.clone(),
        rom_space: RomAddressSpace::Physical,
        rom_start: alias_rom_start,
        rom_end: alias_rom_end,
        va_start: alias_va_start,
        va_end: alias_va_end,
    });
    db.conclude(
        format!("bank:{bank_name}"),
        ProofState::Proven,
        vec![evidence_fact, mapping_fact],
        "boot_tlb_alias_complete_tlb_view",
    )
    .expect("first conclusion for boot_tlb_alias bank");
    report.admitted_banks = 1;

    // Attempt secondary TLB-mapped bank recovery from verified
    // `PI-DMA -> osMapTLB` pairs inside `boot_tlb_alias_0`.
    let primary_active_slots: BTreeSet<u8> = validated_slots
        .iter()
        .enumerate()
        .filter_map(|(idx, slot)| matches!(slot, ValidatedTlbSlot::Active { .. }).then_some(idx as u8))
        .collect();
    let secondary_ctx = secondary::PrimaryAliasContext {
        rom,
        boot_va_start,
        boot_va_end,
        alias_bank: &bank_name,
        alias_bytes,
        alias_va_start,
        alias_va_end,
        alias_cfg: &alias_closure.cfg,
        primary_active_slots,
    };
    report.admitted_banks += secondary::scan_secondary_tlb_mapped_banks(&secondary_ctx, db);
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::banks::{discover_boot_bank, BOOT_COPY_ROM_START, BOOT_COPY_SIZE};
    use crate::{run_discovery_auto, DiscoveryStrategy};

    // Minimal MIPS instruction encoders for clean-room synthetic fixtures.
    const NOP: u32 = 0x0000_0000;
    const TLBWI: u32 = 0x4200_0002;
    const TLBWR: u32 = 0x4200_0006;
    const BREAK: u32 = 0x0000_000d;

    fn lui(rt: u32, imm: u16) -> u32 {
        (0x0f << 26) | (rt << 16) | u32::from(imm)
    }
    fn ori(rt: u32, rs: u32, imm: u16) -> u32 {
        (0x0d << 26) | (rs << 21) | (rt << 16) | u32::from(imm)
    }
    fn addiu(rt: u32, rs: u32, imm: i16) -> u32 {
        (0x09 << 26) | (rs << 21) | (rt << 16) | u32::from(imm as u16)
    }
    fn addi(rt: u32, rs: u32, imm: i16) -> u32 {
        (0x08 << 26) | (rs << 21) | (rt << 16) | u32::from(imm as u16)
    }
    fn and_r(rd: u32, rs: u32, rt: u32) -> u32 {
        (rs << 21) | (rt << 16) | (rd << 11) | 0x24
    }
    fn or_r(rd: u32, rs: u32, rt: u32) -> u32 {
        (rs << 21) | (rt << 16) | (rd << 11) | 0x25
    }
    fn sltu(rd: u32, rs: u32, rt: u32) -> u32 {
        (rs << 21) | (rt << 16) | (rd << 11) | 0x2b
    }
    fn srl(rd: u32, rt: u32, sa: u32) -> u32 {
        (rt << 16) | (rd << 11) | ((sa & 31) << 6) | 0x02
    }
    fn lw(rt: u32, base: u32, off: i16) -> u32 {
        (0x23 << 26) | (base << 21) | (rt << 16) | u32::from(off as u16)
    }
    fn sw(rt: u32, base: u32, off: i16) -> u32 {
        (0x2b << 26) | (base << 21) | (rt << 16) | u32::from(off as u16)
    }
    fn beq(rs: u32, rt: u32, off: i16) -> u32 {
        (0x04 << 26) | (rs << 21) | (rt << 16) | u32::from(off as u16)
    }
    fn bne(rs: u32, rt: u32, off: i16) -> u32 {
        (0x05 << 26) | (rs << 21) | (rt << 16) | u32::from(off as u16)
    }
    fn jal(target: u32) -> u32 {
        (0x03 << 26) | ((target >> 2) & 0x03ff_ffff)
    }
    fn jr(rs: u32) -> u32 {
        (rs << 21) | 0x08
    }
    fn jalr(rd: u32, rs: u32) -> u32 {
        (rs << 21) | (rd << 11) | 0x09
    }
    fn mfc0(rt: u32, cop0d: u32) -> u32 {
        (0x10 << 26) | (rt << 16) | (cop0d << 11)
    }
    fn mtc0(rt: u32, cop0d: u32) -> u32 {
        (0x10 << 26) | (0x04 << 21) | (rt << 16) | (cop0d << 11)
    }

    const ZERO: u32 = 0;
    const AT: u32 = 1;
    const V0: u32 = 2;
    const A0: u32 = 4;
    const A1: u32 = 5;
    const A2: u32 = 6;
    const A3: u32 = 7;
    const T0: u32 = 8;
    const T1: u32 = 9;
    const T5: u32 = 13;
    const T6: u32 = 14;
    const T7: u32 = 15;
    const T8: u32 = 24;
    const T9: u32 = 25;
    const SP: u32 = 29;
    const RA: u32 = 31;

    /// Build a minimal valid big-endian N64 ROM image with a known CIC-6102
    /// IPL3 header (using `Ipl3Build::Cic6102` bytes if available, or by
    /// directly seeding `FactDb` for unit tests).
    fn make_synthetic_rom_with_boot_words(
        entry_point: u32,
        placements: &[(u32, &[u32])],
    ) -> (NormalizedRom, FactDb) {
        let total_len = (BOOT_COPY_ROM_START + BOOT_COPY_SIZE) as usize;
        let mut bytes = vec![0u8; total_len];
        bytes[0..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        bytes[8..12].copy_from_slice(&entry_point.to_be_bytes());
        for &(va, words) in placements {
            assert!(va >= entry_point);
            let mut rom_off = BOOT_COPY_ROM_START as usize + (va - entry_point) as usize;
            for &word in words {
                bytes[rom_off..rom_off + 4].copy_from_slice(&word.to_be_bytes());
                rom_off += 4;
            }
        }
        let rom = crate::normalize(&bytes).expect("synthetic ROM normalizes");
        let mut db = FactDb::new();
        let mapping = db.insert(Fact::RomMapping {
            bank: BOOT_BANK.to_owned(),
            rom_space: RomAddressSpace::Physical,
            rom_start: BOOT_COPY_ROM_START,
            rom_end: BOOT_COPY_ROM_START + BOOT_COPY_SIZE,
            va_start: entry_point,
            va_end: entry_point + BOOT_COPY_SIZE,
        });
        let entry_addr = BankAddr::new(BOOT_BANK, entry_point);
        let entry_fact = db.insert(Fact::FunctionEntryClaim {
            target: entry_addr.clone(),
            detector: crate::facts::CandidateDetector::HardwareEntrypoint,
            evidence: crate::facts::FunctionEntryEvidence::RomHeaderEntrypoint,
            proposed_state: ProofState::Proven,
        });
        db.conclude(
            format!("bank:{BOOT_BANK}"),
            ProofState::Proven,
            vec![mapping],
            "synthetic_test_boot",
        )
        .unwrap();
        db.conclude(
            crate::facts::function_entry_subject(&entry_addr),
            ProofState::Proven,
            vec![entry_fact],
            "synthetic_test_boot_entry",
        )
        .unwrap();
        (rom, db)
    }

    /// Standard leaf helper mirroring libultra `osMapTLB(index, pageMask, vaddr, evenPaddr, oddPaddr, asid_flags)`
    /// where `flags` has bits `[2:0]` (`7` -> `D=1, V=1, G=1`) and `-1` marks an invalid half-page.
    fn os_map_tlb_helper_words() -> Vec<u32> {
        vec![
            lw(T8, SP, 16),          // +0x00: oddPaddr
            addi(T0, ZERO, 7),       // +0x04
            lw(T9, SP, 20),          // +0x08: flags
            addi(T7, ZERO, -1),      // +0x0c
            and_r(T9, T9, T0),       // +0x10
            ori(T9, T9, 0x0018),     // +0x14: C=3 (cached)
            mfc0(T0, 10),            // +0x18: save EntryHi
            mtc0(A0, 0),             // +0x1c: Index
            mtc0(A1, 5),             // +0x20: PageMask
            mtc0(A2, 10),            // +0x24: EntryHi
            beq(A3, T7, 5),          // +0x28 -> +0x40
            addi(T6, ZERO, 1),       // +0x2c: G=1, V=0
            srl(T5, A3, 6),          // +0x30
            or_r(T5, T5, T9),        // +0x34
            beq(ZERO, ZERO, 2),      // +0x38 -> +0x44
            mtc0(T5, 2),             // +0x3c: EntryLo0
            mtc0(T6, 2),             // +0x40: EntryLo0 = 1 (invalid, global)
            beq(T8, T7, 4),          // +0x44 -> +0x58
            mtc0(T6, 3),             // +0x48: EntryLo1 = 1 (invalid, global)
            srl(T5, T8, 6),          // +0x4c
            or_r(T5, T5, T9),        // +0x50
            mtc0(T5, 3),             // +0x54: EntryLo1
            TLBWI,                   // +0x58
            NOP,                     // +0x5c
            NOP,                     // +0x60
            mtc0(T0, 10),            // +0x64: restore EntryHi
            jr(RA),                  // +0x68
            NOP,                     // +0x6c
        ]
    }

    struct StubSpec {
        sp: u32,
        bss_range: Option<(u32, u32)>,
        unmap_start_index: i16,
        map_index: i16,
        page_mask: u32,
        vaddr: u32,
        even_paddr: u32,
        odd_paddr: u32,
        flags: i16,
        target_va: u32,
        use_tlbwr: bool,
        via_call: bool,
        set_concrete_entry_hi: Option<u32>,
    }

    fn build_stub_words(spec: &StubSpec, helper_va: u32) -> Vec<u32> {
        let mut w = Vec::new();
        w.push(lui(SP, (spec.sp >> 16) as u16));
        w.push(ori(SP, SP, (spec.sp & 0xffff) as u16));
        if let Some((bss_start, bss_end)) = spec.bss_range {
            w.push(lui(T0, (bss_start >> 16) as u16));
            w.push(ori(T0, T0, (bss_start & 0xffff) as u16));
            w.push(lui(T1, (bss_end >> 16) as u16));
            w.push(ori(T1, T1, (bss_end & 0xffff) as u16));
            w.push(beq(T0, T1, 5));
            w.push(NOP);
            // loop body:
            w.push(addiu(T0, T0, 4));
            w.push(sltu(AT, T0, T1));
            w.push(bne(AT, ZERO, -3));
            w.push(sw(ZERO, T0, -4));
        }
        if spec.unmap_start_index >= 0 {
            w.push(addiu(A0, ZERO, spec.unmap_start_index));
            let loop_idx = w.len() as i32;
            w.push(mfc0(T0, 10));
            w.push(mtc0(A0, 0));
            w.push(lui(T1, 0x8000));
            w.push(mtc0(T1, 10));
            w.push(mtc0(ZERO, 2));
            w.push(mtc0(ZERO, 3));
            w.push(NOP);
            w.push(if spec.use_tlbwr { TLBWR } else { TLBWI });
            w.push(NOP);
            w.push(mtc0(T0, 10));
            w.push(NOP);
            let branch_idx = w.len() as i32;
            let off = (loop_idx - (branch_idx + 1)) as i16;
            w.push(bne(A0, ZERO, off));
            w.push(addi(A0, A0, -1));
        }
        w.push(addiu(A0, ZERO, spec.map_index));
        w.push(lui(A1, (spec.page_mask >> 16) as u16));
        w.push(ori(A1, A1, (spec.page_mask & 0xffff) as u16));
        w.push(lui(A2, (spec.vaddr >> 16) as u16));
        w.push(ori(A2, A2, (spec.vaddr & 0xffff) as u16));
        if spec.even_paddr == u32::MAX {
            w.push(addiu(A3, ZERO, -1));
        } else {
            w.push(lui(A3, (spec.even_paddr >> 16) as u16));
            w.push(ori(A3, A3, (spec.even_paddr & 0xffff) as u16));
        }
        if spec.odd_paddr == u32::MAX {
            w.push(addiu(T1, ZERO, -1));
        } else {
            w.push(lui(T1, (spec.odd_paddr >> 16) as u16));
            w.push(ori(T1, T1, (spec.odd_paddr & 0xffff) as u16));
        }
        w.push(sw(T1, SP, 16));
        w.push(addiu(T0, ZERO, spec.flags));
        w.push(jal(helper_va));
        w.push(sw(T0, SP, 20));
        if let Some(eh) = spec.set_concrete_entry_hi {
            w.push(lui(T0, (eh >> 16) as u16));
            w.push(ori(T0, T0, (eh & 0xffff) as u16));
            w.push(mtc0(T0, 10));
        }
        w.push(lui(A0, (spec.target_va >> 16) as u16));
        w.push(ori(A0, A0, (spec.target_va & 0xffff) as u16));
        if spec.via_call {
            w.push(jalr(RA, A0));
        } else {
            w.push(jr(A0));
        }
        w.push(NOP);
        w.push(BREAK);
        w
    }

    #[test]
    fn admits_complete_32_slot_global_odd_page_alias_clipped_before_bss() {
        let entry = 0x8000_0400;
        let helper_va = 0x8000_0500;
        let target_phys_va = 0x8000_2000;
        let target_kuseg_va = 0x0010_2000;
        let bss_start = 0x8005_0000;
        let bss_end = 0x8006_0000;

        let stub = build_stub_words(
            &StubSpec {
                sp: 0x8006_8000,
                bss_range: Some((bss_start, bss_end)),
                unmap_start_index: 30,
                map_index: 31,
                page_mask: 0x001f_e000,
                vaddr: 0x0000_0000,
                even_paddr: u32::MAX,
                odd_paddr: 0x0000_0000,
                flags: 7,
                target_va: target_kuseg_va,
                use_tlbwr: false,
                via_call: true,
                set_concrete_entry_hi: None,
            },
            helper_va,
        );
        let helper = os_map_tlb_helper_words();
        let target_fn = vec![addiu(V0, ZERO, 42), jr(RA), NOP];

        let (rom, mut db) = make_synthetic_rom_with_boot_words(
            entry,
            &[
                (entry, &stub),
                (helper_va, &helper),
                (target_phys_va, &target_fn),
            ],
        );
        let report = scan_boot_tlb_alias_banks(&rom, &mut db);
        assert_eq!(report.transfers_examined, 1);
        assert_eq!(report.admitted_banks, 1);

        let mappings = db.proven_rom_mappings();
        assert_eq!(mappings.len(), 2);
        let alias = mappings
            .iter()
            .find_map(|fact| match fact {
                Fact::RomMapping {
                    bank,
                    rom_start,
                    rom_end,
                    va_start,
                    va_end,
                    ..
                } if bank == "boot_tlb_alias_0" => Some((*rom_start, *rom_end, *va_start, *va_end)),
                _ => None,
            })
            .expect("admitted boot_tlb_alias_0 mapping");
        // Must start at 0x0010_0400 (phys 0x400) and clip strictly BEFORE BSS 0x0005_0000.
        assert_eq!(alias.0, BOOT_COPY_ROM_START);
        assert_eq!(alias.1, BOOT_COPY_ROM_START + (0x0005_0000 - 0x0000_0400));
        assert_eq!(alias.2, 0x0010_0400);
        assert_eq!(alias.3, 0x0015_0000);
    }

    #[test]
    fn admits_complete_32_slot_even_and_odd_1mib_alias_without_bss() {
        let entry = 0x8000_0400;
        let helper_va = 0x8000_0500;
        let target_phys_va = 0x800a_81b0;
        let target_kuseg_va = 0x002a_81b0;

        let stub = build_stub_words(
            &StubSpec {
                sp: 0x803f_ffc0,
                bss_range: None,
                unmap_start_index: 30,
                map_index: 31,
                page_mask: 0x001f_e000,
                vaddr: 0x0020_0000,
                even_paddr: 0x0000_0000,
                odd_paddr: 0x0010_0000,
                flags: 7,
                target_va: target_kuseg_va,
                use_tlbwr: false,
                via_call: true,
                set_concrete_entry_hi: None,
            },
            helper_va,
        );
        let helper = os_map_tlb_helper_words();
        let target_fn = vec![addiu(V0, ZERO, 1), jr(RA), NOP];

        let (rom, mut db) = make_synthetic_rom_with_boot_words(
            entry,
            &[
                (entry, &stub),
                (helper_va, &helper),
                (target_phys_va, &target_fn),
            ],
        );
        let report = scan_boot_tlb_alias_banks(&rom, &mut db);
        assert_eq!(report.admitted_banks, 1);

        let alias = db
            .proven_rom_mappings()
            .into_iter()
            .find_map(|fact| match fact {
                Fact::RomMapping {
                    bank,
                    va_start,
                    va_end,
                    rom_start,
                    rom_end,
                    ..
                } if bank == "boot_tlb_alias_0" => Some((*rom_start, *rom_end, *va_start, *va_end)),
                _ => None,
            })
            .expect("admitted alias");
        // Full 1 MiB boot bank mapped contiguously across the 0x0030_0000 page boundary.
        assert_eq!(alias.0, BOOT_COPY_ROM_START);
        assert_eq!(alias.1, BOOT_COPY_ROM_START + BOOT_COPY_SIZE);
        assert_eq!(alias.2, 0x0020_0400);
        assert_eq!(alias.3, 0x0030_0400);
    }

    #[test]
    fn admits_non_global_mapping_when_entry_hi_asid_is_proven_concrete() {
        let entry = 0x8000_0400;
        let helper_va = 0x8000_0500;
        let target_phys_va = 0x8000_2000;
        let target_kuseg_va = 0x0020_2000;

        let stub = build_stub_words(
            &StubSpec {
                sp: 0x803f_ffc0,
                bss_range: None,
                unmap_start_index: 30,
                map_index: 31,
                page_mask: 0x001f_e000,
                vaddr: 0x0020_0000, // ASID = 0
                even_paddr: 0x0000_0000,
                odd_paddr: 0x0010_0000,
                flags: 6, // D=1, V=1, G=0!
                target_va: target_kuseg_va,
                use_tlbwr: false,
                via_call: true,
                set_concrete_entry_hi: Some(0x0000_0000), // ASID = 0 matches!
            },
            helper_va,
        );
        let helper = os_map_tlb_helper_words();
        let target_fn = vec![jr(RA), NOP];

        let (rom, mut db) = make_synthetic_rom_with_boot_words(
            entry,
            &[
                (entry, &stub),
                (helper_va, &helper),
                (target_phys_va, &target_fn),
            ],
        );
        let report = scan_boot_tlb_alias_banks(&rom, &mut db);
        assert_eq!(report.admitted_banks, 1);

        // Mismatched ASID (1 vs 0) must fail closed.
        let mismatch_stub = build_stub_words(
            &StubSpec {
                sp: 0x803f_ffc0,
                bss_range: None,
                unmap_start_index: 30,
                map_index: 31,
                page_mask: 0x001f_e000,
                vaddr: 0x0020_0000, // ASID = 0
                even_paddr: 0x0000_0000,
                odd_paddr: 0x0010_0000,
                flags: 6, // G=0
                target_va: target_kuseg_va,
                use_tlbwr: false,
                via_call: true,
                set_concrete_entry_hi: Some(0x0000_0001), // ASID = 1 mismatches!
            },
            helper_va,
        );
        let (rom_mismatch, mut db_mismatch) = make_synthetic_rom_with_boot_words(
            entry,
            &[
                (entry, &mismatch_stub),
                (helper_va, &helper),
                (target_phys_va, &target_fn),
            ],
        );
        assert_eq!(
            scan_boot_tlb_alias_banks(&rom_mismatch, &mut db_mismatch).admitted_banks,
            0
        );
    }

    #[test]
    fn refuses_when_only_one_tlb_slot_is_written() {
        let entry = 0x8000_0400;
        let helper_va = 0x8000_0500;
        let target_phys_va = 0x8000_2000;
        let target_kuseg_va = 0x0020_2000;

        let stub = build_stub_words(
            &StubSpec {
                sp: 0x803f_ffc0,
                bss_range: None,
                unmap_start_index: -1, // 0..30 left unwritten -> only 1/32 proven
                map_index: 31,
                page_mask: 0x001f_e000,
                vaddr: 0x0020_0000,
                even_paddr: 0x0000_0000,
                odd_paddr: 0x0010_0000,
                flags: 7,
                target_va: target_kuseg_va,
                use_tlbwr: false,
                via_call: true,
                set_concrete_entry_hi: None,
            },
            helper_va,
        );
        let helper = os_map_tlb_helper_words();
        let target_fn = vec![jr(RA), NOP];

        let (rom, mut db) = make_synthetic_rom_with_boot_words(
            entry,
            &[
                (entry, &stub),
                (helper_va, &helper),
                (target_phys_va, &target_fn),
            ],
        );
        let report = scan_boot_tlb_alias_banks(&rom, &mut db);
        assert_eq!(report.transfers_examined, 1);
        assert_eq!(report.admitted_banks, 0);
        assert_eq!(db.proven_rom_mappings().len(), 1);
    }

    #[test]
    fn refuses_when_31_of_32_slots_are_written() {
        let entry = 0x8000_0400;
        let helper_va = 0x8000_0500;
        let target_phys_va = 0x8000_2000;
        let target_kuseg_va = 0x0020_2000;

        let stub = build_stub_words(
            &StubSpec {
                sp: 0x803f_ffc0,
                bss_range: None,
                unmap_start_index: 29, // slot 30 left unwritten!
                map_index: 31,
                page_mask: 0x001f_e000,
                vaddr: 0x0020_0000,
                even_paddr: 0x0000_0000,
                odd_paddr: 0x0010_0000,
                flags: 7,
                target_va: target_kuseg_va,
                use_tlbwr: false,
                via_call: true,
                set_concrete_entry_hi: None,
            },
            helper_va,
        );
        let helper = os_map_tlb_helper_words();
        let target_fn = vec![jr(RA), NOP];

        let (rom, mut db) = make_synthetic_rom_with_boot_words(
            entry,
            &[
                (entry, &stub),
                (helper_va, &helper),
                (target_phys_va, &target_fn),
            ],
        );
        let report = scan_boot_tlb_alias_banks(&rom, &mut db);
        assert_eq!(report.admitted_banks, 0);
    }

    #[test]
    fn refuses_non_global_mapping_when_entry_hi_is_unknown() {
        let entry = 0x8000_0400;
        let helper_va = 0x8000_0500;
        let target_phys_va = 0x8000_2000;
        let target_kuseg_va = 0x0020_2000;

        let stub = build_stub_words(
            &StubSpec {
                sp: 0x803f_ffc0,
                bss_range: None,
                unmap_start_index: 30,
                map_index: 31,
                page_mask: 0x001f_e000,
                vaddr: 0x0020_0000,
                even_paddr: 0x0000_0000,
                odd_paddr: 0x0010_0000,
                flags: 6, // G=0 while EntryHi was restored from unknown initial value
                target_va: target_kuseg_va,
                use_tlbwr: false,
                via_call: true,
                set_concrete_entry_hi: None,
            },
            helper_va,
        );
        let helper = os_map_tlb_helper_words();
        let target_fn = vec![jr(RA), NOP];

        let (rom, mut db) = make_synthetic_rom_with_boot_words(
            entry,
            &[
                (entry, &stub),
                (helper_va, &helper),
                (target_phys_va, &target_fn),
            ],
        );
        let report = scan_boot_tlb_alias_banks(&rom, &mut db);
        assert_eq!(report.admitted_banks, 0);
    }

    #[test]
    fn refuses_when_bss_write_overlaps_target_physical() {
        let entry = 0x8000_0400;
        let helper_va = 0x8000_0500;
        let target_phys_va = 0x8000_2000;
        let target_kuseg_va = 0x0020_2000;

        let stub = build_stub_words(
            &StubSpec {
                sp: 0x803f_ffc0,
                bss_range: Some((0x8000_1800, 0x8000_3000)), // overwrites target_phys_va!
                unmap_start_index: 30,
                map_index: 31,
                page_mask: 0x001f_e000,
                vaddr: 0x0020_0000,
                even_paddr: 0x0000_0000,
                odd_paddr: 0x0010_0000,
                flags: 7,
                target_va: target_kuseg_va,
                use_tlbwr: false,
                via_call: true,
                set_concrete_entry_hi: None,
            },
            helper_va,
        );
        let helper = os_map_tlb_helper_words();
        let target_fn = vec![jr(RA), NOP];

        let (rom, mut db) = make_synthetic_rom_with_boot_words(
            entry,
            &[
                (entry, &stub),
                (helper_va, &helper),
                (target_phys_va, &target_fn),
            ],
        );
        let report = scan_boot_tlb_alias_banks(&rom, &mut db);
        assert_eq!(report.admitted_banks, 0);
    }

    #[test]
    fn refuses_unsupported_page_mask_and_tlbwr() {
        let entry = 0x8000_0400;
        let helper_va = 0x8000_0500;
        let target_phys_va = 0x8000_2000;
        let target_kuseg_va = 0x0020_2000;
        let helper = os_map_tlb_helper_words();
        let target_fn = vec![jr(RA), NOP];

        // Unsupported PageMask = 0x0000_2000
        let bad_mask_stub = build_stub_words(
            &StubSpec {
                sp: 0x803f_ffc0,
                bss_range: None,
                unmap_start_index: 30,
                map_index: 31,
                page_mask: 0x0000_2000,
                vaddr: 0x0020_0000,
                even_paddr: 0x0000_0000,
                odd_paddr: 0x0010_0000,
                flags: 7,
                target_va: target_kuseg_va,
                use_tlbwr: false,
                via_call: true,
                set_concrete_entry_hi: None,
            },
            helper_va,
        );
        let (rom, mut db) = make_synthetic_rom_with_boot_words(
            entry,
            &[
                (entry, &bad_mask_stub),
                (helper_va, &helper),
                (target_phys_va, &target_fn),
            ],
        );
        assert_eq!(scan_boot_tlb_alias_banks(&rom, &mut db).admitted_banks, 0);

        // TLBWR in loop
        let tlbwr_stub = build_stub_words(
            &StubSpec {
                sp: 0x803f_ffc0,
                bss_range: None,
                unmap_start_index: 30,
                map_index: 31,
                page_mask: 0x001f_e000,
                vaddr: 0x0020_0000,
                even_paddr: 0x0000_0000,
                odd_paddr: 0x0010_0000,
                flags: 7,
                target_va: target_kuseg_va,
                use_tlbwr: true,
                via_call: true,
                set_concrete_entry_hi: None,
            },
            helper_va,
        );
        let (rom2, mut db2) = make_synthetic_rom_with_boot_words(
            entry,
            &[
                (entry, &tlbwr_stub),
                (helper_va, &helper),
                (target_phys_va, &target_fn),
            ],
        );
        assert_eq!(scan_boot_tlb_alias_banks(&rom2, &mut db2).admitted_banks, 0);
    }

    #[test]
    fn refuses_unclean_decode_at_alias_target() {
        let entry = 0x8000_0400;
        let helper_va = 0x8000_0500;
        let target_phys_va = 0x8000_2000;
        let target_kuseg_va = 0x0020_2000;

        let stub = build_stub_words(
            &StubSpec {
                sp: 0x803f_ffc0,
                bss_range: None,
                unmap_start_index: 30,
                map_index: 31,
                page_mask: 0x001f_e000,
                vaddr: 0x0020_0000,
                even_paddr: 0x0000_0000,
                odd_paddr: 0x0010_0000,
                flags: 7,
                target_va: target_kuseg_va,
                use_tlbwr: false,
                via_call: true,
                set_concrete_entry_hi: None,
            },
            helper_va,
        );
        let helper = os_map_tlb_helper_words();
        // Reserved / invalid opcode word at target
        let bad_target = vec![0xffff_ffff];

        let (rom, mut db) = make_synthetic_rom_with_boot_words(
            entry,
            &[
                (entry, &stub),
                (helper_va, &helper),
                (target_phys_va, &bad_target),
            ],
        );
        assert_eq!(scan_boot_tlb_alias_banks(&rom, &mut db).admitted_banks, 0);
    }

    #[test]
    fn refuses_self_modifying_boot_prefix_write() {
        let entry = 0x8000_0400;
        let helper_va = 0x8000_0500;
        let target_phys_va = 0x8000_2000;
        let target_kuseg_va = 0x0020_2000;

        let mut stub = vec![
            lui(T0, 0x8000),
            ori(T0, T0, 0x0400),
            sw(ZERO, T0, 0), // overwrites executed entry_point word!
        ];
        stub.extend(build_stub_words(
            &StubSpec {
                sp: 0x803f_ffc0,
                bss_range: None,
                unmap_start_index: 30,
                map_index: 31,
                page_mask: 0x001f_e000,
                vaddr: 0x0020_0000,
                even_paddr: 0x0000_0000,
                odd_paddr: 0x0010_0000,
                flags: 7,
                target_va: target_kuseg_va,
                use_tlbwr: false,
                via_call: true,
                set_concrete_entry_hi: None,
            },
            helper_va,
        ));
        let helper = os_map_tlb_helper_words();
        let target_fn = vec![jr(RA), NOP];

        let (rom, mut db) = make_synthetic_rom_with_boot_words(
            entry,
            &[
                (entry, &stub),
                (helper_va, &helper),
                (target_phys_va, &target_fn),
            ],
        );
        assert_eq!(scan_boot_tlb_alias_banks(&rom, &mut db).admitted_banks, 0);
    }

    #[test]
    fn span_set_clips_around_multiple_written_ranges() {
        let mut spans = SpanSet::default();
        spans.insert(0x0000_1000, 0x0000_1004);
        spans.insert(0x0000_1004, 0x0000_1008);
        spans.insert(0x0005_0000, 0x0006_0000);
        assert_eq!(spans.spans, vec![(0x1000, 0x1008), (0x5_0000, 0x6_0000)]);
        assert_eq!(
            spans.maximal_unwritten_subspan(0x0400, 0x10_0400, 0x2000),
            Some((0x1008, 0x5_0000))
        );
        assert_eq!(
            spans.maximal_unwritten_subspan(0x0400, 0x10_0400, 0x1004),
            None
        );
    }

    #[test]
    fn refuses_unproven_boot_bank_without_panicking() {
        let total_len = (BOOT_COPY_ROM_START + BOOT_COPY_SIZE) as usize;
        let mut bytes = vec![0u8; total_len];
        bytes[0..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        bytes[8..12].copy_from_slice(&0x8000_0400u32.to_be_bytes());
        let rom = crate::normalize(&bytes).unwrap();
        let mut db = FactDb::new();
        let _ = discover_boot_bank(&rom, &mut db);
        assert_eq!(
            db.conclusion("bank:boot").unwrap().state,
            ProofState::Open
        );
        assert_eq!(scan_boot_tlb_alias_banks(&rom, &mut db).admitted_banks, 0);
        let auto = run_discovery_auto(&bytes).unwrap();
        assert_eq!(auto.selected, DiscoveryStrategy::BootBankOpen);
    }
}

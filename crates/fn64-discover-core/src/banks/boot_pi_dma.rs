//! Mechanical recovery of non-overlapping physical code banks loaded directly
//! from the proven IPL3 `boot` bank via `osPiStartDma` or a CFG-verified
//! 1-level `osPiStartDma(..., OS_READ, ...)` wrapper.
//!
//! Every admitted bank must clear all seven soundness gates:
//! 1. `bank:boot` is `Proven` in `db` with a physical `RomMapping`.
//! 2. `discover_pi_start_dma_host_binding` uniquely recognizes `osPiStartDma`
//!    in `boot`.
//! 3. Each DMA call site is an authoritative `Call` block in `boot`'s CFG
//!    (seeded from `rom.header.entry_point` plus proven `osCreateThread` /
//!    semantic-callback entries), and its constant arguments are sliced ONLY
//!    over the single-entry dominating straight-line block chain ending at
//!    `call_pc` (never crossing merge leaders or branches). A direct submission
//!    may inherit arguments from a proven caller through a straight-line
//!    spill/reload prefix with a stack-preserving cache leaf. This says nothing
//!    about the post-submission continuation or completion.
//! 4. Transfer direction is `PiDmaDirection::ToRdram` (`OS_READ = 0`) and the
//!    device address normalizes into a 4-byte-aligned cartridge ROM interval
//!    inside `rom.bytes` (rejecting IPL3 `< 0x1000`, SRAM/FlashRAM
//!    `0x0500_0000..0x1000_0000`, and PIF `>= 0x1fc0_0000`).
//! 5. Destination RDRAM span `[va_start, va_end)` is a valid direct-mapped
//!    physical span within the 8 MiB N64 RDRAM window (`<= 0x0080_0000`),
//!    strictly disjoint in physical RDRAM from `boot` and from every other
//!    distinct constant `ToRdram` DMA candidate (overlapping shared-slot
//!    overlays remain withheld for catalog-bound generation topology).
//! 6. Executable corroboration: at least one authoritative transfer (direct
//!    call/jump or exhaustive resolved indirect call) from `boot` or an
//!    already-admitted `BootPiDma` bank lands at a 4-byte-aligned VA inside
//!    `[va_start, va_end)`.
//! 7. Clean decode across ALL incoming roots (including roots discovered in
//!    later fixed-point rounds): `resolve::build_cfg_value_set_closed` produces
//!    at least one proven basic block with no `InvalidInstruction`,
//!    `MissingDelaySlot`, `RanOffEnd`, `SelfReferentialBranch`, prohibited
//!    control transfer in a delay slot, `rejected_transfer_targets`, or
//!    `unsupported_delay_entries`.

use super::BOOT_BANK;
use crate::cfg::{BlockTerminator, Cfg, WordClass};
use crate::facts::{BankAddr, Fact, FactDb, ProofState, RomAddressSpace};
use crate::hardware_address::direct_mapped_physical_span;
use crate::host_bindings::{
    discover_pi_start_dma_host_binding, discover_recv_mesg_host_binding,
    discover_start_thread_host_binding,
};
use crate::loaders::VirtualAddress;
use crate::pi_dma::{
    infer_pi_start_dma_wrappers_with_context, normalize_cart_rom_device_address,
    slice_load_request_calls, slice_os_pi_start_dma_calls, DmaWrapperContext, PiDmaDirection,
};
use crate::resolve::build_cfg_value_set_closed;
use crate::rom::NormalizedRom;
use crate::snapshot::derive_boot_authority_roots;
use fn64_cpu_runtime::decoder::decode;
use std::collections::{BTreeMap, BTreeSet};

const RDRAM_WINDOW_BYTES: u32 = 0x0080_0000;
const MAX_BOOT_PI_DMA_BANKS: usize = 64;
const MAX_CORROBORATION_ROUNDS: usize = MAX_BOOT_PI_DMA_BANKS + 1;
const MAX_DOMINATING_SLICE_WORDS: u32 = 64;

/// Summary returned by [`scan_boot_pi_dma_banks`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BootPiDmaReport {
    pub wrappers_verified: usize,
    pub candidate_loads: usize,
    pub overlapping_candidates_withheld: usize,
    pub admitted_banks: usize,
    /// Verified wrappers that relied on the recognized-`osStartThread`
    /// running-thread trust.
    pub thread_global_trust_wrappers: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CandidateSource {
    DirectPiStartDma {
        call_pc: u32,
        os_pi_start_dma: u32,
    },
    VerifiedWrapper {
        call_pc: u32,
        wrapper_va: u32,
        os_pi_start_dma: u32,
        chunked: bool,
        size_is_end: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct CandidateKey {
    va_start: u32,
    va_end: u32,
    rom_start: u32,
    rom_end: u32,
}

#[derive(Debug, Clone)]
struct CandidateLoad {
    key: CandidateKey,
    phys_start: u32,
    phys_end: u32,
    sources: Vec<CandidateSource>,
}

fn spans_overlap(a_start: u32, a_end: u32, b_start: u32, b_end: u32) -> bool {
    a_start < b_end && b_start < a_end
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

/// Precomputed CFG dominance index over `boot` so every DMA call slice is
/// restricted strictly to instructions that unconditionally dominate `call_pc`.
struct DominatingChainIndex<'a> {
    cfg: &'a Cfg,
    /// Map from `call_pc` to the index of the `BasicBlock` whose `Call`
    /// terminator sits at `call_pc` (with delay slot at `call_pc + 4`).
    call_blocks: BTreeMap<u32, usize>,
    /// Block starts that have an external entry (hardware/thread roots or
    /// delay-alias continuations) and therefore cannot be crossed backward.
    external_entries: BTreeSet<u32>,
    /// Incoming CFG edges into each block start: `(pred_block_idx, straight_cont)`
    /// where `straight_cont` is `true` only for contiguous `Fallthrough` or
    /// direct `Call` return continuations (`pred.end_va == succ_start`).
    in_edges: BTreeMap<u32, Vec<(usize, bool)>>,
}

impl<'a> DominatingChainIndex<'a> {
    fn build(cfg: &'a Cfg, boot_roots: &[u32]) -> Self {
        let mut call_blocks = BTreeMap::new();
        let mut external_entries: BTreeSet<u32> = boot_roots.iter().copied().collect();
        external_entries.extend(cfg.proven_roots.iter().copied());
        for alias in &cfg.plain_delay_entry_aliases {
            external_entries.insert(alias.entry_va);
            external_entries.insert(alias.continuation_va);
        }
        let mut in_edges: BTreeMap<u32, Vec<(usize, bool)>> = BTreeMap::new();

        for (block_idx, block) in cfg.blocks.iter().enumerate() {
            match &block.terminator {
                BlockTerminator::Fallthrough { next } => {
                    in_edges
                        .entry(*next)
                        .or_default()
                        .push((block_idx, *next == block.end_va));
                }
                BlockTerminator::Call { target, next } => {
                    if let Some(call_pc) = block.end_va.checked_sub(8) {
                        if cfg.word_class.get(&call_pc) == Some(&WordClass::ProvenCode)
                            && cfg.word_class.get(&(call_pc + 4)) == Some(&WordClass::ProvenCode)
                        {
                            call_blocks.insert(call_pc, block_idx);
                        }
                    }
                    in_edges.entry(*target).or_default().push((block_idx, false));
                    in_edges
                        .entry(*next)
                        .or_default()
                        .push((block_idx, *next == block.end_va));
                }
                BlockTerminator::Tail { target }
                | BlockTerminator::UnconditionalBranch { target } => {
                    in_edges.entry(*target).or_default().push((block_idx, false));
                }
                BlockTerminator::UntakenBranch { fallthrough, .. } => {
                    in_edges
                        .entry(*fallthrough)
                        .or_default()
                        .push((block_idx, false));
                }
                BlockTerminator::Branch {
                    target,
                    fallthrough,
                    ..
                }
                | BlockTerminator::BranchLikely {
                    target,
                    fallthrough,
                    ..
                } => {
                    in_edges.entry(*target).or_default().push((block_idx, false));
                    in_edges
                        .entry(*fallthrough)
                        .or_default()
                        .push((block_idx, false));
                }
                BlockTerminator::ResolvedIndirect { targets, via_call } => {
                    for &target in targets {
                        in_edges.entry(target).or_default().push((block_idx, false));
                    }
                    if *via_call {
                        in_edges
                            .entry(block.end_va)
                            .or_default()
                            .push((block_idx, false));
                    }
                }
                BlockTerminator::Indirect { via_call: true } => {
                    in_edges
                        .entry(block.end_va)
                        .or_default()
                        .push((block_idx, false));
                }
                BlockTerminator::Return
                | BlockTerminator::Indirect { via_call: false }
                | BlockTerminator::Eret
                | BlockTerminator::Trap
                | BlockTerminator::InvalidInstruction { .. }
                | BlockTerminator::MissingDelaySlot { .. }
                | BlockTerminator::ProhibitedDelaySlot { .. }
                | BlockTerminator::RanOffEnd
                | BlockTerminator::DataFence { .. }
                | BlockTerminator::SelfReferentialBranch { .. } => {}
            }
        }

        Self {
            cfg,
            call_blocks,
            external_entries,
            in_edges,
        }
    }

    /// Return all authoritative `Call` PCs in `boot` targeting `callee_va`,
    /// paired with their contiguous dominating straight-line slice `[start_va, end_va)`.
    fn dominating_calls_to(&self, callee_va: u32) -> Vec<(u32, u32, u32)> {
        let mut out = Vec::new();
        for (&call_pc, &block_idx) in &self.call_blocks {
            let block = &self.cfg.blocks[block_idx];
            if !matches!(block.terminator, BlockTerminator::Call { target, .. } if target == callee_va)
            {
                continue;
            }
            let slice_end = block.end_va;
            let mut slice_start = block.start_va;
            let mut visited = BTreeSet::from([block_idx]);
            loop {
                if self.external_entries.contains(&slice_start) {
                    break;
                }
                let Some(preds) = self.in_edges.get(&slice_start) else {
                    break;
                };
                if preds.len() != 1 {
                    break;
                }
                let (pred_idx, is_straight_cont) = preds[0];
                if !is_straight_cont || !visited.insert(pred_idx) {
                    break;
                }
                let pred = &self.cfg.blocks[pred_idx];
                if pred.end_va != slice_start {
                    break;
                }
                let words = slice_end.saturating_sub(pred.start_va) / 4;
                if words > MAX_DOMINATING_SLICE_WORDS + 2 {
                    break;
                }
                slice_start = pred.start_va;
            }
            out.push((call_pc, slice_start, slice_end));
        }
        out
    }
}

fn collect_authoritative_outgoing_targets(
    cfg: &Cfg,
    bank_va_start: u32,
    bank_va_end: u32,
    out: &mut BTreeSet<u32>,
) {
    let mut record = |target: u32| {
        if target.is_multiple_of(4) && !(bank_va_start <= target && target < bank_va_end) {
            out.insert(target);
        }
    };
    for block in &cfg.blocks {
        match &block.terminator {
            BlockTerminator::Call { target, .. }
            | BlockTerminator::Tail { target }
            | BlockTerminator::UnconditionalBranch { target }
            | BlockTerminator::Branch { target, .. }
            | BlockTerminator::BranchLikely { target, .. } => record(*target),
            BlockTerminator::ResolvedIndirect {
                targets,
                via_call: true,
            } => {
                for &target in targets {
                    record(target);
                }
            }
            _ => {}
        }
    }
}

fn bank_cfg_decodes_cleanly(cfg: &Cfg, bank_bytes: &[u8], va_start: u32) -> bool {
    if cfg.blocks.is_empty()
        || !cfg.rejected_transfer_targets.is_empty()
        || !cfg.unsupported_delay_entries.is_empty()
    {
        return false;
    }
    for block in &cfg.blocks {
        match block.terminator {
            BlockTerminator::InvalidInstruction { .. }
            | BlockTerminator::MissingDelaySlot { .. }
            | BlockTerminator::ProhibitedDelaySlot { .. }
            | BlockTerminator::RanOffEnd
            | BlockTerminator::SelfReferentialBranch { .. } => return false,
            BlockTerminator::Call { .. }
            | BlockTerminator::Tail { .. }
            | BlockTerminator::UnconditionalBranch { .. }
            | BlockTerminator::UntakenBranch { .. }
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

mod pairing;
pub use pairing::{diagnose_boot_pi_dma_pairs, BootPiDmaPairs};

struct IneligibleWrite {
    phys_start: u32,
    phys_end: u32,
    va_start: u32,
    rom_span: Option<(u32, u32)>,
    source: CandidateSource,
}

struct BootScan {
    boot_va_start: u32,
    boot_va_end: u32,
    boot_words: Vec<u32>,
    boot_roots: Vec<u32>,
    cfg: Cfg,
    all_candidates: Vec<CandidateLoad>,
    ineligible: Vec<IneligibleWrite>,
    potential_writes: usize,
    report: BootPiDmaReport,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum ScanUnavailable {
    BootMapping,
    BootEntry,
    PiBinding,
    BootRoots,
    RomLength,
}

fn collect_boot_loads(rom: &NormalizedRom, db: &FactDb) -> Result<BootScan, ScanUnavailable> {
    let mut report = BootPiDmaReport::default();
    let Some((boot_rom_start, boot_rom_end, boot_va_start, boot_va_end)) = proven_boot_mapping(db)
    else {
        return Err(ScanUnavailable::BootMapping);
    };
    let Some(boot_phys) = direct_mapped_physical_span(boot_va_start, boot_va_end) else {
        return Err(ScanUnavailable::BootMapping);
    };
    let Some(boot_bytes) = rom
        .bytes
        .get(boot_rom_start as usize..boot_rom_end as usize)
    else {
        return Err(ScanUnavailable::BootMapping);
    };
    if !boot_bytes.len().is_multiple_of(4) {
        return Err(ScanUnavailable::BootMapping);
    }
    let entry_point = rom.header.entry_point;
    if !entry_point.is_multiple_of(4)
        || !(boot_va_start <= entry_point && entry_point < boot_va_end)
    {
        return Err(ScanUnavailable::BootEntry);
    }

    let boot_words: Vec<u32> = boot_bytes
        .chunks_exact(4)
        .map(|chunk| u32::from_be_bytes(chunk.try_into().expect("four-byte word")))
        .collect();

    let Ok(Some(pi_binding)) = discover_pi_start_dma_host_binding(&boot_words, boot_va_start)
    else {
        return Err(ScanUnavailable::PiBinding);
    };
    let os_pi_start_dma = pi_binding.vram;
    if !(boot_va_start <= os_pi_start_dma && os_pi_start_dma < boot_va_end) {
        return Err(ScanUnavailable::PiBinding);
    }

    let Some(boot_roots) =
        derive_boot_authority_roots(boot_bytes, boot_va_start, boot_va_end, entry_point)
    else {
        return Err(ScanUnavailable::BootRoots);
    };
    let boot_closure = build_cfg_value_set_closed(BOOT_BANK, boot_bytes, boot_va_start, &boot_roots);
    let dom_index = DominatingChainIndex::build(&boot_closure.cfg, &boot_roots);

    let rom_len = u32::try_from(rom.bytes.len()).map_err(|_| ScanUnavailable::RomLength)?;

    let mut candidates = BTreeMap::<CandidateKey, CandidateLoad>::new();
    // Retain physical RDRAM destination spans of ALL known `ToRdram` loads
    // whose source or alignment makes them ineligible (including boot-overlapping,
    // header `<0x1000`, SRAM/FlashRAM, or unaligned loads) so any eligible bank
    // whose physical destination they touch is still withheld.
    let mut ineligible = Vec::new();
    let mut record_candidate =
        |dev_addr: Option<u32>, byte_len: u32, va_start: u32, source: CandidateSource| {
            let Some(va_end) = va_start.checked_add(byte_len) else {
                return;
            };
            let Some(phys) = direct_mapped_physical_span(va_start, va_end) else {
                return;
            };
            if phys.end > RDRAM_WINDOW_BYTES {
                return;
            }
            let rom_span = dev_addr.and_then(|dev| {
                normalize_cart_rom_device_address(dev, byte_len, rom_len)
            });
            let Some((rom_start, rom_end)) = rom_span.filter(|_| {
                va_start.is_multiple_of(4)
                    && !spans_overlap(phys.start, phys.end, boot_phys.start, boot_phys.end)
            }) else {
                ineligible.push(IneligibleWrite {
                    phys_start: phys.start,
                    phys_end: phys.end,
                    va_start,
                    rom_span,
                    source,
                });
                return;
            };
            let key = CandidateKey {
                va_start,
                va_end,
                rom_start,
                rom_end,
            };
            candidates
                .entry(key)
                .or_insert_with(|| CandidateLoad {
                    key,
                    phys_start: phys.start,
                    phys_end: phys.end,
                    sources: Vec::new(),
                })
                .sources
                .push(source);
        };

    let os_recv_mesg = discover_recv_mesg_host_binding(&boot_words, boot_va_start)
        .ok()
        .flatten()
        .map(|b| b.vram)
        .filter(|&va| boot_va_start <= va && va < boot_va_end)
        .map(VirtualAddress::new);
    let os_start_thread = discover_start_thread_host_binding(&boot_words, boot_va_start)
        .ok()
        .flatten()
        .map(|b| b.vram)
        .filter(|&va| boot_va_start <= va && va < boot_va_end)
        .map(VirtualAddress::new);
    let wrappers = infer_pi_start_dma_wrappers_with_context(
        &boot_words,
        boot_va_start,
        VirtualAddress::new(os_pi_start_dma),
        DmaWrapperContext {
            os_recv_mesg,
            os_start_thread,
        },
    );
    report.wrappers_verified = wrappers.len();
    report.thread_global_trust_wrappers = wrappers
        .iter()
        .filter(|wrapper| wrapper.relies_on_thread_global_trust)
        .count();
    let summarized: BTreeSet<_> = wrappers
        .iter()
        .map(|wrapper| wrapper.nested_dma_call_pc)
        .collect();

    let mut potential_writes = 0;
    // Direct `osPiStartDma` calls: slice each call ONLY within its dominating
    // straight-line block chain so incoming branch edges cannot skip argument
    // setup (e.g. an `OS_WRITE` path bypassing `direction = 0`).
    for (call_pc, slice_start, slice_end) in dom_index.dominating_calls_to(os_pi_start_dma) {
        potential_writes += 1;
        let start_idx = ((slice_start - boot_va_start) / 4) as usize;
        let end_idx = ((slice_end - boot_va_start) / 4) as usize;
        let Some(subslice) = boot_words.get(start_idx..end_idx) else {
            continue;
        };
        // At a proven direct call, incoming argument spills can establish
        // submission even when the continuation has no full wrapper proof.
        // Never promote that site to wrapper or completion evidence.
        if !summarized.contains(&call_pc)
            && crate::host_bindings::spills_read_arguments(subslice, boot_va_start, &boot_words)
                .is_some()
        {
            let callers = dom_index.dominating_calls_to(slice_start);
            potential_writes += callers.len().saturating_sub(1);
            for (caller, start, end) in callers {
                let first = ((start - boot_va_start) / 4) as usize;
                let past = ((end - boot_va_start) / 4) as usize;
                let Some(incoming) = boot_words.get(first..past) else {
                    continue;
                };
                let Ok(args) = slice_load_request_calls(
                    incoming,
                    VirtualAddress::new(start),
                    VirtualAddress::new(slice_start),
                    RDRAM_WINDOW_BYTES,
                    5,
                    4,
                    6,
                ) else {
                    continue;
                };
                for args in args.into_iter().filter(|args| args.call_pc.get() == caller) {
                    let (Some(dram), Some(size)) =
                        (args.dram_pointer.proven(), args.byte_count.proven())
                    else {
                        continue;
                    };
                    record_candidate(
                        args.device_address.proven().map(|dev| dev.get()),
                        size.get(),
                        dram.get(),
                        CandidateSource::DirectPiStartDma {
                            call_pc,
                            os_pi_start_dma,
                        },
                    );
                }
            }
            continue;
        }
        let Ok(direct_slices) = slice_os_pi_start_dma_calls(
            subslice,
            VirtualAddress::new(slice_start),
            VirtualAddress::new(os_pi_start_dma),
            RDRAM_WINDOW_BYTES,
        ) else {
            continue;
        };
        for slice in direct_slices {
            if slice.call_pc.get() != call_pc {
                continue;
            }
            if slice.direction.proven() == Some(&PiDmaDirection::FromRdram) {
                potential_writes -= 1;
            }
            if slice.direction.proven() != Some(&PiDmaDirection::ToRdram) {
                continue;
            }
            let (Some(dram_ptr), Some(byte_count)) =
                (slice.dram_pointer.proven(), slice.byte_count.proven())
            else {
                continue;
            };
            record_candidate(
                slice.device_address.proven().map(|d| d.get()),
                byte_count.get(),
                dram_ptr.get(),
                CandidateSource::DirectPiStartDma {
                    call_pc,
                    os_pi_start_dma,
                },
            );
        }
    }

    for wrapper in wrappers {
        if boot_closure.cfg.word_class.get(&wrapper.entry_va) != Some(&WordClass::ProvenCode) {
            continue;
        }
        for (call_pc, slice_start, slice_end) in dom_index.dominating_calls_to(wrapper.entry_va) {
            potential_writes += 1;
            let start_idx = ((slice_start - boot_va_start) / 4) as usize;
            let end_idx = ((slice_end - boot_va_start) / 4) as usize;
            let Some(subslice) = boot_words.get(start_idx..end_idx) else {
                continue;
            };
            let Ok(slices) = slice_load_request_calls(
                subslice,
                VirtualAddress::new(slice_start),
                VirtualAddress::new(wrapper.entry_va),
                RDRAM_WINDOW_BYTES,
                wrapper.dram_register,
                wrapper.device_register,
                wrapper.size_register,
            ) else {
                continue;
            };
            for slice in slices {
                if slice.call_pc.get() != call_pc {
                    continue;
                }
                // For `size_is_end` wrappers, `slice.byte_count` holds the raw
                // exclusive ROM end address (e.g. `0x1010_1000`), NOT a byte
                // count, so `slice.rdram_address` (and therefore `candidate()`)
                // rejects it as overflowing RDRAM. Read the raw proven operands
                // directly and subtract `raw_dev` before validating RDRAM bounds
                // inside `record_candidate`.
                let (Some(dram_ptr), Some(raw_size)) =
                    (slice.dram_pointer.proven(), slice.byte_count.proven())
                else {
                    continue;
                };
                let (dev_addr, byte_len) = if wrapper.size_is_end {
                    let Some(dev) = slice.device_address.proven() else {
                        continue;
                    };
                    let Some(len) = raw_size.get().checked_sub(dev.get()) else {
                        continue;
                    };
                    (Some(dev.get()), len)
                } else {
                    (
                        slice.device_address.proven().map(|d| d.get()),
                        raw_size.get(),
                    )
                };
                record_candidate(
                    dev_addr,
                    byte_len,
                    dram_ptr.get(),
                    CandidateSource::VerifiedWrapper {
                        call_pc,
                        wrapper_va: wrapper.entry_va,
                        os_pi_start_dma,
                        chunked: wrapper.chunked,
                        size_is_end: wrapper.size_is_end,
                    },
                );
            }
        }
    }

    let all_candidates: Vec<CandidateLoad> = candidates.into_values().collect();
    report.candidate_loads = all_candidates.len();
    Ok(BootScan {
        boot_va_start,
        boot_va_end,
        boot_words,
        boot_roots,
        cfg: boot_closure.cfg,
        potential_writes,
        all_candidates,
        ineligible,
        report,
    })
}

/// Recover non-overlapping, executable-corroborated physical code banks loaded
/// from `boot` via constant `osPiStartDma` or verified 1-level wrapper calls.
pub fn scan_boot_pi_dma_banks(rom: &NormalizedRom, db: &mut FactDb) -> BootPiDmaReport {
    let Ok(BootScan {
        boot_va_start,
        boot_va_end,
        cfg,
        all_candidates,
        ineligible,
        mut report,
        ..
    }) = collect_boot_loads(rom, db)
    else {
        return BootPiDmaReport::default();
    };
    if all_candidates.is_empty() {
        return report;
    }

    // Withhold any candidate whose physical RDRAM span overlaps another
    // distinct constant `ToRdram` load — including any ineligible `ToRdram`
    // load (header/SRAM/unaligned/boot-overlapping) whose known destination
    // overlaps this candidate.
    let mut non_overlapping = Vec::new();
    for (idx, candidate) in all_candidates.iter().enumerate() {
        let overlaps_other = all_candidates.iter().enumerate().any(|(other_idx, other)| {
            other_idx != idx
                && spans_overlap(
                    candidate.phys_start,
                    candidate.phys_end,
                    other.phys_start,
                    other.phys_end,
                )
        }) || ineligible.iter().any(|other| {
            spans_overlap(
                candidate.phys_start,
                candidate.phys_end,
                other.phys_start,
                other.phys_end,
            )
        });
        if overlaps_other {
            report.overlapping_candidates_withheld += 1;
        } else {
            non_overlapping.push(candidate.clone());
        }
    }
    if non_overlapping.is_empty() {
        return report;
    }

    let final_admitted = corroborate_non_overlapping_candidates(
        rom,
        &cfg,
        boot_va_start,
        boot_va_end,
        &non_overlapping,
        MAX_CORROBORATION_ROUNDS,
    );

    for (bank_ordinal, (idx, seeds)) in final_admitted.into_iter().enumerate() {
        let candidate = &non_overlapping[idx];
        let bank_name = format!("boot_pidma_{bank_ordinal}");
        let first_seed = *seeds.iter().next().expect("admitted bank has >= 1 seed");
        let source_summary = match &candidate.sources[0] {
            CandidateSource::DirectPiStartDma {
                call_pc,
                os_pi_start_dma,
            } => format!(
                "direct osPiStartDma (0x{os_pi_start_dma:08x}) at boot 0x{call_pc:08x}"
            ),
            CandidateSource::VerifiedWrapper {
                call_pc,
                wrapper_va,
                os_pi_start_dma,
                chunked,
                size_is_end,
            } => format!(
                "CFG-verified {} wrapper 0x{wrapper_va:08x} (size_is_end={size_is_end}, osPiStartDma=0x{os_pi_start_dma:08x}) at boot 0x{call_pc:08x}",
                if *chunked { "chunked" } else { "1-shot" },
            ),
        };
        let evidence_fact = db.insert(Fact::Evidence {
            subject: BankAddr::new(&bank_name, candidate.key.va_start),
            note: format!(
                "{source_summary}: ROM [0x{:x},0x{:x}) -> VA [0x{:08x},0x{:08x}) corroborated by {} authoritative target(s) (first 0x{first_seed:08x})",
                candidate.key.rom_start,
                candidate.key.rom_end,
                candidate.key.va_start,
                candidate.key.va_end,
                seeds.len(),
            ),
        });
        let mapping_fact = db.insert(Fact::RomMapping {
            bank: bank_name.clone(),
            rom_space: RomAddressSpace::Physical,
            rom_start: candidate.key.rom_start,
            rom_end: candidate.key.rom_end,
            va_start: candidate.key.va_start,
            va_end: candidate.key.va_end,
        });
        db.conclude(
            format!("bank:{bank_name}"),
            ProofState::Proven,
            vec![evidence_fact, mapping_fact],
            "boot_pi_dma_corroborated_physical_bank",
        )
        .expect("first conclusion for boot_pidma bank");
        report.admitted_banks += 1;
    }

    report
}

/// Bounded fixed-point executable corroboration starting from `boot`'s
/// authoritative outgoing transfers. Whenever a previously admitted bank
/// receives new incoming roots from another bank in a later round, it is
/// re-decoded with the full union of its roots; if that re-decode fails,
/// the bank is poisoned and the fixed point restarts so no downstream bank
/// inherits authority from a rejected bank.
///
/// Publication strictly requires convergence (`!changed` within `max_rounds`):
/// if the round budget is exhausted while new targets are still arriving,
/// returns an empty map (fail closed) rather than publishing unvalidated banks.
fn corroborate_non_overlapping_candidates(
    rom: &NormalizedRom,
    boot_cfg: &Cfg,
    boot_va_start: u32,
    boot_va_end: u32,
    non_overlapping: &[CandidateLoad],
    max_rounds: usize,
) -> BTreeMap<usize, BTreeSet<u32>> {
    let mut poisoned_indices = BTreeSet::new();

    for _restart in 0..=non_overlapping.len() {
        let mut outgoing_targets = BTreeSet::new();
        collect_authoritative_outgoing_targets(
            boot_cfg,
            boot_va_start,
            boot_va_end,
            &mut outgoing_targets,
        );
        let mut admitted_seed_roots: BTreeMap<usize, BTreeSet<u32>> = BTreeMap::new();
        let mut needs_restart = false;
        let mut converged = false;

        for _round in 0..max_rounds {
            let mut changed = false;
            for (idx, candidate) in non_overlapping.iter().enumerate() {
                if poisoned_indices.contains(&idx) {
                    continue;
                }
                if !admitted_seed_roots.contains_key(&idx)
                    && admitted_seed_roots.len() >= MAX_BOOT_PI_DMA_BANKS
                {
                    continue;
                }
                let seeds: BTreeSet<u32> = outgoing_targets
                    .range(candidate.key.va_start..candidate.key.va_end)
                    .copied()
                    .collect();
                if seeds.is_empty() || admitted_seed_roots.get(&idx) == Some(&seeds) {
                    continue;
                }
                let Some(bank_bytes) = rom
                    .bytes
                    .get(candidate.key.rom_start as usize..candidate.key.rom_end as usize)
                else {
                    poisoned_indices.insert(idx);
                    if admitted_seed_roots.contains_key(&idx) {
                        needs_restart = true;
                        break;
                    }
                    continue;
                };
                let seed_vec: Vec<u32> = seeds.iter().copied().collect();
                let probe_name = format!("boot_pidma_probe_{idx}");
                let closure = build_cfg_value_set_closed(
                    &probe_name,
                    bank_bytes,
                    candidate.key.va_start,
                    &seed_vec,
                );
                if !bank_cfg_decodes_cleanly(&closure.cfg, bank_bytes, candidate.key.va_start) {
                    poisoned_indices.insert(idx);
                    if admitted_seed_roots.contains_key(&idx) {
                        needs_restart = true;
                        break;
                    }
                    continue;
                }
                collect_authoritative_outgoing_targets(
                    &closure.cfg,
                    candidate.key.va_start,
                    candidate.key.va_end,
                    &mut outgoing_targets,
                );
                admitted_seed_roots.insert(idx, seeds);
                changed = true;
            }
            if needs_restart {
                break;
            }
            if !changed {
                converged = true;
                break;
            }
        }

        if needs_restart {
            continue;
        }
        return if converged {
            admitted_seed_roots
        } else {
            BTreeMap::new()
        };
    }

    BTreeMap::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rom::normalize;
    use fn64_cpu_runtime::decoder::Instruction;

    const BOOT_VA: u32 = 0x8000_0400;
    const BOOT_ROM_START: usize = 0x1000;
    const BOOT_LEN: usize = 0x4000;
    const NOP: u32 = 0;
    const JR_RA: u32 = 0x03e0_0008;
    /// SPECIAL3 opcode `0x1f`, undefined in MIPS-III (`Instruction::Unknown`).
    const UNDECODABLE_WORD: u32 = 0x7c00_0000;

    fn i_type(op: u32, rs: u32, rt: u32, imm: i16) -> u32 {
        (op << 26) | (rs << 21) | (rt << 16) | (imm as u16 as u32)
    }

    fn u_type(op: u32, rs: u32, rt: u32, imm: u16) -> u32 {
        (op << 26) | (rs << 21) | (rt << 16) | (imm as u32)
    }

    fn r_type(rs: u32, rt: u32, rd: u32, funct: u32) -> u32 {
        (rs << 21) | (rt << 16) | (rd << 11) | funct
    }

    fn jal(target: u32) -> u32 {
        (0x03 << 26) | ((target >> 2) & 0x03ff_ffff)
    }

    fn j(target: u32) -> u32 {
        (0x02 << 26) | ((target >> 2) & 0x03ff_ffff)
    }

    /// Clean-room recognized `osPiStartDma` body matching `host_bindings::io`.
    fn pi_start_dma_body(callee_va: u32) -> Vec<u32> {
        let mut words = vec![
            i_type(0x09, 29, 29, -48),
            i_type(0x0f, 0, 9, -32000),
            i_type(0x23, 9, 9, 16),
            i_type(0x2b, 29, 31, 44),
            i_type(0x05, 9, 0, 3),
            NOP,
            NOP,
            i_type(0x09, 0, 2, -1),
            i_type(0x05, 6, 0, 2),
            i_type(0x09, 0, 8, 12),
            i_type(0x09, 0, 8, 11),
            i_type(0x29, 4, 8, 0),
            i_type(0x28, 4, 5, 2),
            i_type(0x28, 4, 0, 3),
            i_type(0x23, 29, 8, 72),
            i_type(0x2b, 4, 8, 4),
            i_type(0x23, 29, 8, 64),
            i_type(0x2b, 4, 8, 8),
            i_type(0x2b, 4, 7, 12),
            i_type(0x23, 29, 8, 68),
            i_type(0x2b, 4, 8, 16),
            jal(callee_va),
            NOP,
            i_type(0x23, 29, 31, 44),
            JR_RA,
            i_type(0x09, 29, 29, 48),
        ];
        words[6] = i_type(0x04, 0, 0, (words.len() - 10) as i16);
        words
    }

    fn emit_const32(out: &mut Vec<u32>, reg: u32, val: u32) {
        out.push(u_type(0x0f, 0, reg, (val >> 16) as u16));
        out.push(u_type(0x0d, reg, reg, (val & 0xffff) as u16));
    }

    fn write_words(buf: &mut [u8], rom_off: usize, words: &[u32]) {
        for (i, &w) in words.iter().enumerate() {
            buf[rom_off + i * 4..rom_off + (i + 1) * 4].copy_from_slice(&w.to_be_bytes());
        }
    }

    fn build_rom_with_proven_boot(
        boot_words: &[u32],
        segments: &[(usize, &[u32])],
    ) -> (NormalizedRom, FactDb) {
        let mut buf = vec![0u8; 0x20_0000];
        buf[0..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
        buf[8..12].copy_from_slice(&BOOT_VA.to_be_bytes());
        buf[0x20..0x24].copy_from_slice(b"BDMA");
        buf[0x3b..0x3f].copy_from_slice(b"NBDE");
        write_words(&mut buf, BOOT_ROM_START, boot_words);
        for &(off, words) in segments {
            write_words(&mut buf, off, words);
        }
        let rom = normalize(&buf).expect("valid synthetic z64");
        let mut db = FactDb::new();
        let mapping = db.insert(Fact::RomMapping {
            bank: BOOT_BANK.to_string(),
            rom_space: RomAddressSpace::Physical,
            rom_start: BOOT_ROM_START as u32,
            rom_end: (BOOT_ROM_START + BOOT_LEN) as u32,
            va_start: BOOT_VA,
            va_end: BOOT_VA + BOOT_LEN as u32,
        });
        db.conclude(
            "bank:boot",
            ProofState::Proven,
            vec![mapping],
            "test_proven_boot",
        )
        .expect("conclude boot");
        (rom, db)
    }

    fn install_wrapper(boot: &mut [u32], wrapper_off: usize, pi_off: usize) {
        let pi = BOOT_VA + pi_off as u32 * 4;
        let body = [
            i_type(0x09, 29, 29, -0x20),
            i_type(0x2b, 29, 31, 0x1c),
            r_type(4, 0, 7, 0x21),
            i_type(0x2b, 29, 6, 0x14),
            i_type(0x2b, 29, 5, 0x10),
            jal(pi),
            r_type(0, 0, 6, 0x21),
            i_type(0x23, 29, 31, 0x1c),
            JR_RA,
            i_type(0x09, 29, 29, 0x20),
        ];
        boot[wrapper_off..wrapper_off + body.len()].copy_from_slice(&body);
        let pi_body = pi_start_dma_body(pi + 0x100);
        boot[pi_off..pi_off + pi_body.len()].copy_from_slice(&pi_body);
        boot[pi_off + 0x40] = JR_RA;
    }

    pub(super) fn shared_slot_fixture(edit: impl FnOnce(&mut Vec<u32>)) -> (NormalizedRom, FactDb) {
        let wrapper = BOOT_VA + 0x600;
        let mut boot = vec![NOP; BOOT_LEN / 4];
        let mut entry = Vec::new();
        for (src, len, displacement) in [
            (0x0010_2000, 0x1000, 0),
            (0x0010_0000, 0x0800, 0x40),
            (0x0010_2000, 0x1000, 0x80),
        ] {
            emit_const32(&mut entry, 4, src);
            emit_const32(&mut entry, 5, 0x8020_0000);
            entry.push(jal(wrapper));
            entry.push(u_type(0x0d, 0, 6, len));
            entry.push(jal(0x8020_0000 + displacement));
            entry.push(NOP);
        }
        edit(&mut entry);
        entry.extend([JR_RA, NOP]);
        boot[..entry.len()].copy_from_slice(&entry);
        install_wrapper(&mut boot, 0x180, 0x200);
        build_rom_with_proven_boot(&boot, &[])
    }

    fn spilled_pi_submission() -> Vec<u32> {
        let mut boot = vec![NOP; BOOT_LEN / 4];
        let addr = |i: usize| BOOT_VA + i as u32 * 4;
        let mut caller = Vec::new();
        emit_const32(&mut caller, 4, 0x0010_2000);
        emit_const32(&mut caller, 5, 0x8020_0000);
        emit_const32(&mut caller, 9, 0x0010_2030);
        caller.extend([
            jal(addr(64)),
            r_type(9, 4, 6, 0x23),
            jal(0x8020_0000),
            NOP,
            JR_RA,
            NOP,
        ]);
        boot[..caller.len()].copy_from_slice(&caller);
        let submit = [
            i_type(9, 29, 29, -64),
            i_type(43, 29, 31, 32),
            i_type(43, 29, 4, 64),
            i_type(43, 29, 5, 68),
            i_type(43, 29, 6, 72),
            r_type(5, 0, 4, 0x25),
            jal(addr(128)),
            r_type(6, 0, 5, 0x25),
            i_type(35, 29, 7, 64),
            i_type(35, 29, 8, 68),
            i_type(35, 29, 9, 72),
            u_type(15, 0, 10, 0x8003),
            i_type(43, 29, 10, 24),
            i_type(9, 29, 4, 40),
            r_type(0, 0, 5, 0x25),
            r_type(0, 0, 6, 0x25),
            i_type(43, 29, 8, 16),
            jal(addr(256)),
            i_type(43, 29, 9, 20),
            r_type(12, 0, 0, 8),
            NOP,
        ];
        boot[64..64 + submit.len()].copy_from_slice(&submit);
        boot[128..134].copy_from_slice(&[
            i_type(4, 5, 0, 3),
            NOP,
            i_type(47, 4, 17, 0),
            NOP,
            JR_RA,
            NOP,
        ]);
        let pi = pi_start_dma_body(addr(384));
        boot[256..256 + pi.len()].copy_from_slice(&pi);
        boot[384] = JR_RA;
        boot
    }

    fn scan_submission(image: &[u32]) -> BootPiDmaReport {
        let (rom, mut db) = build_rom_with_proven_boot(image, &[(0x10_2000, &[JR_RA, NOP])]);
        scan_boot_pi_dma_banks(&rom, &mut db)
    }

    #[test]
    fn compact_pi_submission_retains_overlapping_writes() {
        for (offset, size, candidates) in [(4, 0x30, 2), (8, 0x2f, 1)] {
            let mut boot = spilled_pi_submission();
            let mut second = Vec::new();
            emit_const32(&mut second, 4, 0x0010_3000);
            emit_const32(&mut second, 5, 0x8020_0000 + offset);
            second.extend([boot[6], i_type(9, 0, 6, size)]);
            boot.copy_within(8..12, 8 + second.len());
            boot[8..8 + second.len()].copy_from_slice(&second);

            let report = scan_submission(&boot);
            assert_eq!(report.wrappers_verified, 0);
            assert_eq!(report.admitted_banks, 0, "overlap at +{offset}");
            assert_eq!(report.candidate_loads, candidates);
            assert_eq!(report.overlapping_candidates_withheld, candidates);
        }
    }

    #[test]
    fn checked_pi_submission_proves_spills_only_through_preserving_cache_leaf() {
        let boot = spilled_pi_submission();
        let valid = scan_submission(&boot);
        assert_eq!(valid.wrappers_verified, 0);
        assert_eq!(valid.admitted_banks, 1);
        for (index, word) in [
            (7, NOP),
            (64 + 7, NOP),
            (64 + 10, i_type(35, 29, 9, 68)),
            (64 + 15, i_type(9, 0, 6, 1)),
            (64 + 18, i_type(43, 29, 8, 20)),
            (129, i_type(43, 29, 0, 68)),
            (130, i_type(43, 29, 0, 72)),
            (133, i_type(9, 29, 29, 8)),
        ] {
            let mut broken = boot.clone();
            broken[index] = word;
            assert_eq!(scan_submission(&broken).admitted_banks, 0, "mutation at {index}");
        }
    }

    #[test]
    fn admits_direct_kseg1_pidma_bank_corroborated_by_boot_call() {
        let pi_off_words = 0x200usize;
        let pi_va = BOOT_VA + (pi_off_words as u32) * 4;
        let pi_callee_va = pi_va + 0x100;

        let mut boot = vec![NOP; BOOT_LEN / 4];
        let mut entry = Vec::new();
        entry.push(i_type(0x09, 29, 29, -0x30));
        emit_const32(&mut entry, 6, 0);
        emit_const32(&mut entry, 7, 0xb010_0000);
        emit_const32(&mut entry, 8, 0x8020_0000);
        entry.push(i_type(0x2b, 29, 8, 0x10));
        emit_const32(&mut entry, 9, 0x1000);
        entry.push(i_type(0x2b, 29, 9, 0x14));
        entry.push(jal(pi_va));
        entry.push(NOP);
        entry.push(jal(0x8020_0000));
        entry.push(NOP);
        entry.push(JR_RA);
        entry.push(i_type(0x09, 29, 29, 0x30));

        boot[..entry.len()].copy_from_slice(&entry);
        let pi_body = pi_start_dma_body(pi_callee_va);
        boot[pi_off_words..pi_off_words + pi_body.len()].copy_from_slice(&pi_body);
        boot[pi_off_words + 0x40] = JR_RA;

        let target_fn = [JR_RA, NOP];
        let (rom, mut db) = build_rom_with_proven_boot(&boot, &[(0x10_0000, &target_fn)]);

        let report = scan_boot_pi_dma_banks(&rom, &mut db);
        assert_eq!(report.candidate_loads, 1);
        assert_eq!(report.overlapping_candidates_withheld, 0);
        assert_eq!(report.admitted_banks, 1);
        let mappings = db.proven_rom_mappings();
        assert_eq!(mappings.len(), 2);
        assert!(mappings.iter().any(|f| matches!(
            f,
            Fact::RomMapping {
                bank,
                rom_space: RomAddressSpace::Physical,
                rom_start: 0x10_0000,
                rom_end: 0x10_1000,
                va_start: 0x8020_0000,
                va_end: 0x8020_1000,
            } if bank == "boot_pidma_0"
        )));
    }

    #[test]
    fn admits_verified_wrapper_and_enforces_all_soundness_rejections() {
        assert!(matches!(
            decode(UNDECODABLE_WORD),
            Instruction::Unknown { .. }
        ));

        let wrapper_off = 0x180usize;
        let wrapper_va = BOOT_VA + (wrapper_off as u32) * 4;
        let pi_off = 0x200usize;
        let pi_va = BOOT_VA + (pi_off as u32) * 4;

        let mut boot = vec![NOP; BOOT_LEN / 4];
        let mut entry = Vec::new();
        entry.push(i_type(0x09, 29, 29, -0x30));

        // 1. Valid verified wrapper load (ROM 0x10_0000 -> VA 0x8020_0000)
        emit_const32(&mut entry, 4, 0x0010_0000);
        emit_const32(&mut entry, 5, 0x8020_0000);
        emit_const32(&mut entry, 6, 0x1000);
        entry.push(jal(wrapper_va));
        entry.push(NOP);

        // 2. Data-only load (ROM 0x10_2000 -> VA 0x8022_0000, never targeted)
        emit_const32(&mut entry, 4, 0x0010_2000);
        emit_const32(&mut entry, 5, 0x8022_0000);
        emit_const32(&mut entry, 6, 0x1000);
        entry.push(jal(wrapper_va));
        entry.push(NOP);

        // 3. Direct FromRdram write (direction = 1)
        emit_const32(&mut entry, 6, 1);
        emit_const32(&mut entry, 7, 0x0010_4000);
        emit_const32(&mut entry, 8, 0x8024_0000);
        entry.push(i_type(0x2b, 29, 8, 0x10));
        emit_const32(&mut entry, 9, 0x1000);
        entry.push(i_type(0x2b, 29, 9, 0x14));
        entry.push(jal(pi_va));
        entry.push(NOP);

        // 4. SRAM/FlashRAM device address 0x0800_0000
        emit_const32(&mut entry, 4, 0x0800_0000);
        emit_const32(&mut entry, 5, 0x8026_0000);
        emit_const32(&mut entry, 6, 0x1000);
        entry.push(jal(wrapper_va));
        entry.push(NOP);

        // 5. KSEG1 alias overlapping boot (0xa000_0400 -> physical 0x0000_0400)
        emit_const32(&mut entry, 4, 0x0010_6000);
        emit_const32(&mut entry, 5, 0xa000_0400);
        emit_const32(&mut entry, 6, 0x1000);
        entry.push(jal(wrapper_va));
        entry.push(NOP);

        // 6. Overlapping shared-slot siblings at 0x8028_0000 -> both withheld
        emit_const32(&mut entry, 4, 0x0010_8000);
        emit_const32(&mut entry, 5, 0x8028_0000);
        emit_const32(&mut entry, 6, 0x1000);
        entry.push(jal(wrapper_va));
        entry.push(NOP);
        emit_const32(&mut entry, 4, 0x0010_a000);
        emit_const32(&mut entry, 5, 0x8028_0000);
        emit_const32(&mut entry, 6, 0x2000);
        entry.push(jal(wrapper_va));
        entry.push(NOP);

        // 7. Targeted bank with genuinely undecodable MIPS-III instruction
        emit_const32(&mut entry, 4, 0x0010_e000);
        emit_const32(&mut entry, 5, 0x802a_0000);
        emit_const32(&mut entry, 6, 0x1000);
        entry.push(jal(wrapper_va));
        entry.push(NOP);

        entry.push(jal(0x8020_0000));
        entry.push(NOP);
        entry.push(jal(0x8024_0000));
        entry.push(NOP);
        entry.push(jal(0x8026_0000));
        entry.push(NOP);
        entry.push(jal(0x8028_0000));
        entry.push(NOP);
        entry.push(jal(0x802a_0000));
        entry.push(NOP);
        entry.push(JR_RA);
        entry.push(i_type(0x09, 29, 29, 0x30));

        boot[..entry.len()].copy_from_slice(&entry);

        install_wrapper(&mut boot, wrapper_off, pi_off);

        let valid_fn = [JR_RA, NOP];
        let invalid_fn = [UNDECODABLE_WORD, NOP];
        let (rom, mut db) = build_rom_with_proven_boot(
            &boot,
            &[
                (0x10_0000, &valid_fn),
                (0x10_4000, &valid_fn),
                (0x10_8000, &valid_fn),
                (0x10_a000, &valid_fn),
                (0x10_e000, &invalid_fn),
            ],
        );

        let report = scan_boot_pi_dma_banks(&rom, &mut db);
        assert_eq!(report.wrappers_verified, 1);
        assert_eq!(report.candidate_loads, 5);
        assert_eq!(report.overlapping_candidates_withheld, 2);
        assert_eq!(report.admitted_banks, 1);
        let mappings = db.proven_rom_mappings();
        assert_eq!(mappings.len(), 2);
        assert!(mappings.iter().any(|f| matches!(
            f,
            Fact::RomMapping {
                bank,
                rom_start: 0x10_0000,
                rom_end: 0x10_1000,
                va_start: 0x8020_0000,
                va_end: 0x8020_1000,
                ..
            } if bank == "boot_pidma_0"
        )));
    }

    #[test]
    fn rejects_non_dominating_branch_bypassing_direction_argument() {
        let pi_off = 0x200usize;
        let pi_va = BOOT_VA + (pi_off as u32) * 4;
        let pi_callee_va = pi_va + 0x100;

        // Set `$a2 = 1` (OS_WRITE), branch over `addiu $a2, $zero, 0`, then set
        // the remaining DMA operands at the merge block and call `osPiStartDma`.
        // Because the merge block has 2 predecessors, the dominating-chain
        // slicer must NOT read the skipped `$a2 = 0` assignment.
        let mut boot = vec![NOP; BOOT_LEN / 4];
        let mut entry = Vec::new();
        entry.push(i_type(0x09, 29, 29, -0x30)); // 0
        entry.push(i_type(0x09, 0, 6, 1)); // 1: $a2 = 1 (OS_WRITE)
        entry.push(i_type(0x05, 4, 0, 2)); // 2: bne $a0, $zero, +2 (lands at 5!)
        entry.push(NOP); // 3: delay
        entry.push(i_type(0x09, 0, 6, 0)); // 4: skipped on taken path: $a2 = 0
        // Merge block at index 5:
        emit_const32(&mut entry, 7, 0x0010_0000);
        emit_const32(&mut entry, 8, 0x8020_0000);
        entry.push(i_type(0x2b, 29, 8, 0x10));
        emit_const32(&mut entry, 9, 0x1000);
        entry.push(i_type(0x2b, 29, 9, 0x14));
        entry.push(jal(pi_va));
        entry.push(NOP);
        entry.push(jal(0x8020_0000));
        entry.push(NOP);
        entry.push(JR_RA);
        entry.push(i_type(0x09, 29, 29, 0x30));

        boot[..entry.len()].copy_from_slice(&entry);
        let pi_body = pi_start_dma_body(pi_callee_va);
        boot[pi_off..pi_off + pi_body.len()].copy_from_slice(&pi_body);
        boot[pi_off + 0x40] = JR_RA;

        let valid_fn = [JR_RA, NOP];
        let (rom, mut db) = build_rom_with_proven_boot(&boot, &[(0x10_0000, &valid_fn)]);

        let report = scan_boot_pi_dma_banks(&rom, &mut db);
        assert_eq!(report.candidate_loads, 0);
        assert_eq!(report.admitted_banks, 0);
    }

    #[test]
    fn end_address_wrapper_participates_in_overlap_detection_with_pi_dom1_addresses() {
        let wrapper_off = 0x180usize;
        let wrapper_va = BOOT_VA + (wrapper_off as u32) * 4;
        let pi_off = 0x200usize;
        let pi_va = BOOT_VA + (pi_off as u32) * 4;
        let pi_callee_va = pi_va + 0x100;

        // Two overlapping loads to `0x8020_0000` via an end-address wrapper
        // passing raw `PI_DOM1_ADDR2` (`0x1010_0000..0x1010_1000` and
        // `0x1010_2000..0x1010_4000`). Previously `slice.candidate()` rejected
        // raw end `0x1010_1000` as overflowing 8 MiB RDRAM, allowing a sibling
        // load into the same slot to slip past overlap withholding.
        let mut boot = vec![NOP; BOOT_LEN / 4];
        let mut entry = Vec::new();
        entry.push(i_type(0x09, 29, 29, -0x30));
        emit_const32(&mut entry, 4, 0x8020_0000); // dram
        emit_const32(&mut entry, 5, 0x1010_0000); // rom_start (PI_DOM1_ADDR2)
        emit_const32(&mut entry, 6, 0x1010_1000); // rom_end
        entry.push(jal(wrapper_va));
        entry.push(NOP);
        emit_const32(&mut entry, 4, 0x8020_0000); // overlapping dram!
        emit_const32(&mut entry, 5, 0x1010_2000);
        emit_const32(&mut entry, 6, 0x1010_4000);
        entry.push(jal(wrapper_va));
        entry.push(NOP);
        entry.push(jal(0x8020_0000));
        entry.push(NOP);
        entry.push(JR_RA);
        entry.push(i_type(0x09, 29, 29, 0x30));

        boot[..entry.len()].copy_from_slice(&entry);

        // End-address wrapper: dma(dram=$a0, rom_start=$a1, rom_end=$a2)
        let wrapper = [
            i_type(0x09, 29, 29, -0x20),
            i_type(0x2b, 29, 31, 0x1c),
            r_type(6, 5, 8, 0x23), // subu $t0, $a2, $a1
            i_type(0x2b, 29, 4, 0x10),
            i_type(0x2b, 29, 8, 0x14),
            r_type(5, 0, 7, 0x21),
            r_type(0, 0, 6, 0x21),
            jal(pi_va),
            NOP,
            i_type(0x23, 29, 31, 0x1c),
            JR_RA,
            i_type(0x09, 29, 29, 0x20),
        ];
        boot[wrapper_off..wrapper_off + wrapper.len()].copy_from_slice(&wrapper);

        let pi_body = pi_start_dma_body(pi_callee_va);
        boot[pi_off..pi_off + pi_body.len()].copy_from_slice(&pi_body);
        boot[pi_off + 0x40] = JR_RA;

        let valid_fn = [JR_RA, NOP];
        let (rom, mut db) =
            build_rom_with_proven_boot(&boot, &[(0x10_0000, &valid_fn), (0x10_2000, &valid_fn)]);

        let report = scan_boot_pi_dma_banks(&rom, &mut db);
        assert_eq!(report.wrappers_verified, 1);
        assert_eq!(report.candidate_loads, 2);
        assert_eq!(report.overlapping_candidates_withheld, 2);
        assert_eq!(report.admitted_banks, 0);
    }

    #[test]
    fn rejects_bank_with_rejected_transfer_target_and_rechecks_later_incoming_roots() {
        let pi_off = 0x200usize;
        let pi_va = BOOT_VA + (pi_off as u32) * 4;
        let pi_callee_va = pi_va + 0x100;

        let mut boot = vec![NOP; BOOT_LEN / 4];
        let mut entry = Vec::new();
        entry.push(i_type(0x09, 29, 29, -0x30));

        // Bank C (0x8024_0000): jumps directly into consecutive control transfers
        // (`rejected_transfer_targets` non-empty -> must be rejected!).
        emit_const32(&mut entry, 6, 0);
        emit_const32(&mut entry, 7, 0x0010_0000);
        emit_const32(&mut entry, 8, 0x8024_0000);
        entry.push(i_type(0x2b, 29, 8, 0x10));
        emit_const32(&mut entry, 9, 0x1000);
        entry.push(i_type(0x2b, 29, 9, 0x14));
        entry.push(jal(pi_va));
        entry.push(NOP);

        // Bank A (0x8020_0000): root 0x8020_0000 is clean and calls Bank B
        // (0x8022_0000); Bank B calls a second root 0x8020_0020 inside Bank A
        // which contains UNDECODABLE_WORD! Re-checking Bank A with the new root
        // must poison Bank A and restart so NEITHER Bank A nor Bank B (which was
        // only reachable via Bank A) is admitted.
        emit_const32(&mut entry, 6, 0);
        emit_const32(&mut entry, 7, 0x0010_2000);
        emit_const32(&mut entry, 8, 0x8020_0000);
        entry.push(i_type(0x2b, 29, 8, 0x10));
        emit_const32(&mut entry, 9, 0x1000);
        entry.push(i_type(0x2b, 29, 9, 0x14));
        entry.push(jal(pi_va));
        entry.push(NOP);

        emit_const32(&mut entry, 6, 0);
        emit_const32(&mut entry, 7, 0x0010_4000);
        emit_const32(&mut entry, 8, 0x8022_0000);
        entry.push(i_type(0x2b, 29, 8, 0x10));
        emit_const32(&mut entry, 9, 0x1000);
        entry.push(i_type(0x2b, 29, 9, 0x14));
        entry.push(jal(pi_va));
        entry.push(NOP);

        entry.push(jal(0x8024_0000)); // calls Bank C
        entry.push(NOP);
        entry.push(jal(0x8020_0000)); // calls Bank A -> Bank B -> invalid Bank A root
        entry.push(NOP);
        entry.push(JR_RA);
        entry.push(i_type(0x09, 29, 29, 0x30));

        boot[..entry.len()].copy_from_slice(&entry);
        let pi_body = pi_start_dma_body(pi_callee_va);
        boot[pi_off..pi_off + pi_body.len()].copy_from_slice(&pi_body);
        boot[pi_off + 0x40] = JR_RA;

        // Bank C: j 0x8024_0010; nop; ...; 0x8024_0010: jr $ra; jr $ra (control in delay!)
        let bank_c = [j(0x8024_0010), NOP, NOP, NOP, JR_RA, JR_RA];
        // Bank A: 0x8020_0000 calls 0x8022_0000 cleanly; 0x8020_0020 is undecodable
        let bank_a = [
            jal(0x8022_0000),
            NOP,
            JR_RA,
            NOP,
            NOP,
            NOP,
            NOP,
            NOP,
            UNDECODABLE_WORD,
            NOP,
        ];
        // Bank B: 0x8022_0000 calls 0x8020_0020 (poisoned second root in Bank A)
        let bank_b = [jal(0x8020_0020), NOP, JR_RA, NOP];

        let (rom, mut db) = build_rom_with_proven_boot(
            &boot,
            &[
                (0x10_0000, &bank_c),
                (0x10_2000, &bank_a),
                (0x10_4000, &bank_b),
            ],
        );

        let report = scan_boot_pi_dma_banks(&rom, &mut db);
        assert_eq!(report.candidate_loads, 3);
        assert_eq!(report.admitted_banks, 0);
    }

    #[test]
    fn boot_overlapping_load_withholds_straddled_eligible_bank_and_sc_clobbers_direct_direction() {
        let pi_off = 0x200usize;
        let pi_va = BOOT_VA + (pi_off as u32) * 4;
        let pi_callee_va = pi_va + 0x100;

        // 1a. Header-source load (`0x1000_0000`, ineligible source!) writing into
        // `0x8020_0000` must STILL withhold the eligible `0x8020_0000` candidate!
        for straddle_dev in [0x0000_1000u32, 0x1000_0000u32] {
            let mut boot = vec![NOP; BOOT_LEN / 4];
            let mut entry = Vec::new();
            entry.push(i_type(0x09, 29, 29, -0x30));
            // Straddling / ineligible-source load overlapping `0x8020_0000`
            emit_const32(&mut entry, 6, 0);
            emit_const32(&mut entry, 7, straddle_dev);
            emit_const32(&mut entry, 8, 0x8000_3400);
            entry.push(i_type(0x2b, 29, 8, 0x10));
            emit_const32(&mut entry, 9, 0x001f_d400);
            entry.push(i_type(0x2b, 29, 9, 0x14));
            entry.push(jal(pi_va));
            entry.push(NOP);
            // Eligible bank at 0x8020_0000..0x8020_1000 (overlapped!)
            emit_const32(&mut entry, 6, 0);
            emit_const32(&mut entry, 7, 0x0010_0000);
            emit_const32(&mut entry, 8, 0x8020_0000);
            entry.push(i_type(0x2b, 29, 8, 0x10));
            emit_const32(&mut entry, 9, 0x1000);
            entry.push(i_type(0x2b, 29, 9, 0x14));
            entry.push(jal(pi_va));
            entry.push(NOP);
            // Separate direct call at 0x8022_0000 whose `$a2 = 0` is clobbered by `sc $a2`
            emit_const32(&mut entry, 6, 0);
            entry.push(i_type(0x38, 29, 6, 0));
            emit_const32(&mut entry, 7, 0x0010_2000);
            emit_const32(&mut entry, 8, 0x8022_0000);
            entry.push(i_type(0x2b, 29, 8, 0x10));
            emit_const32(&mut entry, 9, 0x1000);
            entry.push(i_type(0x2b, 29, 9, 0x14));
            entry.push(jal(pi_va));
            entry.push(NOP);
            entry.push(jal(0x8020_0000));
            entry.push(NOP);
            entry.push(jal(0x8022_0000));
            entry.push(NOP);
            entry.push(JR_RA);
            entry.push(i_type(0x09, 29, 29, 0x30));

            boot[..entry.len()].copy_from_slice(&entry);
            let pi_body = pi_start_dma_body(pi_callee_va);
            boot[pi_off..pi_off + pi_body.len()].copy_from_slice(&pi_body);
            boot[pi_off + 0x40] = JR_RA;

            let valid_fn = [JR_RA, NOP];
            let (rom, mut db) =
                build_rom_with_proven_boot(&boot, &[(0x10_0000, &valid_fn), (0x10_2000, &valid_fn)]);

            let report = scan_boot_pi_dma_banks(&rom, &mut db);
            assert_eq!(report.candidate_loads, 1);
            assert_eq!(report.overlapping_candidates_withheld, 1);
            assert_eq!(report.admitted_banks, 0);
        }
    }

    #[test]
    fn non_converging_corroboration_round_limit_fails_closed() {
        // Descending-VA chain: boot -> Bank B (0x8022_0000) -> Bank A (0x8020_0000),
        // with `max_rounds = 2`: round 0 admits B, round 1 admits A (changed=true),
        // exhausting `max_rounds` before convergence check -> must publish 0 banks!
        let mut boot = vec![NOP; BOOT_LEN / 4];
        boot[0] = jal(0x8022_0000);
        boot[1] = NOP;
        boot[2] = JR_RA;
        boot[3] = NOP;
        let bank_a = [JR_RA, NOP];
        let bank_b = [jal(0x8020_0000), NOP, JR_RA, NOP];
        let (rom, _db) =
            build_rom_with_proven_boot(&boot, &[(0x10_0000, &bank_a), (0x10_2000, &bank_b)]);
        let boot_bytes = &rom.bytes[BOOT_ROM_START..BOOT_ROM_START + BOOT_LEN];
        let boot_closure =
            build_cfg_value_set_closed(BOOT_BANK, boot_bytes, BOOT_VA, &[BOOT_VA]);

        let candidates = vec![
            CandidateLoad {
                key: CandidateKey {
                    va_start: 0x8020_0000,
                    va_end: 0x8020_1000,
                    rom_start: 0x10_0000,
                    rom_end: 0x10_1000,
                },
                phys_start: 0x0020_0000,
                phys_end: 0x0020_1000,
                sources: Vec::new(),
            },
            CandidateLoad {
                key: CandidateKey {
                    va_start: 0x8022_0000,
                    va_end: 0x8022_1000,
                    rom_start: 0x10_2000,
                    rom_end: 0x10_3000,
                },
                phys_start: 0x0022_0000,
                phys_end: 0x0022_1000,
                sources: Vec::new(),
            },
        ];

        // With max_rounds=2: round 0 admits idx=1 (B), round 1 admits idx=0 (A)
        // with changed=true -> non-converged -> fail closed (0 banks).
        let unconv = corroborate_non_overlapping_candidates(
            &rom,
            &boot_closure.cfg,
            BOOT_VA,
            BOOT_VA + BOOT_LEN as u32,
            &candidates,
            2,
        );
        assert!(
            unconv.is_empty(),
            "exhausting round limit before convergence must fail closed"
        );

        // With max_rounds=3: round 2 observes changed=false -> converged -> both admitted.
        let conv = corroborate_non_overlapping_candidates(
            &rom,
            &boot_closure.cfg,
            BOOT_VA,
            BOOT_VA + BOOT_LEN as u32,
            &candidates,
            3,
        );
        assert_eq!(conv.len(), 2);
    }
}

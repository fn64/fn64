//! Mechanical recovery of non-overlapping physical code banks loaded directly
//! from the proven IPL3 `boot` bank via legacy `osPiStartDma` (types 11/12),
//! extended `osEPiStartDma` (types 15/16, with proven `osCartRomInit` handle /
//! single-writer `gCartHandle` slot), or CFG-verified `OS_READ` wrappers.
//!
//! Every admitted bank must clear all seven soundness gates:
//! 1. `bank:boot` is `Proven` in `db` with a physical `RomMapping`.
//! 2. `discover_pi_start_dma_host_binding` and/or
//!    `discover_epi_start_dma_host_binding` uniquely recognizes the PI DMA
//!    entry in `boot` (ambiguous matches fail closed). For `osEPiStartDma`,
//!    Cartridge-ROM admission additionally requires a uniquely recognized
//!    `osCartRomInit` (`PI_DOMAIN1`, `baseAddress = 0xB000_0000 | 0x1000_0000`)
//!    and either its direct handle VA or a single-writer `gCartHandle` slot.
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

use super::boot_tail::{
    cfg_blocks_decode_cleanly, cfg_decodes_cleanly, validate_static_boot_tail_trim_with_rom_spans,
    BootRomSpan, OverlaySlice,
};
use super::BOOT_BANK;
use crate::cfg::{BlockTerminator, Cfg, WordClass};
use crate::facts::{BankAddr, Fact, FactDb, ProofState, RomAddressSpace};
use crate::hardware_address::direct_mapped_physical_span;
use crate::host_bindings::{
    discover_cart_rom_init_binding, discover_epi_start_dma_host_binding,
    discover_pi_start_dma_host_binding, discover_recv_mesg_host_binding,
    discover_start_thread_host_binding,
};
use crate::loaders::VirtualAddress;
use crate::overlay_recipe::{OverlayLoadRecipeV1, OVERLAY_RECIPE_SCHEMA_V1};
use crate::pi_dma::{
    discover_proven_cart_handles, infer_epi_start_dma_wrappers,
    infer_pi_start_dma_wrappers_with_context, is_proven_cart_handle_at_call,
    normalize_cart_rom_device_address, slice_load_request_calls, slice_os_epi_start_dma_calls,
    slice_os_pi_start_dma_calls, slice_pointer_arg_calls, DmaWrapperContext, EpiDirectionSource,
    EpiHandleSource, EpiParamSlot, PiDmaDirection, ProvenCartHandles,
};
use crate::resolve::build_cfg_value_set_closed;
use crate::rom::NormalizedRom;
use crate::snapshot::derive_boot_authority_roots;
use fn64_cpu_runtime::decoder::decode;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

const RDRAM_WINDOW_BYTES: u32 = 0x0080_0000;
const MAX_BOOT_PI_DMA_BANKS: usize = 64;
const MAX_CORROBORATION_ROUNDS: usize = MAX_BOOT_PI_DMA_BANKS + 1;
const MAX_DOMINATING_SLICE_WORDS: u32 = 64;

/// Guarded overlay metadata emitted when constant `boot_pi_dma` transfers
/// target `boot`'s unexecuted stale tail (possibly sharing a slot), requiring
/// trimmed `boot` composition through `GenerationTopologyV1` +
/// `BackedPrecompiledGenerationCatalogV1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootPiDmaTailOverlays {
    /// Verified exclusive VA end of resident `boot` after trimming its
    /// unexecuted stale tail (`boot_va_start < boot_trim_va_end < boot_va_end`).
    pub boot_trim_va_end: u32,
    /// Flat load-only recipes paired with each admitted `boot_pidma_*` bank name.
    pub recipes: Vec<(String, OverlayLoadRecipeV1)>,
}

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
    DirectEPiStartDma {
        call_pc: u32,
        os_epi_start_dma: u32,
    },
    VerifiedEPiWrapper {
        call_pc: u32,
        wrapper_va: u32,
        os_epi_start_dma: u32,
        two_level_target: Option<u32>,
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
                    link,
                } => {
                    in_edges.entry(*target).or_default().push((block_idx, false));
                    // A non-link, non-likely conditional branch's contiguous
                    // fallthrough executes the delay slot on the not-taken edge
                    // and dominates the successor whenever it is the sole
                    // predecessor (matching `pi_dma::ordinary_branch_skips_call`).
                    let straight_fallthrough =
                        !*link && *fallthrough == block.end_va && *target != *fallthrough;
                    in_edges
                        .entry(*fallthrough)
                        .or_default()
                        .push((block_idx, straight_fallthrough));
                }
                BlockTerminator::BranchLikely {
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
        self.dominating_calls_to_inner(callee_va, None)
    }

    /// Variant of [`Self::dominating_calls_to`] for register-argument wrapper
    /// calls that additionally steps across a single-entry natural loop header
    /// into its contiguous preheader when:
    /// 1. At least one direct `Call` lies strictly between the loop header and
    ///    `call_pc` (so `pi_dma::slice_state_at_call` wipes every caller-saved
    ///    register and preserves only o32 callee-saved registers),
    /// 2. No instruction between the loop header and `call_pc` loads from or
    ///    materializes `$sp`, so preheader stack slots cannot leak across the
    ///    loop header, and
    /// 3. Standard backward natural-loop BFS proves the header dominates the
    ///    entire loop body, which contains no indirect calls and no writes to
    ///    any o32 callee-saved register (`$s0..$s7`, `$gp`, `$sp`, `$fp`).
    fn dominating_calls_to_with_loop_invariants(
        &self,
        callee_va: u32,
        boot_words: &[u32],
        boot_va_start: u32,
    ) -> Vec<(u32, u32, u32)> {
        self.dominating_calls_to_inner(callee_va, Some((boot_words, boot_va_start)))
    }

    fn dominating_calls_to_inner(
        &self,
        callee_va: u32,
        loop_invariant_ctx: Option<(&[u32], u32)>,
    ) -> Vec<(u32, u32, u32)> {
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
            let mut seen_intervening_call = false;
            loop {
                if self.external_entries.contains(&slice_start) {
                    break;
                }
                let Some(preds) = self.in_edges.get(&slice_start) else {
                    break;
                };
                let next_pred_idx = if preds.len() == 1 {
                    let (pred_idx, is_straight_cont) = preds[0];
                    if !is_straight_cont || visited.contains(&pred_idx) {
                        break;
                    }
                    pred_idx
                } else if let Some((boot_words, boot_va_start)) = loop_invariant_ctx {
                    if !seen_intervening_call {
                        break;
                    }
                    let Some(preheader_idx) = self.natural_loop_invariant_preheader(
                        slice_start,
                        slice_end,
                        preds,
                        &visited,
                        boot_words,
                        boot_va_start,
                    ) else {
                        break;
                    };
                    preheader_idx
                } else {
                    break;
                };
                let pred = &self.cfg.blocks[next_pred_idx];
                if pred.end_va != slice_start {
                    break;
                }
                let words = slice_end.saturating_sub(pred.start_va) / 4;
                if words > MAX_DOMINATING_SLICE_WORDS + 2 {
                    break;
                }
                visited.insert(next_pred_idx);
                if matches!(pred.terminator, BlockTerminator::Call { .. }) {
                    seen_intervening_call = true;
                }
                slice_start = pred.start_va;
            }
            out.push((call_pc, slice_start, slice_end));
        }
        out
    }

    fn natural_loop_invariant_preheader(
        &self,
        header_va: u32,
        slice_end: u32,
        header_preds: &[(usize, bool)],
        visited: &BTreeSet<usize>,
        boot_words: &[u32],
        boot_va_start: u32,
    ) -> Option<usize> {
        const MAX_LOOP_BLOCKS: usize = 256;

        let mut forward_preheaders = Vec::new();
        let mut backedge_preds = Vec::new();
        for &(pred_idx, is_straight_cont) in header_preds {
            let pred = &self.cfg.blocks[pred_idx];
            if pred.end_va == header_va && pred.start_va < header_va && is_straight_cont {
                forward_preheaders.push(pred_idx);
            } else if pred.start_va >= header_va {
                backedge_preds.push(pred_idx);
            } else {
                return None;
            }
        }
        if forward_preheaders.len() != 1 || backedge_preds.is_empty() {
            return None;
        }
        let preheader_idx = forward_preheaders[0];
        if visited.contains(&preheader_idx) {
            return None;
        }

        // Ensure no instruction in `[header_va, slice_end)` loads from or
        // materializes `$sp`, so preheader stack slots cannot leak across `header_va`.
        let h_start_idx = header_va.checked_sub(boot_va_start)? as usize / 4;
        let h_end_idx = slice_end.checked_sub(boot_va_start)? as usize / 4;
        let slice_in_loop = boot_words.get(h_start_idx..h_end_idx)?;
        if slice_in_loop.iter().any(|&w| reads_or_escapes_sp(w)) {
            return None;
        }

        // Standard natural-loop backward BFS from all backedge predecessors,
        // stopping at `header_va`. Every non-header block in the loop must be
        // strictly dominated by `header_va` (no external entry and no incoming
        // edge from outside the loop).
        let header_idx = self
            .cfg
            .blocks
            .iter()
            .position(|b| b.start_va == header_va)?;
        let mut loop_blocks = BTreeSet::from([header_idx]);
        let mut worklist = Vec::new();
        for b in backedge_preds {
            if loop_blocks.insert(b) {
                worklist.push(b);
            }
        }
        while let Some(cur_idx) = worklist.pop() {
            if loop_blocks.len() > MAX_LOOP_BLOCKS {
                return None;
            }
            let cur = &self.cfg.blocks[cur_idx];
            if cur.start_va < header_va || self.external_entries.contains(&cur.start_va) {
                return None;
            }
            let cur_preds = self.in_edges.get(&cur.start_va)?;
            if cur_preds.is_empty() {
                return None;
            }
            for &(p_idx, _) in cur_preds {
                if p_idx == preheader_idx {
                    return None;
                }
                if loop_blocks.insert(p_idx) {
                    worklist.push(p_idx);
                }
            }
        }

        // Verify every block in the closed natural loop contains no indirect
        // call and writes no o32 callee-saved register (`$s0..$s7`, `$gp`, `$sp`, `$fp`).
        for &blk_idx in &loop_blocks {
            let blk = &self.cfg.blocks[blk_idx];
            if matches!(
                blk.terminator,
                BlockTerminator::Indirect { via_call: true }
                    | BlockTerminator::ResolvedIndirect { via_call: true, .. }
            ) {
                return None;
            }
            let b_start = blk.start_va.checked_sub(boot_va_start)? as usize / 4;
            let b_end = blk.end_va.checked_sub(boot_va_start)? as usize / 4;
            let blk_words = boot_words.get(b_start..b_end)?;
            if blk_words.iter().any(|&w| writes_o32_callee_saved_gpr(w)) {
                return None;
            }
        }

        Some(preheader_idx)
    }

    /// Build the straight-line instruction words dominating `call_pc` from
    /// `[slice_start, slice_end)`, additionally prepending a single-predecessor
    /// non-contiguous taken-branch/jump dominator block (omitting the branch/jump
    /// opcode itself while preserving its executed delay slot) when `slice_start`
    /// has no external entry and exactly one CFG predecessor.
    fn dominating_slice_words(
        &self,
        call_pc: u32,
        slice_start: u32,
        slice_end: u32,
        boot_words: &[u32],
        boot_va_start: u32,
    ) -> Option<(u32, Vec<u32>)> {
        let start_idx = ((slice_start.checked_sub(boot_va_start)?) / 4) as usize;
        let end_idx = ((slice_end.checked_sub(boot_va_start)?) / 4) as usize;
        let tail = boot_words.get(start_idx..end_idx)?;
        if self.external_entries.contains(&slice_start) {
            return Some((slice_start, tail.to_vec()));
        }
        let Some(preds) = self.in_edges.get(&slice_start) else {
            return Some((slice_start, tail.to_vec()));
        };
        if preds.len() != 1 {
            return Some((slice_start, tail.to_vec()));
        }
        let (pred_idx, is_straight_cont) = preds[0];
        if is_straight_cont {
            return Some((slice_start, tail.to_vec()));
        }
        let pred = &self.cfg.blocks[pred_idx];
        let is_taken_edge = match &pred.terminator {
            BlockTerminator::Branch {
                target,
                link: false,
                ..
            }
            | BlockTerminator::BranchLikely {
                target,
                link: false,
                ..
            }
            | BlockTerminator::UnconditionalBranch { target }
            | BlockTerminator::Tail { target } => *target == slice_start,
            _ => false,
        };
        if !is_taken_edge || pred.end_va == slice_start || pred.end_va < pred.start_va + 8 {
            return Some((slice_start, tail.to_vec()));
        }
        let p_start = ((pred.start_va.checked_sub(boot_va_start)?) / 4) as usize;
        let p_end = ((pred.end_va.checked_sub(boot_va_start)?) / 4) as usize;
        let pred_words = boot_words.get(p_start..p_end)?;
        if pred_words.len() < 2 {
            return Some((slice_start, tail.to_vec()));
        }
        // Omit the branch/jump word at `pred_words.len() - 2` and retain the
        // delay slot at `pred_words.len() - 1` (which executes on every taken edge).
        let prepended_len = pred_words.len() - 1;
        let total_len = prepended_len + tail.len();
        if total_len > (MAX_DOMINATING_SLICE_WORDS as usize) + 2 {
            return Some((slice_start, tail.to_vec()));
        }
        let Some(synth_start) = slice_start.checked_sub((prepended_len as u32).wrapping_mul(4))
        else {
            return Some((slice_start, tail.to_vec()));
        };
        // Keep `call_pc` in the same 256 MiB jump region so `direct_jal_target`
        // resolves identically.
        if (synth_start & 0xf000_0000) != (call_pc & 0xf000_0000) {
            return Some((slice_start, tail.to_vec()));
        }
        let mut combined = Vec::with_capacity(total_len);
        combined.extend_from_slice(&pred_words[..pred_words.len() - 2]);
        combined.push(pred_words[pred_words.len() - 1]);
        combined.extend_from_slice(tail);
        Some((synth_start, combined))
    }
}

fn reads_or_escapes_sp(word: u32) -> bool {
    let op = word >> 26;
    let rs = ((word >> 21) & 0x1f) as u8;
    let rt = ((word >> 16) & 0x1f) as u8;
    let rd = ((word >> 11) & 0x1f) as u8;
    match op {
        // Loads via `$sp` (GPR, FPU, LL/LLD/LD).
        0x20..=0x27 | 0x30 | 0x31 | 0x34 | 0x35 | 0x37 => rs == 29,
        // Frame address materialization (`addiu/daddiu/addi/daddi $r, $sp, imm`).
        0x08 | 0x09 | 0x18 | 0x19 => rs == 29 && rt != 29,
        // Register arithmetic/move reading `$sp` into another register.
        0x00 => {
            matches!(word & 0x3f, 0x20..=0x27 | 0x2c..=0x2f)
                && (rs == 29 || rt == 29)
                && rd != 29
        }
        // Storing `$sp` itself into memory.
        0x28..=0x2f | 0x38..=0x3f => rt == 29,
        _ => false,
    }
}

fn writes_o32_callee_saved_gpr(word: u32) -> bool {
    let is_callee_saved = |reg: u8| matches!(reg, 16..=23 | 28 | 29 | 30);
    let op = word >> 26;
    let rs = ((word >> 21) & 0x1f) as u8;
    let rt = ((word >> 16) & 0x1f) as u8;
    let rd = ((word >> 11) & 0x1f) as u8;
    match op {
        0x00 => match word & 0x3f {
            0x08 | 0x0c | 0x0d | 0x0f | 0x11 | 0x13 | 0x18..=0x1f | 0x30..=0x37 => false,
            _ => is_callee_saved(rd),
        },
        0x01..=0x07 | 0x14..=0x17 => false,
        0x08..=0x0f | 0x18 | 0x19 | 0x20..=0x27 | 0x30 | 0x34 | 0x37 | 0x38 | 0x3c => {
            is_callee_saved(rt)
        }
        0x10..=0x13 => matches!(rs, 0x00 | 0x01 | 0x02) && is_callee_saved(rt),
        0x28..=0x2f | 0x31 | 0x35 | 0x39 | 0x3d | 0x3f => false,
        _ => true,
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

fn bank_cfg_decodes_cleanly(
    cfg: &Cfg,
    bank_bytes: &[u8],
    va_start: u32,
    seeds: &BTreeSet<u32>,
) -> bool {
    if !cfg_blocks_decode_cleanly(cfg, bank_bytes, va_start) {
        return false;
    }
    if !seeds
        .iter()
        .any(|&seed| entry_block_has_nonzero_word(cfg, bank_bytes, va_start, seed))
    {
        return false;
    }
    // Permit conservative `j`-target rejections ONLY when the target word is a
    // valid `lb`/`sb` instruction (`0x20`/`0x28`) rejected solely because its
    // encoding collides with the KSEG0/KSEG1 RDRAM pointer window checked by
    // `admissible_entry_word`. Genuine control-in-delay-slot or reserved-opcode
    // rejections remain strictly fatal.
    for rejection in &cfg.rejected_transfer_targets {
        let Some(offset) = rejection.target.checked_sub(va_start) else {
            return false;
        };
        let Some(word_bytes) = bank_bytes.get(offset as usize..offset as usize + 4) else {
            return false;
        };
        let word = u32::from_be_bytes(word_bytes.try_into().expect("four-byte word"));
        let op = word >> 26;
        let is_lb_or_sb_kseg_collision = (op == 0x20 || op == 0x28)
            && matches!(word >> 28, 0x8 | 0xa)
            && (word & 0x0fff_ffff) < 0x0080_0000;
        if !is_lb_or_sb_kseg_collision {
            return false;
        }
    }
    true
}

mod finite;
pub(crate) use finite::recover_finite_pi;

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
    boot_rom_start: u32,
    boot_rom_end: u32,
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
    let Some(entry_point) = fn64_runtime::Ipl3Build::identify(&rom.bytes)
        .checked_effective_boot_entry(rom.header.entry_point)
    else {
        return Err(ScanUnavailable::BootEntry);
    };
    if !entry_point.is_multiple_of(4)
        || !(boot_va_start <= entry_point && entry_point < boot_va_end)
    {
        return Err(ScanUnavailable::BootEntry);
    }

    let boot_words: Vec<u32> = boot_bytes
        .chunks_exact(4)
        .map(|chunk| u32::from_be_bytes(chunk.try_into().expect("four-byte word")))
        .collect();

    let os_pi_start_dma = match discover_pi_start_dma_host_binding(&boot_words, boot_va_start) {
        Ok(Some(binding)) if boot_va_start <= binding.vram && binding.vram < boot_va_end => {
            Some(binding.vram)
        }
        Ok(_) => None,
        Err(_) => return Err(ScanUnavailable::PiBinding),
    };
    let os_epi_start_dma = match discover_epi_start_dma_host_binding(&boot_words, boot_va_start) {
        Ok(Some(binding)) if boot_va_start <= binding.vram && binding.vram < boot_va_end => {
            Some(binding.vram)
        }
        Ok(_) => None,
        Err(_) => return Err(ScanUnavailable::PiBinding),
    };
    if os_pi_start_dma.is_none() && os_epi_start_dma.is_none() {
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

    let mut potential_writes = 0;

    if let Some(os_pi_start_dma) = os_pi_start_dma {
        let wrappers = infer_pi_start_dma_wrappers_with_context(
            &boot_words,
            boot_va_start,
            VirtualAddress::new(os_pi_start_dma),
            DmaWrapperContext {
                os_recv_mesg,
                os_start_thread,
            },
        );
        report.wrappers_verified += wrappers.len();
        report.thread_global_trust_wrappers += wrappers
            .iter()
            .filter(|wrapper| wrapper.relies_on_thread_global_trust)
            .count();
        let summarized: BTreeSet<_> = wrappers
            .iter()
            .map(|wrapper| wrapper.nested_dma_call_pc)
            .collect();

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
            for (call_pc, slice_start, slice_end) in dom_index
                .dominating_calls_to_with_loop_invariants(
                    wrapper.entry_va,
                    &boot_words,
                    boot_va_start,
                )
            {
                potential_writes += 1;
                let Some((eff_slice_start, slice_buf)) = dom_index.dominating_slice_words(
                    call_pc,
                    slice_start,
                    slice_end,
                    &boot_words,
                    boot_va_start,
                ) else {
                    continue;
                };
                let subslice = slice_buf.as_slice();
                let Ok(slices) = slice_load_request_calls(
                    subslice,
                    VirtualAddress::new(eff_slice_start),
                    VirtualAddress::new(wrapper.entry_va),
                    RDRAM_WINDOW_BYTES,
                    wrapper.dram_register,
                    wrapper.device_register,
                    wrapper.size_register,
                ) else {
                    continue;
                };
                let zero_arg_ok = match wrapper.required_zero_arg {
                    None => true,
                    Some(flag_reg) => slice_pointer_arg_calls(
                        subslice,
                        VirtualAddress::new(eff_slice_start),
                        VirtualAddress::new(wrapper.entry_va),
                        RDRAM_WINDOW_BYTES,
                        flag_reg,
                    )
                    .ok()
                    .is_some_and(|arg_slices| {
                        arg_slices.iter().any(|s| {
                            s.call_pc.get() == call_pc
                                && s.pointer.proven().is_some_and(|v| v.get() == 0)
                        })
                    }),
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
                    let (raw_dev_addr, byte_len) = if wrapper.size_is_end {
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
                    let align_ok = wrapper.required_align_mask == 0
                        || raw_dev_addr.is_some_and(|dev| {
                            ((dev | dram_ptr.get() | byte_len) & wrapper.required_align_mask) == 0
                        });
                    let dev_addr = (zero_arg_ok && align_ok).then_some(raw_dev_addr).flatten();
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
    }

    if let Some(os_epi_start_dma) = os_epi_start_dma {
        let cart_init_opt = match discover_cart_rom_init_binding(&boot_words, boot_va_start) {
            Ok(Some(cart_init)) => Some(cart_init),
            Ok(None) => crate::pi_dma::epi_wrappers::discover_sdk20h_cart_rom_init_binding(
                &boot_words,
                boot_va_start,
            ),
            Err(_) => None,
        };
        let proven_handles = match cart_init_opt {
            Some(cart_init)
                if boot_va_start <= cart_init.vram && cart_init.vram < boot_va_end =>
            {
                let init_call_pcs: Vec<u32> = dom_index
                    .dominating_calls_to(cart_init.vram)
                    .into_iter()
                    .map(|(call_pc, _, _)| call_pc)
                    .collect();
                discover_proven_cart_handles(&boot_words, boot_va_start, &init_call_pcs, &cart_init)
            }
            _ => ProvenCartHandles::default(),
        };

        let (epi_level1, epi_cart_wrappers) = infer_epi_start_dma_wrappers(
            &boot_words,
            boot_va_start,
            VirtualAddress::new(os_epi_start_dma),
            os_recv_mesg,
            &proven_handles,
        );
        report.wrappers_verified += epi_cart_wrappers.len();

        let proven_l1_entries: BTreeSet<u32> = epi_level1
            .iter()
            .filter(|w| {
                boot_closure.cfg.word_class.get(&w.entry_va) == Some(&WordClass::ProvenCode)
            })
            .map(|w| w.entry_va)
            .collect();
        let summarized_epi_calls: BTreeSet<u32> = epi_level1
            .iter()
            .filter(|w| proven_l1_entries.contains(&w.entry_va))
            .map(|w| w.nested_dma_call_pc)
            .collect();
        let summarized_l1_calls: BTreeSet<u32> = epi_cart_wrappers
            .iter()
            .filter(|w| {
                w.two_level_target.is_some()
                    && boot_closure.cfg.word_class.get(&w.entry_va) == Some(&WordClass::ProvenCode)
            })
            .map(|w| w.nested_call_pc)
            .collect();
        let cart_wrapper_entries: BTreeSet<u32> =
            epi_cart_wrappers.iter().map(|w| w.entry_va).collect();

        // Direct `osEPiStartDma(handle, mb, direction)` calls (message types 15/16).
        // Calls with unproven/non-cartridge handles (e.g. SRAM/FlashRAM/64DD)
        // never admit a ROM bank, but their known RDRAM destination spans still
        // enter `ineligible` so overlapping candidates are withheld.
        for (call_pc, slice_start, slice_end) in dom_index.dominating_calls_to(os_epi_start_dma) {
            if summarized_epi_calls.contains(&call_pc) {
                continue;
            }
            potential_writes += 1;
            let start_idx = ((slice_start - boot_va_start) / 4) as usize;
            let end_idx = ((slice_end - boot_va_start) / 4) as usize;
            let Some(subslice) = boot_words.get(start_idx..end_idx) else {
                continue;
            };
            let Ok(direct_slices) = slice_os_epi_start_dma_calls(
                subslice,
                VirtualAddress::new(slice_start),
                VirtualAddress::new(os_epi_start_dma),
                RDRAM_WINDOW_BYTES,
            ) else {
                continue;
            };
            let call_offset = ((call_pc - slice_start) / 4) as usize;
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
                let is_cart_handle = slice
                    .handle_pointer
                    .proven()
                    .is_some_and(|h| proven_handles.contains_direct_handle(h.get()))
                    || is_proven_cart_handle_at_call(subslice, call_offset, 4, &proven_handles);
                let dev_addr = is_cart_handle
                    .then(|| slice.device_address.proven().map(|d| d.get()))
                    .flatten();
                record_candidate(
                    dev_addr,
                    byte_count.get(),
                    dram_ptr.get(),
                    CandidateSource::DirectEPiStartDma {
                        call_pc,
                        os_epi_start_dma,
                    },
                );
            }
        }

        // Verified 1-level and 2-level Cartridge-ROM read wrappers over `osEPiStartDma`.
        for wrapper in &epi_cart_wrappers {
            if boot_closure.cfg.word_class.get(&wrapper.entry_va) != Some(&WordClass::ProvenCode) {
                continue;
            }
            for (call_pc, slice_start, slice_end) in dom_index
                .dominating_calls_to_with_loop_invariants(
                    wrapper.entry_va,
                    &boot_words,
                    boot_va_start,
                )
            {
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
                    let (Some(dram_ptr), Some(byte_count)) =
                        (slice.dram_pointer.proven(), slice.byte_count.proven())
                    else {
                        continue;
                    };
                    let (dram_va, dram_ok) = if wrapper.dram_or_kseg0 {
                        let raw = dram_ptr.get();
                        let valid_raw = raw < RDRAM_WINDOW_BYTES
                            || (0x8000_0000..0x8000_0000 + RDRAM_WINDOW_BYTES).contains(&raw);
                        (raw | 0x8000_0000, valid_raw)
                    } else {
                        (dram_ptr.get(), true)
                    };
                    let dev_addr = (dram_ok && byte_count.get() >= wrapper.min_size)
                        .then(|| slice.device_address.proven().map(|d| d.get()))
                        .flatten();
                    record_candidate(
                        dev_addr,
                        byte_count.get(),
                        dram_va,
                        CandidateSource::VerifiedEPiWrapper {
                            call_pc,
                            wrapper_va: wrapper.entry_va,
                            os_epi_start_dma,
                            two_level_target: wrapper.two_level_target,
                        },
                    );
                }
            }
        }

        // Account for direct callers of parameterized Level-1 EPI wrappers that
        // bypass verified Level-2 wrappers so potential writes and overlapping
        // RDRAM destinations remain conservatively withheld.
        for l1 in &epi_level1 {
            if cart_wrapper_entries.contains(&l1.entry_va)
                || !proven_l1_entries.contains(&l1.entry_va)
            {
                continue;
            }
            for (call_pc, slice_start, slice_end) in dom_index.dominating_calls_to(l1.entry_va) {
                if summarized_l1_calls.contains(&call_pc) {
                    continue;
                }
                potential_writes += 1;
                let start_idx = ((slice_start - boot_va_start) / 4) as usize;
                let end_idx = ((slice_end - boot_va_start) / 4) as usize;
                let Some(subslice) = boot_words.get(start_idx..end_idx) else {
                    continue;
                };
                if let (
                    EpiParamSlot::Reg(dram_reg),
                    EpiParamSlot::Reg(dev_reg),
                    EpiParamSlot::Reg(size_reg),
                ) = (l1.dram, l1.device, l1.size)
                {
                    if let Ok(slices) = slice_load_request_calls(
                        subslice,
                        VirtualAddress::new(slice_start),
                        VirtualAddress::new(l1.entry_va),
                        RDRAM_WINDOW_BYTES,
                        dram_reg,
                        dev_reg,
                        size_reg,
                    ) {
                        let call_offset = ((call_pc - slice_start) / 4) as usize;
                        let is_cart_handle = match l1.handle {
                            EpiHandleSource::ProvenCart => true,
                            EpiHandleSource::Param(EpiParamSlot::Reg(h_reg)) => {
                                is_proven_cart_handle_at_call(
                                    subslice,
                                    call_offset,
                                    h_reg,
                                    &proven_handles,
                                )
                            }
                            EpiHandleSource::Param(EpiParamSlot::StackArg(_)) => false,
                        };
                        let fixed_read = l1.direction == EpiDirectionSource::FixedRead;
                        for slice in slices {
                            if slice.call_pc.get() != call_pc {
                                continue;
                            }
                            let (Some(dram_ptr), Some(byte_count)) =
                                (slice.dram_pointer.proven(), slice.byte_count.proven())
                            else {
                                continue;
                            };
                            let dev_addr = (is_cart_handle && fixed_read)
                                .then(|| slice.device_address.proven().map(|d| d.get()))
                                .flatten();
                            record_candidate(
                                dev_addr,
                                byte_count.get(),
                                dram_ptr.get(),
                                CandidateSource::VerifiedEPiWrapper {
                                    call_pc,
                                    wrapper_va: l1.entry_va,
                                    os_epi_start_dma,
                                    two_level_target: None,
                                },
                            );
                        }
                    }
                }
            }
        }
    }

    let all_candidates: Vec<CandidateLoad> = candidates.into_values().collect();
    report.candidate_loads = all_candidates.len();
    Ok(BootScan {
        boot_rom_start,
        boot_rom_end,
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

fn publish_admitted_boot_pi_dma_bank(
    db: &mut FactDb,
    bank_ordinal: usize,
    candidate: &CandidateLoad,
    seeds: &BTreeSet<u32>,
) -> String {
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
        CandidateSource::DirectEPiStartDma {
            call_pc,
            os_epi_start_dma,
        } => format!(
            "direct osEPiStartDma (0x{os_epi_start_dma:08x}) at boot 0x{call_pc:08x}"
        ),
        CandidateSource::VerifiedEPiWrapper {
            call_pc,
            wrapper_va,
            os_epi_start_dma,
            two_level_target,
        } => match two_level_target {
            Some(l1) => format!(
                "CFG-verified 2-level osEPiStartDma wrapper 0x{wrapper_va:08x} -> 0x{l1:08x} (osEPiStartDma=0x{os_epi_start_dma:08x}) at boot 0x{call_pc:08x}"
            ),
            None => format!(
                "CFG-verified 1-level osEPiStartDma wrapper 0x{wrapper_va:08x} (osEPiStartDma=0x{os_epi_start_dma:08x}) at boot 0x{call_pc:08x}"
            ),
        },
    };
    publish_pi_mapping(db, bank_ordinal, candidate.key, seeds, source_summary)
}

fn publish_pi_mapping(
    db: &mut FactDb,
    bank_ordinal: usize,
    key: CandidateKey,
    seeds: &BTreeSet<u32>,
    source_summary: String,
) -> String {
    let bank_name = format!("boot_pidma_{bank_ordinal}");
    let first_seed = *seeds.iter().next().expect("admitted bank has >= 1 seed");
    let evidence_fact = db.insert(Fact::Evidence {
        subject: BankAddr::new(&bank_name, key.va_start),
        note: format!(
            "{source_summary}: ROM [0x{:x},0x{:x}) -> VA [0x{:08x},0x{:08x}) corroborated by {} authoritative target(s) (first 0x{first_seed:08x})",
            key.rom_start,
            key.rom_end,
            key.va_start,
            key.va_end,
            seeds.len(),
        ),
    });
    let mapping_fact = db.insert(Fact::RomMapping {
        bank: bank_name.clone(),
        rom_space: RomAddressSpace::Physical,
        rom_start: key.rom_start,
        rom_end: key.rom_end,
        va_start: key.va_start,
        va_end: key.va_end,
    });
    db.conclude(
        format!("bank:{bank_name}"),
        ProofState::Proven,
        vec![evidence_fact, mapping_fact],
        "boot_pi_dma_corroborated_physical_bank",
    )
    .expect("first conclusion for boot_pidma bank");
    bank_name
}

fn flat_overlay_recipe_for_candidate(
    rom: &NormalizedRom,
    key: CandidateKey,
) -> Option<OverlayLoadRecipeV1> {
    flat_overlay_recipe_for_candidate_with_bss_end(rom, key, key.va_end)
}

fn flat_overlay_recipe_for_candidate_with_bss_end(
    rom: &NormalizedRom,
    key: CandidateKey,
    bss_end: u32,
) -> Option<OverlayLoadRecipeV1> {
    if bss_end < key.va_end {
        return None;
    }
    let bytes = rom
        .bytes
        .get(key.rom_start as usize..key.rom_end as usize)?;
    let sha = format!("{:x}", Sha256::digest(bytes));
    Some(OverlayLoadRecipeV1 {
        schema: OVERLAY_RECIPE_SCHEMA_V1.to_owned(),
        descriptor_rom_offset: 0,
        rom_start: key.rom_start,
        rom_end: key.rom_end,
        load_start: key.va_start,
        text_start: key.va_start,
        text_end: key.va_end,
        data_start: key.va_end,
        data_end: key.va_end,
        bss_start: key.va_end,
        bss_end,
        loaded_sha256: sha.clone(),
        text_sha256: sha,
    })
}

fn entry_block_has_nonzero_word(cfg: &Cfg, bank_bytes: &[u8], va_start: u32, entry: u32) -> bool {
    let Some(block) = cfg.blocks.iter().find(|b| b.start_va == entry) else {
        return false;
    };
    let mut pc = block.start_va;
    while pc < block.end_va {
        let Some(off) = pc.checked_sub(va_start) else {
            return false;
        };
        let Some(word) = bank_bytes.get(off as usize..off as usize + 4) else {
            return false;
        };
        if word != [0, 0, 0, 0] {
            return true;
        }
        pc = pc.saturating_add(4);
    }
    false
}

/// Attempt to recover constant `boot_pi_dma` overlays targeting `boot`'s
/// unexecuted stale tail (including shared-slot overlays) for guarded
/// composition through `GenerationTopologyV1` +
/// `BackedPrecompiledGenerationCatalogV1`.
fn try_admit_boot_tail_overlays(
    rom: &NormalizedRom,
    db: &mut FactDb,
    scan: &BootScan,
) -> Option<(BootPiDmaReport, BootPiDmaTailOverlays)> {
    try_admit_boot_tail_overlays_with_exclusions(rom, db, scan, &[], &[], &[])
}

fn try_admit_boot_tail_overlays_with_exclusions(
    rom: &NormalizedRom,
    db: &mut FactDb,
    scan: &BootScan,
    extra_hard_ineligible: &[(u32, u32)],
    extra_overlay_slices: &[OverlaySlice<'_>],
    extra_overlay_rom_spans: &[(u32, u32, u32)],
) -> Option<(BootPiDmaReport, BootPiDmaTailOverlays)> {
    let boot_phys = direct_mapped_physical_span(scan.boot_va_start, scan.boot_va_end)?;
    let boot_kseg = scan.boot_va_start & 0xe000_0000;
    let boot_span = BootRomSpan {
        rom_start: scan.boot_rom_start,
        rom_end: scan.boot_rom_end,
        va_start: scan.boot_va_start,
        va_end: scan.boot_va_end,
    };

    let mut tail_candidates_map = BTreeMap::<CandidateKey, CandidateLoad>::new();
    let mut hard_ineligible: Vec<(u32, u32)> = extra_hard_ineligible.to_vec();
    for write in &scan.ineligible {
        let len = write.phys_end.saturating_sub(write.phys_start);
        let Some(va_end) = write.va_start.checked_add(len) else {
            hard_ineligible.push((write.phys_start, write.phys_end));
            continue;
        };
        let same_kseg = (write.va_start & 0xe000_0000) == boot_kseg;
        let in_boot_tail = write.va_start > scan.boot_va_start
            && write.va_start < scan.boot_va_end
            && write.phys_start > boot_phys.start
            && write.phys_start < boot_phys.end;
        if let Some((rom_start, rom_end)) = write.rom_span.filter(|_| {
            write.va_start.is_multiple_of(4) && same_kseg && in_boot_tail && len > 0
        }) {
            let key = CandidateKey {
                va_start: write.va_start,
                va_end,
                rom_start,
                rom_end,
            };
            tail_candidates_map
                .entry(key)
                .or_insert_with(|| CandidateLoad {
                    key,
                    phys_start: write.phys_start,
                    phys_end: write.phys_end,
                    sources: Vec::new(),
                })
                .sources
                .push(write.source.clone());
        } else {
            hard_ineligible.push((write.phys_start, write.phys_end));
        }
    }
    if tail_candidates_map.is_empty() {
        return None;
    }

    let tail_candidates: Vec<CandidateLoad> = tail_candidates_map.into_values().collect();
    let split_points: BTreeSet<u32> = tail_candidates.iter().map(|c| c.key.va_start).collect();

    for split in split_points {
        let split_phys = boot_phys.start + (split - scan.boot_va_start);
        let mut slot_candidates: Vec<CandidateLoad> = tail_candidates
            .iter()
            .filter(|c| c.key.va_start >= split)
            .chain(scan.all_candidates.iter())
            .filter(|c| {
                c.phys_start >= split_phys
                    && !hard_ineligible
                        .iter()
                        .any(|&(s, e)| spans_overlap(c.phys_start, c.phys_end, s, e))
            })
            .cloned()
            .collect();
        if slot_candidates.is_empty() {
            continue;
        }
        slot_candidates.sort_by_key(|c| c.key);

        let mut overlay_slices: Vec<OverlaySlice<'_>> = slot_candidates
            .iter()
            .filter_map(|c| {
                let bytes = rom
                    .bytes
                    .get(c.key.rom_start as usize..c.key.rom_end as usize)?;
                Some(OverlaySlice {
                    va_start: c.key.va_start,
                    bytes,
                })
            })
            .collect();
        if overlay_slices.len() != slot_candidates.len() {
            continue;
        }
        overlay_slices.extend_from_slice(extra_overlay_slices);

        let mut overlay_rom_spans: Vec<(u32, u32, u32)> = slot_candidates
            .iter()
            .map(|c| (c.key.rom_start, c.key.rom_end, c.key.va_start))
            .collect();
        overlay_rom_spans.extend_from_slice(extra_overlay_rom_spans);
        let Ok(prefix_check) = validate_static_boot_tail_trim_with_rom_spans(
            rom,
            db,
            boot_span,
            split,
            &overlay_slices,
            &overlay_rom_spans,
            None,
        ) else {
            continue;
        };

        // Collect all authoritative outgoing targets leaving trimmed `boot` `[boot_va_start, split)`.
        let mut outgoing_targets = BTreeSet::new();
        collect_authoritative_outgoing_targets(
            &prefix_check.prefix_cfg,
            scan.boot_va_start,
            split,
            &mut outgoing_targets,
        );
        outgoing_targets.extend(prefix_check.tail_targets.iter().copied());

        // Corroborate each candidate overlay. When a candidate has targets in a
        // sub-range unique to itself, ALL of those unique targets must decode
        // cleanly together; in shared sub-ranges, each target is tested
        // individually so competing sibling overlays in the same slot do not
        // poison each other.
        let mut corroborated: Vec<(usize, BTreeSet<u32>)> = Vec::new();
        for (idx, candidate) in slot_candidates.iter().enumerate() {
            if corroborated.len() >= MAX_BOOT_PI_DMA_BANKS {
                break;
            }
            let Some(bank_bytes) = rom
                .bytes
                .get(candidate.key.rom_start as usize..candidate.key.rom_end as usize)
            else {
                continue;
            };
            let in_range: Vec<u32> = outgoing_targets
                .range(candidate.key.va_start..candidate.key.va_end)
                .copied()
                .collect();
            if in_range.is_empty() {
                continue;
            }
            let mut unique_targets = Vec::new();
            let mut shared_targets = Vec::new();
            for target in in_range {
                let covered_by_other = slot_candidates.iter().enumerate().any(|(other_idx, other)| {
                    other_idx != idx
                        && other.key.va_start <= target
                        && target < other.key.va_end
                });
                if covered_by_other {
                    shared_targets.push(target);
                } else {
                    unique_targets.push(target);
                }
            }
            let mut accepted_seeds = BTreeSet::new();
            if !unique_targets.is_empty() {
                let closure = build_cfg_value_set_closed(
                    &format!("boot_pidma_tail_probe_{idx}"),
                    bank_bytes,
                    candidate.key.va_start,
                    &unique_targets,
                );
                if !cfg_blocks_decode_cleanly(&closure.cfg, bank_bytes, candidate.key.va_start)
                    || !unique_targets.iter().any(|&t| {
                        entry_block_has_nonzero_word(
                            &closure.cfg,
                            bank_bytes,
                            candidate.key.va_start,
                            t,
                        )
                    })
                {
                    continue;
                }
                accepted_seeds.extend(unique_targets);
            }
            for target in shared_targets {
                let closure = build_cfg_value_set_closed(
                    &format!("boot_pidma_tail_shared_probe_{idx}"),
                    bank_bytes,
                    candidate.key.va_start,
                    &[target],
                );
                if cfg_blocks_decode_cleanly(&closure.cfg, bank_bytes, candidate.key.va_start)
                    && entry_block_has_nonzero_word(
                        &closure.cfg,
                        bank_bytes,
                        candidate.key.va_start,
                        target,
                    )
                {
                    accepted_seeds.insert(target);
                }
            }
            if !accepted_seeds.is_empty() {
                corroborated.push((idx, accepted_seeds));
            }
        }

        // Require at least one corroborated overlay anchored at `split`, and
        // require EVERY `boot` tail target in `[split, boot_va_end)` to be
        // covered by at least one corroborated overlay.
        let anchors_split = corroborated
            .iter()
            .any(|&(idx, _)| slot_candidates[idx].key.va_start == split);
        let all_tail_targets_covered = prefix_check.tail_targets.iter().all(|&target| {
            corroborated.iter().any(|&(idx, _)| {
                let key = slot_candidates[idx].key;
                key.va_start <= target && target < key.va_end
            }) || extra_overlay_slices.iter().any(|ov| {
                let end = ov.va_start.saturating_add(ov.bytes.len() as u32);
                ov.va_start <= target && target < end
            })
        });
        if !anchors_split || !all_tail_targets_covered {
            continue;
        }

        let mut report = scan.report.clone();
        report.candidate_loads = slot_candidates.len();
        let mut recipes = Vec::with_capacity(corroborated.len());
        for (bank_ordinal, (idx, seeds)) in corroborated.into_iter().enumerate() {
            let candidate = &slot_candidates[idx];
            let recipe = flat_overlay_recipe_for_candidate(rom, candidate.key)?;
            let bank_name = publish_admitted_boot_pi_dma_bank(db, bank_ordinal, candidate, &seeds);
            recipes.push((bank_name, recipe));
            report.admitted_banks += 1;
        }
        return Some((
            report,
            BootPiDmaTailOverlays {
                boot_trim_va_end: split,
                recipes,
            },
        ));
    }

    None
}

/// Attempt to recover constant `boot_pi_dma` shared-slot overlays disjoint
/// from `boot` (and from every ineligible `ToRdram` write) for guarded
/// composition through `GenerationTopologyV1` +
/// `BackedPrecompiledGenerationCatalogV1`.
///
/// Only activates when at least two eligible constant `ToRdram` loads overlap
/// in physical RDRAM (so purely non-overlapping ROMs keep the direct resident
/// `admit_non_overlapping_boot_pi_dma_banks` path unchanged). Each connected
/// physical overlap arena receives the conservative union `bss_end` across its
/// corroborated members, and cross-KSEG physical aliases fail closed.
fn try_admit_boot_shared_slot_overlays(
    rom: &NormalizedRom,
    db: &mut FactDb,
    scan: &BootScan,
) -> Option<(BootPiDmaReport, BootPiDmaTailOverlays)> {
    try_admit_boot_shared_slot_overlays_with_exclusions(rom, db, scan, &[])
}

fn try_admit_boot_shared_slot_overlays_with_exclusions(
    rom: &NormalizedRom,
    db: &mut FactDb,
    scan: &BootScan,
    extra_hard_ineligible: &[(u32, u32)],
) -> Option<(BootPiDmaReport, BootPiDmaTailOverlays)> {
    let eligible: Vec<CandidateLoad> = scan
        .all_candidates
        .iter()
        .filter(|c| {
            !scan.ineligible.iter().any(|other| {
                spans_overlap(c.phys_start, c.phys_end, other.phys_start, other.phys_end)
            }) && !extra_hard_ineligible
                .iter()
                .any(|&(s, e)| spans_overlap(c.phys_start, c.phys_end, s, e))
        })
        .cloned()
        .collect();
    if eligible.len() < 2 {
        return None;
    }

    let mut has_physical_overlap = false;
    for (i, a) in eligible.iter().enumerate() {
        for b in &eligible[i + 1..] {
            if spans_overlap(a.phys_start, a.phys_end, b.phys_start, b.phys_end) {
                if (a.key.va_start & 0xe000_0000) != (b.key.va_start & 0xe000_0000) {
                    return None;
                }
                has_physical_overlap = true;
            }
        }
    }
    if !has_physical_overlap {
        return None;
    }

    // Bounded fixed-point corroboration with poisoning & restart: if a later
    // round introduces a new unique target into an already-accepted candidate
    // that fails clean CFG decode, poison that candidate and restart from
    // `boot` so no downstream candidate inherits authority from it.
    let mut poisoned_indices = BTreeSet::new();
    let corroborated_map = 'restart: {
        for _restart in 0..=eligible.len() {
            let mut outgoing_targets = BTreeSet::new();
            collect_authoritative_outgoing_targets(
                &scan.cfg,
                scan.boot_va_start,
                scan.boot_va_end,
                &mut outgoing_targets,
            );
            let mut corroborated_map: BTreeMap<usize, BTreeSet<u32>> = BTreeMap::new();
            let mut needs_restart = false;
            let mut converged = false;

            for _round in 0..MAX_CORROBORATION_ROUNDS {
                let mut changed = false;
                for (idx, candidate) in eligible.iter().enumerate() {
                    if poisoned_indices.contains(&idx) {
                        continue;
                    }
                    if !corroborated_map.contains_key(&idx)
                        && corroborated_map.len() >= MAX_BOOT_PI_DMA_BANKS
                    {
                        continue;
                    }
                    let Some(bank_bytes) = rom
                        .bytes
                        .get(candidate.key.rom_start as usize..candidate.key.rom_end as usize)
                    else {
                        poisoned_indices.insert(idx);
                        if corroborated_map.contains_key(&idx) {
                            needs_restart = true;
                            break;
                        }
                        continue;
                    };
                    let in_range: Vec<u32> = outgoing_targets
                        .range(candidate.key.va_start..candidate.key.va_end)
                        .copied()
                        .collect();
                    if in_range.is_empty() {
                        continue;
                    }
                    let mut unique_targets = Vec::new();
                    let mut shared_targets = Vec::new();
                    for target in in_range {
                        let covered_by_other =
                            eligible.iter().enumerate().any(|(other_idx, other)| {
                                other_idx != idx
                                    && other.key.va_start <= target
                                    && target < other.key.va_end
                            });
                        if covered_by_other {
                            shared_targets.push(target);
                        } else {
                            unique_targets.push(target);
                        }
                    }
                    let mut accepted_seeds = BTreeSet::new();
                    let mut new_outgoing = BTreeSet::new();
                    if !unique_targets.is_empty() {
                        let closure = build_cfg_value_set_closed(
                            &format!("boot_pidma_shared_probe_{idx}"),
                            bank_bytes,
                            candidate.key.va_start,
                            &unique_targets,
                        );
                        if !cfg_blocks_decode_cleanly(
                            &closure.cfg,
                            bank_bytes,
                            candidate.key.va_start,
                        ) || !unique_targets.iter().any(|&t| {
                            entry_block_has_nonzero_word(
                                &closure.cfg,
                                bank_bytes,
                                candidate.key.va_start,
                                t,
                            )
                        }) {
                            poisoned_indices.insert(idx);
                            if corroborated_map.contains_key(&idx) {
                                needs_restart = true;
                                break;
                            }
                            continue;
                        }
                        collect_authoritative_outgoing_targets(
                            &closure.cfg,
                            candidate.key.va_start,
                            candidate.key.va_end,
                            &mut new_outgoing,
                        );
                        accepted_seeds.extend(unique_targets);
                    }
                    for target in shared_targets {
                        let closure = build_cfg_value_set_closed(
                            &format!("boot_pidma_shared_single_probe_{idx}"),
                            bank_bytes,
                            candidate.key.va_start,
                            &[target],
                        );
                        if cfg_blocks_decode_cleanly(&closure.cfg, bank_bytes, candidate.key.va_start)
                            && entry_block_has_nonzero_word(
                                &closure.cfg,
                                bank_bytes,
                                candidate.key.va_start,
                                target,
                            )
                        {
                            collect_authoritative_outgoing_targets(
                                &closure.cfg,
                                candidate.key.va_start,
                                candidate.key.va_end,
                                &mut new_outgoing,
                            );
                            accepted_seeds.insert(target);
                        }
                    }
                    if accepted_seeds.is_empty() {
                        continue;
                    }
                    if corroborated_map.get(&idx) != Some(&accepted_seeds) {
                        corroborated_map.insert(idx, accepted_seeds);
                        changed = true;
                    }
                    for target in new_outgoing {
                        if outgoing_targets.insert(target) {
                            changed = true;
                        }
                    }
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
            break 'restart if converged {
                corroborated_map
            } else {
                BTreeMap::new()
            };
        }
        BTreeMap::new()
    };
    if corroborated_map.is_empty() {
        return None;
    }

    // Deduplicate corroborated candidates with identical `(va_start, va_end, sha256)`
    // so duplicate ROM copies do not collide in generation topology.
    let mut deduped: Vec<(usize, BTreeSet<u32>)> = Vec::with_capacity(corroborated_map.len());
    let mut seen_images: BTreeSet<(u32, u32, [u8; 32])> = BTreeSet::new();
    for (idx, seeds) in corroborated_map {
        let candidate = &eligible[idx];
        let bytes = rom
            .bytes
            .get(candidate.key.rom_start as usize..candidate.key.rom_end as usize)?;
        let digest: [u8; 32] = Sha256::digest(bytes).into();
        if seen_images.insert((candidate.key.va_start, candidate.key.va_end, digest)) {
            deduped.push((idx, seeds));
        }
    }
    if deduped.is_empty() {
        return None;
    }

    // Compute conservative connected-arena `bss_end` across overlapping
    // corroborated candidates so swapping any member invalidates the full
    // shared physical arena.
    let n = deduped.len();
    let mut visited = vec![false; n];
    let mut arena_bss_end = vec![0u32; n];
    for start in 0..n {
        if visited[start] {
            continue;
        }
        let mut stack = vec![start];
        let mut component = Vec::new();
        visited[start] = true;
        while let Some(cur) = stack.pop() {
            component.push(cur);
            let a = &eligible[deduped[cur].0];
            for next in 0..n {
                if visited[next] {
                    continue;
                }
                let b = &eligible[deduped[next].0];
                if spans_overlap(a.phys_start, a.phys_end, b.phys_start, b.phys_end) {
                    visited[next] = true;
                    stack.push(next);
                }
            }
        }
        let kseg = eligible[deduped[component[0]].0].key.va_start & 0xe000_0000;
        let mut max_va_end = 0u32;
        for &member in &component {
            let key = eligible[deduped[member].0].key;
            if (key.va_start & 0xe000_0000) != kseg {
                return None;
            }
            max_va_end = max_va_end.max(key.va_end);
        }
        for &member in &component {
            let key = eligible[deduped[member].0].key;
            let phys = direct_mapped_physical_span(key.va_start, max_va_end)?;
            if phys.end > RDRAM_WINDOW_BYTES {
                return None;
            }
            arena_bss_end[member] = max_va_end;
        }
    }

    let mut report = scan.report.clone();
    report.candidate_loads = eligible.len();
    let mut recipes = Vec::with_capacity(deduped.len());
    for (bank_ordinal, (idx, seeds)) in deduped.into_iter().enumerate() {
        let candidate = &eligible[idx];
        let recipe = flat_overlay_recipe_for_candidate_with_bss_end(
            rom,
            candidate.key,
            arena_bss_end[bank_ordinal],
        )?;
        let bank_name = publish_admitted_boot_pi_dma_bank(db, bank_ordinal, candidate, &seeds);
        recipes.push((bank_name, recipe));
        report.admitted_banks += 1;
    }

    Some((
        report,
        BootPiDmaTailOverlays {
            boot_trim_va_end: scan.boot_va_end,
            recipes,
        },
    ))
}

/// Recover constant `boot_pi_dma` physical code banks, admitting either
/// non-overlapping resident banks or guarded catalog-bound overlays (in-boot-tail
/// or disjoint shared-slot, composed through `GenerationTopologyV1` +
/// `BackedPrecompiledGenerationCatalogV1`).
pub fn scan_boot_pi_dma_banks_with_tail_overlays(
    rom: &NormalizedRom,
    db: &mut FactDb,
) -> (BootPiDmaReport, Option<BootPiDmaTailOverlays>) {
    let Ok(scan) = collect_boot_loads(rom, db) else {
        return (BootPiDmaReport::default(), None);
    };
    if let Some((report, tail_overlays)) = try_admit_boot_tail_overlays(rom, db, &scan) {
        return (report, Some(tail_overlays));
    }
    if let Some((report, shared_overlays)) = try_admit_boot_shared_slot_overlays(rom, db, &scan) {
        return (report, Some(shared_overlays));
    }
    (admit_non_overlapping_boot_pi_dma_banks(rom, db, scan), None)
}

/// Recover constant `boot_pi_dma` physical code banks that are strictly
/// disjoint from already-proven overlay banks (in both cartridge ROM and
/// physical RDRAM) and from every ineligible `ToRdram` write.
///
/// Always emits flat [`OverlayLoadRecipeV1`] entries inside
/// [`BootPiDmaTailOverlays`] so recovered-overlay composition routes every
/// supplementary bank through `GenerationTopologyV1` +
/// `BackedPrecompiledGenerationCatalogV1` (exact live SHA-256 verification and
/// write-watch invalidation).
pub fn scan_supplementary_boot_pi_dma_banks(
    rom: &NormalizedRom,
    db: &mut FactDb,
    excluded_rom_spans: &[(u32, u32)],
    excluded_phys_spans: &[(u32, u32)],
    extra_overlay_slices: &[OverlaySlice<'_>],
    extra_overlay_rom_spans: &[(u32, u32, u32)],
) -> (BootPiDmaReport, Option<BootPiDmaTailOverlays>) {
    let Ok(mut scan) = collect_boot_loads(rom, db) else {
        return (BootPiDmaReport::default(), None);
    };
    let mut extra_hard_ineligible: Vec<(u32, u32)> = excluded_phys_spans.to_vec();
    let mut filtered_candidates = Vec::with_capacity(scan.all_candidates.len());
    for candidate in scan.all_candidates.drain(..) {
        let overlaps_rom = excluded_rom_spans
            .iter()
            .any(|&(s, e)| spans_overlap(candidate.key.rom_start, candidate.key.rom_end, s, e));
        let overlaps_phys = excluded_phys_spans
            .iter()
            .any(|&(s, e)| spans_overlap(candidate.phys_start, candidate.phys_end, s, e));
        if overlaps_rom || overlaps_phys {
            extra_hard_ineligible.push((candidate.phys_start, candidate.phys_end));
        } else {
            filtered_candidates.push(candidate);
        }
    }
    scan.all_candidates = filtered_candidates;
    for write in &mut scan.ineligible {
        let overlaps_rom = write.rom_span.is_some_and(|(rs, re)| {
            excluded_rom_spans
                .iter()
                .any(|&(s, e)| spans_overlap(rs, re, s, e))
        });
        let overlaps_phys = excluded_phys_spans
            .iter()
            .any(|&(s, e)| spans_overlap(write.phys_start, write.phys_end, s, e));
        if overlaps_rom || overlaps_phys {
            write.rom_span = None;
        }
    }
    if let Some((report, tail_overlays)) = try_admit_boot_tail_overlays_with_exclusions(
        rom,
        db,
        &scan,
        &extra_hard_ineligible,
        extra_overlay_slices,
        extra_overlay_rom_spans,
    ) {
        return (report, Some(tail_overlays));
    }
    if let Some((report, shared_overlays)) = try_admit_boot_shared_slot_overlays_with_exclusions(
        rom,
        db,
        &scan,
        &extra_hard_ineligible,
    ) {
        return (report, Some(shared_overlays));
    }
    let boot_va_end = scan.boot_va_end;
    let (report, recipes) =
        admit_non_overlapping_boot_pi_dma_banks_inner(rom, db, scan, &extra_hard_ineligible, true);
    if recipes.is_empty() {
        (report, None)
    } else {
        (
            report,
            Some(BootPiDmaTailOverlays {
                boot_trim_va_end: boot_va_end,
                recipes,
            }),
        )
    }
}

/// Recover non-overlapping, executable-corroborated physical code banks loaded
/// from `boot` via constant `osPiStartDma` or verified 1-level wrapper calls.
pub fn scan_boot_pi_dma_banks(rom: &NormalizedRom, db: &mut FactDb) -> BootPiDmaReport {
    let Ok(scan) = collect_boot_loads(rom, db) else {
        return BootPiDmaReport::default();
    };
    admit_non_overlapping_boot_pi_dma_banks(rom, db, scan)
}

fn admit_non_overlapping_boot_pi_dma_banks(
    rom: &NormalizedRom,
    db: &mut FactDb,
    scan: BootScan,
) -> BootPiDmaReport {
    admit_non_overlapping_boot_pi_dma_banks_inner(rom, db, scan, &[], false).0
}

fn admit_non_overlapping_boot_pi_dma_banks_inner(
    rom: &NormalizedRom,
    db: &mut FactDb,
    scan: BootScan,
    extra_hard_ineligible: &[(u32, u32)],
    emit_recipes: bool,
) -> (BootPiDmaReport, Vec<(String, OverlayLoadRecipeV1)>) {
    let BootScan {
        boot_va_start,
        boot_va_end,
        cfg,
        all_candidates,
        ineligible,
        mut report,
        ..
    } = scan;
    if all_candidates.is_empty() {
        return (report, Vec::new());
    }

    // Withhold any candidate whose physical RDRAM span overlaps another
    // distinct constant `ToRdram` load — including any ineligible `ToRdram`
    // load (header/SRAM/unaligned/boot-overlapping/excluded-overlay) whose
    // known destination overlaps this candidate.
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
        }) || extra_hard_ineligible.iter().any(|&(s, e)| {
            spans_overlap(candidate.phys_start, candidate.phys_end, s, e)
        });
        if overlaps_other {
            report.overlapping_candidates_withheld += 1;
        } else {
            non_overlapping.push(candidate.clone());
        }
    }
    if non_overlapping.is_empty() {
        return (report, Vec::new());
    }

    let final_admitted = corroborate_non_overlapping_candidates(
        rom,
        &cfg,
        boot_va_start,
        boot_va_end,
        &non_overlapping,
        MAX_CORROBORATION_ROUNDS,
    );

    if emit_recipes {
        let mut prepared = Vec::with_capacity(final_admitted.len());
        for (idx, seeds) in final_admitted {
            let candidate = &non_overlapping[idx];
            let Some(recipe) = flat_overlay_recipe_for_candidate(rom, candidate.key) else {
                return (report, Vec::new());
            };
            prepared.push((idx, seeds, recipe));
        }
        let mut recipes = Vec::with_capacity(prepared.len());
        for (bank_ordinal, (idx, seeds, recipe)) in prepared.into_iter().enumerate() {
            let candidate = &non_overlapping[idx];
            let bank_name = publish_admitted_boot_pi_dma_bank(db, bank_ordinal, candidate, &seeds);
            recipes.push((bank_name, recipe));
            report.admitted_banks += 1;
        }
        (report, recipes)
    } else {
        for (bank_ordinal, (idx, seeds)) in final_admitted.into_iter().enumerate() {
            let candidate = &non_overlapping[idx];
            publish_admitted_boot_pi_dma_bank(db, bank_ordinal, candidate, &seeds);
            report.admitted_banks += 1;
        }
        (report, Vec::new())
    }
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
                if !bank_cfg_decodes_cleanly(
                    &closure.cfg,
                    bank_bytes,
                    candidate.key.va_start,
                    &seeds,
                ) {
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

    #[test]
    fn w7_static_boot_pi_dma_tail_overlays_admit_over_stale_tail_and_reject_clean_boot_code() {
        // Synthetic ROM with `boot` [0x8000_0400, 0x8000_4400).
        // Two constant `osPiStartDma` transfers share slot 0x8000_2400 (inside
        // `boot`'s trailing half):
        //   - Overlay 0: ROM [0x10_0000, 0x10_1000) -> VA [0x8000_2400, 0x8000_3400)
        //   - Overlay 1: ROM [0x10_2000, 0x10_5000) -> VA [0x8000_2400, 0x8000_5400) (straddles boot_va_end)
        // Boot calls 0x8000_2400 (in shared prefix) and 0x8000_4400 (unique to Overlay 1).
        const PI_OFF: usize = 0x300;
        const SLOT_VA: u32 = 0x8000_2400;
        const SLOT_BOOT_OFF: usize = (SLOT_VA - BOOT_VA) as usize / 4;
        let pi_va = BOOT_VA + (PI_OFF * 4) as u32;

        let build_fixture = |stale_tail: bool| {
            let mut boot = vec![NOP; BOOT_LEN / 4];
            let mut entry = Vec::new();
            // Load Overlay 0 -> 0x8000_2400 (len 0x1000) from ROM 0x10_0000
            emit_const32(&mut entry, 5, 0); // OS_READ
            emit_const32(&mut entry, 6, 0); // pri
            emit_const32(&mut entry, 7, 0x10_0000);
            emit_const32(&mut entry, 8, SLOT_VA);
            entry.push(i_type(0x2b, 29, 8, 16)); // sw $t0, 16($sp)
            emit_const32(&mut entry, 9, 0x1000);
            entry.push(i_type(0x2b, 29, 9, 20)); // sw $t1, 20($sp)
            entry.push(jal(pi_va));
            entry.push(NOP);
            // Load Overlay 1 -> 0x8000_2400 (len 0x3000) from ROM 0x10_2000
            emit_const32(&mut entry, 5, 0);
            emit_const32(&mut entry, 6, 0);
            emit_const32(&mut entry, 7, 0x10_2000);
            emit_const32(&mut entry, 8, SLOT_VA);
            entry.push(i_type(0x2b, 29, 8, 16));
            emit_const32(&mut entry, 9, 0x3000);
            entry.push(i_type(0x2b, 29, 9, 20));
            entry.push(jal(pi_va));
            entry.push(NOP);
            // Call shared target 0x8000_2400 and unique Overlay 1 target 0x8000_4400
            entry.push(jal(SLOT_VA));
            entry.push(NOP);
            entry.push(jal(0x8000_4400));
            entry.push(NOP);
            entry.push(JR_RA);
            entry.push(NOP);
            boot[..entry.len()].copy_from_slice(&entry);

            let pi_body = pi_start_dma_body(pi_va);
            boot[PI_OFF..PI_OFF + pi_body.len()].copy_from_slice(&pi_body);

            if stale_tail {
                // Stale non-code data at 0x8000_2400 (`jal 0x805b_ec78` = OutsideAllMappings)
                boot[SLOT_BOOT_OFF] = 0x0c16_fb1e;
                boot[SLOT_BOOT_OFF + 1] = 0xdead_beef;
            } else {
                // Clean resident `boot` function at 0x8000_2400: MUST refuse trimming!
                boot[SLOT_BOOT_OFF] = 0x2402_0007; // addiu $v0, $zero, 7
                boot[SLOT_BOOT_OFF + 1] = JR_RA;
                boot[SLOT_BOOT_OFF + 2] = NOP;
            }

            let valid_ov0 = [0x2402_0010u32, JR_RA, NOP];
            let valid_ov1_shared = [0x2402_0020u32, JR_RA, NOP];
            let valid_ov1_unique = [0x2402_0030u32, JR_RA, NOP];
            build_rom_with_proven_boot(
                &boot,
                &[
                    (0x10_0000, &valid_ov0),
                    (0x10_2000, &valid_ov1_shared),
                    (0x10_4000, &valid_ov1_unique),
                ],
            )
        };

        // Positive: stale tail -> both overlays admitted with boot_trim_va_end = 0x8000_2400
        // and compose cleanly into GenerationTopologyV1 + BackedPrecompiledGenerationCatalogV1.
        let (rom_stale, mut db_stale) = build_fixture(true);
        let (report, tail_overlays) =
            scan_boot_pi_dma_banks_with_tail_overlays(&rom_stale, &mut db_stale);
        assert_eq!(report.admitted_banks, 2);
        let tail = tail_overlays.expect("stale boot tail must admit guarded overlays");
        assert_eq!(tail.boot_trim_va_end, SLOT_VA);
        assert_eq!(tail.recipes.len(), 2);

        let trimmed_len = SLOT_VA - BOOT_VA;
        let mut dense_inputs = vec![crate::dense_aot_pack::DenseAotGenerationInput {
            name: BOOT_BANK,
            source_rom_start: BOOT_ROM_START as u32,
            source_rom_end: BOOT_ROM_START as u32 + trimmed_len,
            load_start: BOOT_VA,
            text_start: BOOT_VA,
            text_end: SLOT_VA,
            data_start: SLOT_VA,
            data_end: SLOT_VA,
            bss_start: SLOT_VA,
            bss_end: SLOT_VA,
        }];
        let mut recipes = Vec::new();
        for (name, recipe) in &tail.recipes {
            dense_inputs.push(crate::dense_aot_pack::DenseAotGenerationInput::from((
                name.as_str(),
                recipe,
            )));
            recipes.push(recipe.clone());
        }
        let dense_pack =
            crate::dense_aot_pack::build_dense_aot_pack_v1(&rom_stale, &dense_inputs).unwrap();
        let topology = crate::generation_topology::build_generation_topology_v1(
            &rom_stale,
            &dense_pack,
            BOOT_BANK,
            b"fn64:w7-pidma-test:v1:",
            &recipes,
        )
        .expect("trimmed boot + shared-slot boot_pi_dma overlays must form a valid topology");
        let catalog = crate::runtime_generation_catalog::build_backed_dense_generation_catalog_v1(
            &rom_stale,
            &dense_pack,
            &topology,
        )
        .expect("backed generation catalog must register both boot_pi_dma overlays");
        assert_eq!(catalog.evidence_snapshot().generations.len(), 2);

        // Negative: raw `boot` holds clean resident code at 0x8000_2400 -> MUST fail closed.
        let (rom_clean, mut db_clean) = build_fixture(false);
        let (neg_report, neg_tail) =
            scan_boot_pi_dma_banks_with_tail_overlays(&rom_clean, &mut db_clean);
        assert_eq!(neg_report.admitted_banks, 0);
        assert!(
            neg_tail.is_none(),
            "overlay overlapping clean resident boot code must be refused"
        );
    }

    /// Clean-room recognized `osEPiStartDma` body (request types 15/16).
    fn epi_start_dma_body(callee_va: u32) -> Vec<u32> {
        vec![
            u_type(0x0f, 0, 2, 0x800a),       // lui   $v0, 0x800a
            i_type(0x23, 2, 2, 0x100),        // lw    $v0, 0x100($v0)
            i_type(0x09, 29, 29, -24),        // addiu $sp, $sp, -24
            i_type(0x2b, 29, 16, 16),         // sw    $s0, 16($sp)
            r_type(5, 0, 16, 0x21),           // addu  $s0, $a1, $zero
            i_type(0x05, 2, 0, 3),            // bne   $v0, $zero, +3
            i_type(0x2b, 29, 31, 20),         // sw    $ra, 20($sp)
            i_type(0x04, 0, 0, 10),           // beq   $zero, $zero, +10 (epilogue)
            i_type(0x09, 0, 2, -1),           // addiu $v0, $zero, -1
            i_type(0x05, 6, 0, 3),            // bne   $a2, $zero, +3
            i_type(0x2b, 16, 4, 0x14),        // sw    $a0, 0x14($s0)
            i_type(0x04, 0, 0, 2),            // beq   $zero, $zero, +2
            i_type(0x09, 0, 2, 15),           // addiu $v0, $zero, 15 (OS_MESG_TYPE_EDMAREAD)
            i_type(0x09, 0, 2, 16),           // addiu $v0, $zero, 16 (OS_MESG_TYPE_EDMAWRITE)
            i_type(0x29, 16, 2, 0),           // sh    $v0, 0($s0)
            jal(callee_va),                   // jal   send_mesg
            NOP,
            i_type(0x23, 29, 31, 20),         // lw    $ra, 20($sp)
            i_type(0x23, 29, 16, 16),         // lw    $s0, 16($sp)
            JR_RA,
            i_type(0x09, 29, 29, 24),         // addiu $sp, $sp, 24
        ]
    }

    /// Clean-room recognized `osCartRomInit()` initializing a static `OSPiHandle`
    /// at `handle_va` with `baseAddress = (base_addr_hi << 16)`.
    fn cart_rom_init_body(handle_va: u32, base_addr_hi: u16) -> Vec<u32> {
        let mut words = vec![
            i_type(0x09, 29, 29, -32),
            i_type(0x2b, 29, 31, 24),
        ];
        emit_const32(&mut words, 8, handle_va);
        words.extend([
            i_type(0x28, 8, 0, 4),                // sb    $zero, 4($t0)   (type = DEVICE_TYPE_CART)
            i_type(0x28, 8, 0, 9),                // sb    $zero, 9($t0)   (domain = PI_DOMAIN1)
            u_type(0x0f, 0, 9, base_addr_hi),     // lui   $t1, base_addr_hi
            i_type(0x2b, 8, 9, 12),               // sw    $t1, 12($t0)    (baseAddress)
            i_type(0x2b, 8, 0, 16),               // sw    $zero, 16($t0)  (speed = 0)
            u_type(0x0f, 0, 10, 0xa460),          // lui   $t2, 0xa460
            u_type(0x0d, 10, 11, 0x0010),         // ori   $t3, $t2, 0x10  (PI_STATUS)
            i_type(0x23, 11, 11, 0),
            u_type(0x0d, 10, 11, 0x0014),         // PI_BSD_DOM1_LAT
            u_type(0x0d, 10, 11, 0x0018),         // PI_BSD_DOM1_PWD
            u_type(0x0d, 10, 11, 0x001c),         // PI_BSD_DOM1_PGS
            u_type(0x0d, 10, 11, 0x0020),         // PI_BSD_DOM1_RLS
        ]);
        emit_const32(&mut words, 2, handle_va);
        words.extend([
            i_type(0x23, 29, 31, 24),
            JR_RA,
            i_type(0x09, 29, 29, 32),
        ]);
        words
    }

    fn cache_inval_leaf_body() -> Vec<u32> {
        vec![
            i_type(0x2f, 4, 17, 0), // cache 0x11, 0($a0)
            JR_RA,
            NOP,
        ]
    }

    #[test]
    fn direct_epi_start_dma_admits_cart_handle_and_rejects_non_cart_or_overlapping_writes() {
        const HANDLE_VA: u32 = 0x8008_1000;
        const MSG_VA: u32 = 0x8008_2000;
        const TARGET_VA: u32 = 0x8005_0000;
        const TARGET_ROM: usize = 0x0002_0000;
        const ALT_ROM: usize = 0x0003_0000;
        const BANK_LEN: u32 = 0x40;

        let build = |use_cart_base: bool,
                     direction: i16,
                     add_overlap_handle: Option<u32>|
         -> (NormalizedRom, FactDb) {
            let mut boot = vec![NOP; BOOT_LEN / 4];
            let init_off = 0x200usize;
            let epi_off = 0x280usize;
            let helper_off = 0x300usize;
            let init_va = BOOT_VA + init_off as u32 * 4;
            let epi_va = BOOT_VA + epi_off as u32 * 4;
            let helper_va = BOOT_VA + helper_off as u32 * 4;

            let mut entry = Vec::new();
            entry.extend([i_type(0x09, 29, 29, -32), i_type(0x2b, 29, 31, 24)]);
            entry.extend([jal(init_va), NOP]);
            // Direct osEPiStartDma(HANDLE_VA, MSG_VA, direction)
            emit_const32(&mut entry, 5, MSG_VA);
            emit_const32(&mut entry, 8, TARGET_VA);
            emit_const32(&mut entry, 9, TARGET_ROM as u32);
            emit_const32(&mut entry, 10, BANK_LEN);
            entry.extend([
                i_type(0x2b, 5, 8, 0x08),
                i_type(0x2b, 5, 9, 0x0c),
                i_type(0x2b, 5, 10, 0x10),
            ]);
            emit_const32(&mut entry, 4, HANDLE_VA);
            entry.extend([jal(epi_va), i_type(0x09, 0, 6, direction)]);
            if let Some(other_handle) = add_overlap_handle {
                emit_const32(&mut entry, 5, MSG_VA + 0x40);
                emit_const32(&mut entry, 8, TARGET_VA + 0x10);
                emit_const32(&mut entry, 9, ALT_ROM as u32);
                emit_const32(&mut entry, 10, BANK_LEN);
                entry.extend([
                    i_type(0x2b, 5, 8, 0x08),
                    i_type(0x2b, 5, 9, 0x0c),
                    i_type(0x2b, 5, 10, 0x10),
                ]);
                emit_const32(&mut entry, 4, other_handle);
                entry.extend([jal(epi_va), i_type(0x09, 0, 6, 0)]);
            }
            entry.extend([
                jal(TARGET_VA),
                NOP,
                i_type(0x23, 29, 31, 24),
                JR_RA,
                i_type(0x09, 29, 29, 32),
            ]);
            boot[0..entry.len()].copy_from_slice(&entry);

            let init_body = cart_rom_init_body(HANDLE_VA, if use_cart_base { 0xb000 } else { 0xa800 });
            boot[init_off..init_off + init_body.len()].copy_from_slice(&init_body);
            let epi_body = epi_start_dma_body(helper_va);
            boot[epi_off..epi_off + epi_body.len()].copy_from_slice(&epi_body);
            boot[helper_off] = JR_RA;

            let seg = [i_type(0x09, 0, 2, 7), JR_RA, NOP, NOP];
            build_rom_with_proven_boot(&boot, &[(TARGET_ROM, &seg), (ALT_ROM, &seg)])
        };

        // Positive: proven osCartRomInit handle (0xB000_0000) + OS_READ -> admitted.
        let (rom_ok, mut db_ok) = build(true, 0, None);
        let rep_ok = scan_boot_pi_dma_banks(&rom_ok, &mut db_ok);
        assert_eq!(rep_ok.candidate_loads, 1);
        assert_eq!(rep_ok.admitted_banks, 1);
        assert!(db_ok
            .proven_rom_mappings()
            .iter()
            .any(|f| matches!(f, Fact::RomMapping { bank, va_start, .. } if bank == "boot_pidma_0" && *va_start == TARGET_VA)));

        // Negative 1: non-cartridge domain handle (0xA800_0000 SRAM) -> rejected.
        let (rom_sram, mut db_sram) = build(false, 0, None);
        let rep_sram = scan_boot_pi_dma_banks(&rom_sram, &mut db_sram);
        assert_eq!(rep_sram.admitted_banks, 0);

        // Negative 2: OS_WRITE (direction = 1) -> rejected.
        let (rom_write, mut db_write) = build(true, 1, None);
        let rep_write = scan_boot_pi_dma_banks(&rom_write, &mut db_write);
        assert_eq!(rep_write.admitted_banks, 0);

        // Negative 3: overlapping valid cart load -> BOTH withheld.
        let (rom_ov, mut db_ov) = build(true, 0, Some(HANDLE_VA));
        let rep_ov = scan_boot_pi_dma_banks(&rom_ov, &mut db_ov);
        assert_eq!(rep_ov.overlapping_candidates_withheld, 2);
        assert_eq!(rep_ov.admitted_banks, 0);

        // Negative 4: valid cart load overlapped by an ineligible non-cart-handle
        // (unknown/SRAM handle) write to the same RDRAM span -> STILL withheld!
        let (rom_inelig_ov, mut db_inelig_ov) = build(true, 0, Some(0x8008_9990));
        let rep_inelig_ov = scan_boot_pi_dma_banks(&rom_inelig_ov, &mut db_inelig_ov);
        assert_eq!(rep_inelig_ov.overlapping_candidates_withheld, 1);
        assert_eq!(rep_inelig_ov.admitted_banks, 0);
    }

    #[test]
    fn two_level_epi_wrapper_with_global_cart_handle_admits_and_rejects_clobbered_slot() {
        const HANDLE_VA: u32 = 0x8008_1000;
        const SLOT_VA: u32 = 0x800a_73a0;
        const MSG_VA: u32 = 0x8013_96a0;
        const TARGET_VA: u32 = 0x8006_0000;
        const TARGET_ROM: usize = 0x0002_4000;
        const BANK_LEN: u32 = 0x40;

        let build = |clobber_slot: bool| -> (NormalizedRom, FactDb) {
            let mut boot = vec![NOP; BOOT_LEN / 4];
            let init_fn_off = 0x100usize;
            let l1_off = 0x140usize;
            let l2_off = 0x1c0usize;
            let cache_off = 0x200usize;
            let init_off = 0x240usize;
            let epi_off = 0x2c0usize;
            let helper_off = 0x340usize;

            let init_fn_va = BOOT_VA + init_fn_off as u32 * 4;
            let l1_va = BOOT_VA + l1_off as u32 * 4;
            let l2_va = BOOT_VA + l2_off as u32 * 4;
            let cache_va = BOOT_VA + cache_off as u32 * 4;
            let init_va = BOOT_VA + init_off as u32 * 4;
            let epi_va = BOOT_VA + epi_off as u32 * 4;
            let helper_va = BOOT_VA + helper_off as u32 * 4;

            // Entry: init gCartHandle, optionally clobber gCartHandle, call l2(rom, dram, len), call TARGET_VA.
            let mut entry = vec![i_type(0x09, 29, 29, -32), i_type(0x2b, 29, 31, 24)];
            entry.extend([jal(init_fn_va), NOP]);
            if clobber_slot {
                entry.extend([
                    u_type(0x0f, 0, 1, 0x800a),
                    i_type(0x2b, 1, 0, 0x73a0), // second write clobbers gCartHandle!
                ]);
            }
            emit_const32(&mut entry, 4, TARGET_ROM as u32);
            emit_const32(&mut entry, 5, TARGET_VA);
            emit_const32(&mut entry, 6, BANK_LEN);
            entry.extend([
                jal(l2_va),
                NOP,
                jal(TARGET_VA),
                NOP,
                i_type(0x23, 29, 31, 24),
                JR_RA,
                i_type(0x09, 29, 29, 32),
            ]);
            boot[0..entry.len()].copy_from_slice(&entry);

            // init_fn: gCartHandle = osCartRomInit()
            let init_fn = [
                i_type(0x09, 29, 29, -24),
                i_type(0x2b, 29, 31, 16),
                jal(init_va),
                NOP,
                i_type(0x23, 29, 31, 16),
                u_type(0x0f, 0, 1, 0x800a),
                i_type(0x2b, 1, 2, 0x73a0),
                JR_RA,
                i_type(0x09, 29, 29, 24),
            ];
            boot[init_fn_off..init_fn_off + init_fn.len()].copy_from_slice(&init_fn);

            // Level-1 wrapper: (a0=handle, a1=dir, a2=dram, a3=dev, sp+16=size)
            // Branches on dir for cache leaf, then fills static OSIoMesg at MSG_VA via (MSG_VA + 2) base!
            let mut l1 = vec![
                i_type(0x09, 29, 29, -40),
                i_type(0x2b, 29, 18, 24),
                i_type(0x23, 29, 18, 56),      // $s2 = caller sp+16 (size)
                i_type(0x2b, 29, 19, 28),
                r_type(4, 0, 19, 0x2d),        // daddu $s3, $a0, $zero (handle)
                i_type(0x2b, 29, 16, 16),
                r_type(5, 0, 16, 0x2d),        // daddu $s0, $a1, $zero (dir)
                i_type(0x2b, 29, 17, 20),
                r_type(6, 0, 17, 0x2d),        // daddu $s1, $a2, $zero (dram)
                i_type(0x2b, 29, 20, 32),
                r_type(7, 0, 20, 0x2d),        // daddu $s4, $a3, $zero (dev)
                i_type(0x05, 16, 0, 4),        // bne $s0, $zero, else
                i_type(0x2b, 29, 31, 36),
                r_type(17, 0, 4, 0x2d),
                jal(cache_va),
                r_type(18, 0, 5, 0x2d),
                // else / join:
                r_type(19, 0, 4, 0x2d),        // $a0 = handle
                u_type(0x0f, 0, 2, ((MSG_VA + 2) >> 16) as u16),
                u_type(0x0d, 2, 2, ((MSG_VA + 2) & 0xffff) as u16),
                i_type(0x09, 2, 5, -2),        // $a1 = MSG_VA
                r_type(16, 0, 6, 0x2d),        // $a2 = dir
                i_type(0x28, 2, 0, 0),         // sb $zero, 0($v0)
                i_type(0x2b, 2, 17, 6),        // sw dram, +8(mb)
                i_type(0x2b, 2, 20, 10),       // sw dev,  +12(mb)
                jal(epi_va),
                i_type(0x2b, 2, 18, 14),       // sw size, +16(mb) in delay slot
                i_type(0x23, 29, 31, 36),
                i_type(0x23, 29, 20, 32),
                i_type(0x23, 29, 19, 28),
                i_type(0x23, 29, 18, 24),
                i_type(0x23, 29, 17, 20),
                i_type(0x23, 29, 16, 16),
                JR_RA,
                i_type(0x09, 29, 29, 40),
            ];
            let _ = SLOT_VA;
            boot[l1_off..l1_off + l1.len()].copy_from_slice(&l1);
            l1.clear();

            // Level-2 cart-read wrapper: (a0=dev, a1=dram, a2=size) -> l1(*(gCartHandle), 0, dram, dev, size)
            let l2 = [
                i_type(0x09, 29, 29, -32),
                r_type(4, 0, 7, 0x2d),         // $a3 = dev
                r_type(5, 0, 2, 0x2d),         // $v0 = dram
                u_type(0x0f, 0, 4, 0x800a),
                i_type(0x23, 4, 4, 0x73a0),    // $a0 = *(gCartHandle)
                r_type(0, 0, 5, 0x2d),         // $a1 = 0 (OS_READ)
                i_type(0x2b, 29, 6, 16),       // 16($sp) = size
                i_type(0x2b, 29, 31, 24),
                jal(l1_va),
                r_type(2, 0, 6, 0x2d),         // $a2 = dram in delay slot
                i_type(0x23, 29, 31, 24),
                JR_RA,
                i_type(0x09, 29, 29, 32),
            ];
            boot[l2_off..l2_off + l2.len()].copy_from_slice(&l2);

            let cache_body = cache_inval_leaf_body();
            boot[cache_off..cache_off + cache_body.len()].copy_from_slice(&cache_body);
            let init_body = cart_rom_init_body(HANDLE_VA, 0xb000);
            boot[init_off..init_off + init_body.len()].copy_from_slice(&init_body);
            let epi_body = epi_start_dma_body(helper_va);
            boot[epi_off..epi_off + epi_body.len()].copy_from_slice(&epi_body);
            boot[helper_off] = JR_RA;

            let seg = [i_type(0x09, 0, 2, 42), JR_RA, NOP, NOP];
            build_rom_with_proven_boot(&boot, &[(TARGET_ROM, &seg)])
        };

        // Positive: single-writer gCartHandle + 2-level wrapper admits TARGET_VA.
        let (rom_ok, mut db_ok) = build(false);
        let rep_ok = scan_boot_pi_dma_banks(&rom_ok, &mut db_ok);
        assert_eq!(rep_ok.wrappers_verified, 1);
        assert_eq!(rep_ok.candidate_loads, 1);
        assert_eq!(rep_ok.admitted_banks, 1);
        assert!(db_ok
            .proven_rom_mappings()
            .iter()
            .any(|f| matches!(f, Fact::RomMapping { bank, va_start, .. } if bank == "boot_pidma_0" && *va_start == TARGET_VA)));

        // Negative: second store clobbers gCartHandle -> single-writer proof fails -> 0 admitted.
        let (rom_bad, mut db_bad) = build(true);
        let rep_bad = scan_boot_pi_dma_banks(&rom_bad, &mut db_bad);
        assert_eq!(rep_bad.wrappers_verified, 0);
        assert_eq!(rep_bad.admitted_banks, 0);
    }

    #[test]
    fn global_cart_handle_rejects_delay_slot_clobber_escape_and_callee_saved_write() {
        const HANDLE_VA: u32 = 0x8008_1000;
        const MSG_VA: u32 = 0x8013_96a0;
        const TARGET_VA: u32 = 0x8006_0000;
        const TARGET_ROM: usize = 0x0002_4000;
        const BANK_LEN: u32 = 0x40;

        #[derive(Clone, Copy)]
        enum Tamper {
            None,
            DelaySlotClobberInJrRa,
            DelaySlotAddressEscapeInJal,
            CalleeSavedStoreAcrossJal,
        }

        let build = |tamper: Tamper| -> (NormalizedRom, FactDb) {
            let mut boot = vec![NOP; BOOT_LEN / 4];
            let init_fn_off = 0x100usize;
            let l1_off = 0x140usize;
            let l2_off = 0x1c0usize;
            let tamper_off = 0x200usize;
            let init_off = 0x240usize;
            let epi_off = 0x2c0usize;
            let helper_off = 0x340usize;

            let init_fn_va = BOOT_VA + init_fn_off as u32 * 4;
            let l1_va = BOOT_VA + l1_off as u32 * 4;
            let l2_va = BOOT_VA + l2_off as u32 * 4;
            let init_va = BOOT_VA + init_off as u32 * 4;
            let epi_va = BOOT_VA + epi_off as u32 * 4;
            let helper_va = BOOT_VA + helper_off as u32 * 4;

            let mut entry = vec![i_type(0x09, 29, 29, -32), i_type(0x2b, 29, 31, 24)];
            entry.extend([jal(init_fn_va), NOP]);
            emit_const32(&mut entry, 4, TARGET_ROM as u32);
            emit_const32(&mut entry, 5, TARGET_VA);
            emit_const32(&mut entry, 6, BANK_LEN);
            entry.extend([
                jal(l2_va),
                NOP,
                jal(TARGET_VA),
                NOP,
                i_type(0x23, 29, 31, 24),
                JR_RA,
                i_type(0x09, 29, 29, 32),
            ]);
            boot[0..entry.len()].copy_from_slice(&entry);

            let init_fn = [
                i_type(0x09, 29, 29, -24),
                i_type(0x2b, 29, 31, 16),
                jal(init_va),
                NOP,
                i_type(0x23, 29, 31, 16),
                u_type(0x0f, 0, 1, 0x800a),
                i_type(0x2b, 1, 2, 0x73a0),
                JR_RA,
                i_type(0x09, 29, 29, 24),
            ];
            boot[init_fn_off..init_fn_off + init_fn.len()].copy_from_slice(&init_fn);

            let l1 = [
                i_type(0x09, 29, 29, -40),
                i_type(0x2b, 29, 18, 24),
                i_type(0x23, 29, 18, 56),
                i_type(0x2b, 29, 31, 36),
                u_type(0x0f, 0, 2, ((MSG_VA + 2) >> 16) as u16),
                u_type(0x0d, 2, 2, ((MSG_VA + 2) & 0xffff) as u16),
                r_type(5, 0, 8, 0x2d),
                i_type(0x09, 2, 5, -2),
                i_type(0x2b, 2, 6, 6),
                i_type(0x2b, 2, 7, 10),
                r_type(8, 0, 6, 0x2d),
                jal(epi_va),
                i_type(0x2b, 2, 18, 14),
                i_type(0x23, 29, 31, 36),
                i_type(0x23, 29, 18, 24),
                JR_RA,
                i_type(0x09, 29, 29, 40),
            ];
            boot[l1_off..l1_off + l1.len()].copy_from_slice(&l1);

            let l2 = [
                i_type(0x09, 29, 29, -32),
                r_type(4, 0, 7, 0x2d),
                r_type(5, 0, 2, 0x2d),
                u_type(0x0f, 0, 4, 0x800a),
                i_type(0x23, 4, 4, 0x73a0),
                r_type(0, 0, 5, 0x2d),
                i_type(0x2b, 29, 6, 16),
                i_type(0x2b, 29, 31, 24),
                jal(l1_va),
                r_type(2, 0, 6, 0x2d),
                i_type(0x23, 29, 31, 24),
                JR_RA,
                i_type(0x09, 29, 29, 32),
            ];
            boot[l2_off..l2_off + l2.len()].copy_from_slice(&l2);

            // Plant competing write or address escape elsewhere in `boot`.
            let tamper_seq: Vec<u32> = match tamper {
                Tamper::None => vec![],
                Tamper::DelaySlotClobberInJrRa => vec![
                    u_type(0x0f, 0, 1, 0x800a), // lui  $at, 0x800a
                    JR_RA,                      // jr   $ra
                    i_type(0x2b, 1, 0, 0x73a0), // sw   $zero, 0x73a0($at) in delay slot!
                ],
                Tamper::DelaySlotAddressEscapeInJal => vec![
                    u_type(0x0f, 0, 4, 0x800a), // lui   $a0, 0x800a
                    jal(helper_va),             // jal   helper
                    i_type(0x09, 4, 4, 0x73a0), // addiu $a0, $a0, 0x73a0 in delay slot!
                ],
                Tamper::CalleeSavedStoreAcrossJal => vec![
                    u_type(0x0f, 0, 16, 0x800a), // lui  $s0, 0x800a
                    jal(helper_va),              // jal  helper ($s0 preserved)
                    NOP,
                    i_type(0x2b, 16, 2, 0x73a0), // sw   $v0, 0x73a0($s0)
                ],
            };
            boot[tamper_off..tamper_off + tamper_seq.len()].copy_from_slice(&tamper_seq);

            let init_body = cart_rom_init_body(HANDLE_VA, 0xb000);
            boot[init_off..init_off + init_body.len()].copy_from_slice(&init_body);
            let epi_body = epi_start_dma_body(helper_va);
            boot[epi_off..epi_off + epi_body.len()].copy_from_slice(&epi_body);
            boot[helper_off] = JR_RA;

            let seg = [i_type(0x09, 0, 2, 99), JR_RA, NOP, NOP];
            build_rom_with_proven_boot(&boot, &[(TARGET_ROM, &seg)])
        };

        // Positive baseline: no tamper -> admitted.
        let (rom_ok, mut db_ok) = build(Tamper::None);
        let rep_ok = scan_boot_pi_dma_banks(&rom_ok, &mut db_ok);
        assert_eq!(rep_ok.wrappers_verified, 1);
        assert_eq!(rep_ok.admitted_banks, 1);

        // Negative controls: delay-slot clobber, delay-slot address escape, and
        // callee-saved store across jal MUST all reject `gCartHandle`.
        for tamper in [
            Tamper::DelaySlotClobberInJrRa,
            Tamper::DelaySlotAddressEscapeInJal,
            Tamper::CalleeSavedStoreAcrossJal,
        ] {
            let (rom_bad, mut db_bad) = build(tamper);
            let rep_bad = scan_boot_pi_dma_banks(&rom_bad, &mut db_bad);
            assert_eq!(rep_bad.wrappers_verified, 0);
            assert_eq!(rep_bad.admitted_banks, 0);
        }
    }

    #[test]
    fn epi_and_cart_rom_init_host_binding_recognizers_reject_duplicates_and_non_cart_bases() {
        let mut img = vec![NOP; 512];
        assert_eq!(discover_epi_start_dma_host_binding(&img, BOOT_VA), Ok(None));
        assert_eq!(discover_cart_rom_init_binding(&img, BOOT_VA), Ok(None));

        let epi = epi_start_dma_body(BOOT_VA + 0x400);
        img[0x20..0x20 + epi.len()].copy_from_slice(&epi);
        let found_epi = discover_epi_start_dma_host_binding(&img, BOOT_VA)
            .expect("unique osEPiStartDma")
            .expect("present");
        assert_eq!(found_epi.vram, BOOT_VA + 0x20 * 4);

        let cart = cart_rom_init_body(0x8008_1000, 0xb000);
        img[0x80..0x80 + cart.len()].copy_from_slice(&cart);
        let found_cart = discover_cart_rom_init_binding(&img, BOOT_VA)
            .expect("unique osCartRomInit")
            .expect("present");
        assert_eq!(found_cart.vram, BOOT_VA + 0x80 * 4);
        assert_eq!(found_cart.handle_vram, 0x8008_1000);

        // Negative: 64DD base (0xA600_0000) is never recognized as osCartRomInit.
        let mut dd_img = vec![NOP; 512];
        let dd = cart_rom_init_body(0x8008_1000, 0xa600);
        dd_img[0x80..0x80 + dd.len()].copy_from_slice(&dd);
        assert_eq!(discover_cart_rom_init_binding(&dd_img, BOOT_VA), Ok(None));

        // Negative: duplicate osEPiStartDma or osCartRomInit fails closed with
        // its own distinct error type/symbol.
        let mut dup_epi = img.clone();
        dup_epi[0x120..0x120 + epi.len()].copy_from_slice(&epi);
        assert!(matches!(
            discover_epi_start_dma_host_binding(&dup_epi, BOOT_VA),
            Err(crate::host_bindings::HostBindingDiscoveryError::NonUniqueSemanticMatch {
                symbol: crate::host_bindings::HostBindingSymbol::OsEPiStartDma,
                ..
            })
        ));

        let mut dup_cart = img.clone();
        dup_cart[0x140..0x140 + cart.len()].copy_from_slice(&cart);
        assert!(matches!(
            discover_cart_rom_init_binding(&dup_cart, BOOT_VA),
            Err(crate::host_bindings::CartRomInitDiscoveryError::NonUniqueCartRomInit { .. })
        ));
    }

    #[test]
    fn catalog_shared_slot_overlays_admit_disjoint_overlap_arena_and_reject_cross_kseg() {
        let pi_off = 0x200usize;
        let pi_va = BOOT_VA + (pi_off as u32) * 4;
        let pi_callee_va = pi_va + 0x100;

        let build_rom = |second_va: u32| {
            let mut boot = vec![NOP; BOOT_LEN / 4];
            let mut entry = Vec::new();
            entry.push(i_type(0x09, 29, 29, -0x30));

            // Overlay A: 0x8020_0000..0x8020_1000 from ROM 0x0010_0000
            emit_const32(&mut entry, 6, 0);
            emit_const32(&mut entry, 7, 0x0010_0000);
            emit_const32(&mut entry, 8, 0x8020_0000);
            entry.push(i_type(0x2b, 29, 8, 0x10));
            emit_const32(&mut entry, 9, 0x1000);
            entry.push(i_type(0x2b, 29, 9, 0x14));
            entry.push(jal(pi_va));
            entry.push(NOP);

            // Overlay B: overlaps A in physical RDRAM, larger extent 0x1800
            emit_const32(&mut entry, 6, 0);
            emit_const32(&mut entry, 7, 0x0010_2000);
            emit_const32(&mut entry, 8, second_va);
            entry.push(i_type(0x2b, 29, 8, 0x10));
            emit_const32(&mut entry, 9, 0x1800);
            entry.push(i_type(0x2b, 29, 9, 0x14));
            entry.push(jal(pi_va));
            entry.push(NOP);

            entry.push(jal(0x8020_0000));
            entry.push(NOP);
            entry.push(jal(0x8020_1200));
            entry.push(NOP);
            entry.push(JR_RA);
            entry.push(i_type(0x09, 29, 29, 0x30));

            boot[..entry.len()].copy_from_slice(&entry);
            let pi_body = pi_start_dma_body(pi_callee_va);
            boot[pi_off..pi_off + pi_body.len()].copy_from_slice(&pi_body);
            boot[pi_off + 0x40] = JR_RA;

            let mut ov_a = vec![NOP; 0x1000 / 4];
            ov_a[0] = i_type(0x09, 2, 0, 1); // addiu $v0, $zero, 1
            ov_a[1] = JR_RA;

            let mut ov_b = vec![NOP; 0x1800 / 4];
            ov_b[0] = i_type(0x09, 2, 0, 2); // addiu $v0, $zero, 2
            ov_b[1] = JR_RA;
            ov_b[0x1200 / 4] = i_type(0x09, 2, 0, 3);
            ov_b[0x1200 / 4 + 1] = JR_RA;

            build_rom_with_proven_boot(&boot, &[(0x10_0000, &ov_a), (0x10_2000, &ov_b)])
        };

        // Positive: same-KSEG0 shared-slot overlays are withheld by the
        // non-catalog scanner but admitted by the catalog-bound scanner with
        // conservative connected-arena `bss_end == 0x8020_1800` and untrimmed boot.
        let (rom, mut non_catalog_db) = build_rom(0x8020_0000);
        let non_catalog_report = scan_boot_pi_dma_banks(&rom, &mut non_catalog_db);
        assert_eq!(non_catalog_report.admitted_banks, 0);
        assert_eq!(non_catalog_report.overlapping_candidates_withheld, 2);

        let (rom, mut catalog_db) = build_rom(0x8020_0000);
        let (report, overlays) = scan_boot_pi_dma_banks_with_tail_overlays(&rom, &mut catalog_db);
        assert_eq!(report.admitted_banks, 2);
        let overlays = overlays.expect("shared-slot overlays must admit via catalog");
        assert_eq!(overlays.boot_trim_va_end, BOOT_VA + BOOT_LEN as u32);
        assert_eq!(overlays.recipes.len(), 2);
        for (_, recipe) in &overlays.recipes {
            assert_eq!(recipe.load_start, 0x8020_0000);
            assert_eq!(recipe.bss_end, 0x8020_1800);
        }

        // Negative: cross-KSEG physical alias (KSEG0 vs KSEG1) fails closed.
        let (cross_kseg_rom, mut cross_db) = build_rom(0xa020_0000);
        let (cross_report, cross_overlays) =
            scan_boot_pi_dma_banks_with_tail_overlays(&cross_kseg_rom, &mut cross_db);
        assert_eq!(cross_report.admitted_banks, 0);
        assert!(cross_overlays.is_none());
    }

    #[test]
    fn dominating_chain_handles_plain_branch_fallthrough_and_loop_invariants_and_rejects_violations()
    {
        let pi_off = 0x200usize;
        let pi_va = BOOT_VA + (pi_off as u32) * 4;
        let pi_callee_va = pi_va + 0x100;
        let helper_off = 0x180usize;
        let helper_va = BOOT_VA + (helper_off as u32) * 4;
        let wrapper_off = 0x100usize;
        let wrapper_va = BOOT_VA + (wrapper_off as u32) * 4;

        // 1-shot wrapper(dev=$a0, dram=$a1, size=$a2) -> osPiStartDma(&mb, 0, OS_READ, dev, dram, size, mq).
        let wrapper_body = [
            i_type(0x09, 29, 29, -0x30),
            i_type(0x2b, 29, 31, 0x2c),
            i_type(0x2b, 29, 5, 0x10), // sw $a1, 0x10($sp) (dram)
            i_type(0x2b, 29, 6, 0x14), // sw $a2, 0x14($sp) (size)
            r_type(4, 0, 7, 0x21),     // move $a3, $a0 (dev)
            i_type(0x09, 29, 4, 0x18), // $a0 = &mb
            r_type(0, 0, 5, 0x21),     // $a1 = 0 (pri)
            r_type(0, 0, 6, 0x21),     // $a2 = 0 (OS_READ)
            jal(pi_va),
            NOP,
            i_type(0x23, 29, 31, 0x2c),
            JR_RA,
            i_type(0x09, 29, 29, 0x30),
        ];

        // 1. Plain `beq $a2, $zero, +skip` fallthrough admits; `beql` (BranchLikely) rejects.
        for use_branch_likely in [false, true] {
            let mut boot = vec![NOP; BOOT_LEN / 4];
            let mut entry = Vec::new();
            entry.push(i_type(0x09, 29, 29, -0x20));
            entry.push(i_type(0x2b, 29, 31, 0x1c));
            emit_const32(&mut entry, 4, 0x0010_0000); // dev
            emit_const32(&mut entry, 5, 0x8020_0000); // dram
            emit_const32(&mut entry, 6, 0x1000); // size
            // Skip call if size == 0: `beq $a2, $zero, +3` vs `beql $a2, $zero, +3`.
            let br_op = if use_branch_likely { 0x14 } else { 0x04 };
            entry.push(i_type(br_op, 6, 0, 3));
            entry.push(NOP);
            entry.push(jal(wrapper_va));
            entry.push(NOP);
            entry.push(jal(0x8020_0000));
            entry.push(NOP);
            entry.push(i_type(0x23, 29, 31, 0x1c));
            entry.push(JR_RA);
            entry.push(i_type(0x09, 29, 29, 0x20));

            boot[..entry.len()].copy_from_slice(&entry);
            boot[wrapper_off..wrapper_off + wrapper_body.len()].copy_from_slice(&wrapper_body);
            let pi_body = pi_start_dma_body(pi_callee_va);
            boot[pi_off..pi_off + pi_body.len()].copy_from_slice(&pi_body);
            boot[pi_off + 0x40] = JR_RA;

            // Bank contains a `j` landing on `sb $v0, 0($v1)` (`0xa062_0000`),
            // verifying `bank_cfg_decodes_cleanly` permits KSEG1 `sb` collisions.
            let bank = [
                j(0x8020_0010),
                NOP,
                NOP,
                NOP,
                0xa062_0000, // sb $v0, 0($v1)
                JR_RA,
                NOP,
            ];
            let (rom, mut db) = build_rom_with_proven_boot(&boot, &[(0x10_0000, &bank)]);
            let report = scan_boot_pi_dma_banks(&rom, &mut db);
            if use_branch_likely {
                assert_eq!(
                    report.admitted_banks, 0,
                    "BranchLikely must not be treated as straight fallthrough"
                );
            } else {
                assert_eq!(
                    report.admitted_banks, 1,
                    "plain Branch fallthrough + j->sb bank must admit"
                );
            }
        }

        // 2. Natural-loop callee-saved preheader propagation (`$s4` set before loop,
        //    intervening `jal helper`, backedge `beq $zero, $zero, loop_hdr`):
        //    positive admits; clobbering `$s4` in loop body or loading from `$sp`
        //    between header and call fails closed.
        enum LoopMode {
            Valid,
            ClobberS4InLoop,
            LoadSpInHeaderToCall,
        }
        for mode in [
            LoopMode::Valid,
            LoopMode::ClobberS4InLoop,
            LoopMode::LoadSpInHeaderToCall,
        ] {
            let mut boot = vec![NOP; BOOT_LEN / 4];
            let mut entry = Vec::new();
            entry.push(i_type(0x09, 29, 29, -0x20));
            entry.push(i_type(0x2b, 29, 31, 0x1c));
            emit_const32(&mut entry, 20, 0x0010_0000); // $s4 = 0x0010_0000 in preheader
            let loop_hdr_idx = entry.len();
            entry.push(jal(helper_va)); // intervening direct call inside loop
            entry.push(NOP);
            if matches!(mode, LoopMode::LoadSpInHeaderToCall) {
                entry.push(i_type(0x23, 29, 8, 0x10)); // lw $t0, 0x10($sp)
            }
            entry.push(r_type(20, 0, 4, 0x21)); // move $a0, $s4
            emit_const32(&mut entry, 5, 0x8020_0000); // dram
            emit_const32(&mut entry, 6, 0x1000); // size
            entry.push(jal(wrapper_va));
            entry.push(NOP);
            entry.push(jal(0x8020_0000));
            entry.push(NOP);
            if matches!(mode, LoopMode::ClobberS4InLoop) {
                entry.push(i_type(0x09, 20, 20, 4)); // addiu $s4, $s4, 4 (clobbers $s4!)
            }
            let back_idx = entry.len();
            let disp = (loop_hdr_idx as isize - (back_idx as isize + 1)) as i16;
            entry.push(i_type(0x04, 0, 0, disp)); // b loop_hdr
            entry.push(NOP);

            boot[..entry.len()].copy_from_slice(&entry);
            boot[helper_off] = JR_RA;
            boot[wrapper_off..wrapper_off + wrapper_body.len()].copy_from_slice(&wrapper_body);
            let pi_body = pi_start_dma_body(pi_callee_va);
            boot[pi_off..pi_off + pi_body.len()].copy_from_slice(&pi_body);
            boot[pi_off + 0x40] = JR_RA;

            let bank = [i_type(0x09, 0, 2, 1), JR_RA, NOP];
            let (rom, mut db) = build_rom_with_proven_boot(&boot, &[(0x10_0000, &bank)]);
            let report = scan_boot_pi_dma_banks(&rom, &mut db);
            match mode {
                LoopMode::Valid => {
                    assert_eq!(
                        report.admitted_banks, 1,
                        "loop-invariant $s4 across natural loop header must admit"
                    );
                }
                LoopMode::ClobberS4InLoop => {
                    assert_eq!(
                        report.admitted_banks, 0,
                        "mutating $s4 inside loop body must fail closed"
                    );
                }
                LoopMode::LoadSpInHeaderToCall => {
                    assert_eq!(
                        report.admitted_banks, 0,
                        "loading via $sp between loop header and call must fail closed"
                    );
                }
            }
        }
    }

    #[test]
    fn supplementary_boot_pi_dma_admits_disjoint_bank_and_withholds_overlay_overlaps() {
        let pi_off = 0x200usize;
        let pi_va = BOOT_VA + (pi_off as u32) * 4;
        let pi_callee_va = pi_va + 0x100;

        let mut boot = vec![NOP; BOOT_LEN / 4];
        let mut entry = Vec::new();
        entry.push(i_type(0x09, 29, 29, -0x30));
        entry.push(i_type(0x2b, 29, 31, 0x2c));
        emit_const32(&mut entry, 6, 0);
        emit_const32(&mut entry, 7, 0x0010_0000);
        emit_const32(&mut entry, 8, 0x8020_0000);
        entry.push(i_type(0x2b, 29, 8, 0x10));
        emit_const32(&mut entry, 9, 0x1000);
        entry.push(i_type(0x2b, 29, 9, 0x14));
        entry.push(jal(pi_va));
        entry.push(NOP);
        entry.push(jal(0x8020_0000));
        entry.push(NOP);
        entry.push(i_type(0x23, 29, 31, 0x2c));
        entry.push(JR_RA);
        entry.push(i_type(0x09, 29, 29, 0x30));

        boot[..entry.len()].copy_from_slice(&entry);
        let pi_body = pi_start_dma_body(pi_callee_va);
        boot[pi_off..pi_off + pi_body.len()].copy_from_slice(&pi_body);
        boot[pi_off + 0x40] = JR_RA;
        let bank = [i_type(0x09, 0, 2, 7), JR_RA, NOP];

        // Positive: disjoint from excluded overlay ROM and RDRAM spans -> admitted with recipe.
        let (rom, mut db_ok) = build_rom_with_proven_boot(&boot, &[(0x10_0000, &bank)]);
        let (rep_ok, sup_ok) = scan_supplementary_boot_pi_dma_banks(
            &rom,
            &mut db_ok,
            &[(0x11_0000, 0x12_0000)],
            &[(0x0024_0000, 0x0025_0000)],
            &[],
            &[],
        );
        assert_eq!(rep_ok.admitted_banks, 1);
        let sup_ok = sup_ok.expect("disjoint supplementary bank must return recipe");
        assert_eq!(sup_ok.recipes.len(), 1);
        assert_eq!(sup_ok.recipes[0].1.load_start, 0x8020_0000);

        // Negative 1: overlapping excluded ROM span fails closed.
        let (rom, mut db_rom) = build_rom_with_proven_boot(&boot, &[(0x10_0000, &bank)]);
        let (rep_rom, sup_rom) = scan_supplementary_boot_pi_dma_banks(
            &rom,
            &mut db_rom,
            &[(0x10_0800, 0x11_0000)],
            &[(0x0024_0000, 0x0025_0000)],
            &[],
            &[],
        );
        assert_eq!(rep_rom.admitted_banks, 0);
        assert!(sup_rom.is_none());

        // Negative 2: overlapping excluded physical RDRAM span (e.g. overlay `.bss`) fails closed.
        let (rom, mut db_ram) = build_rom_with_proven_boot(&boot, &[(0x10_0000, &bank)]);
        let (rep_ram, sup_ram) = scan_supplementary_boot_pi_dma_banks(
            &rom,
            &mut db_ram,
            &[(0x11_0000, 0x12_0000)],
            &[(0x001f_f000, 0x0020_0400)],
            &[],
            &[],
        );
        assert_eq!(rep_ram.admitted_banks, 0);
        assert!(sup_ram.is_none());
    }

    #[test]
    fn wave4a_dominating_taken_branch_and_wrapper_call_guards() {
        // 1. DominatingChainIndex::dominating_slice_words recovers a constant set in a
        //    single-predecessor non-contiguous taken-branch block (omitting branch word,
        //    keeping its delay slot), and stops at a 2-predecessor diamond merge.
        let mut boot = vec![NOP; 0x80];
        let addr = |i: usize| BOOT_VA + (i as u32) * 4;
        // Block A (0..3): sets $a2 = 0x8020_1234 across taken branch + delay slot to C (idx 10).
        boot[0] = u_type(0x0f, 0, 6, 0x8020);
        boot[1] = i_type(0x04, 0, 0, (10 - 2) as i16); // b target=10
        boot[2] = i_type(0x09, 6, 6, 0x1234);          // delay slot: $a2 = 0x8020_1234
        // Block C (10..15): sets $a0, $a1, calls wrapper at idx 12.
        boot[10] = u_type(0x0f, 0, 4, 0x0010);
        boot[11] = u_type(0x0f, 0, 5, 0x0011);
        boot[12] = jal(addr(40));
        boot[13] = NOP;
        boot[14] = JR_RA;
        boot[40] = JR_RA;

        let boot_bytes: Vec<u8> = boot.iter().flat_map(|w| w.to_be_bytes()).collect();
        let cfg =
            crate::resolve::build_cfg_value_set_closed(BOOT_BANK, &boot_bytes, BOOT_VA, &[BOOT_VA])
                .cfg;
        let dom = DominatingChainIndex::build(&cfg, &[BOOT_VA]);
        let calls = dom.dominating_calls_to(addr(40));
        assert_eq!(calls.len(), 1);
        let (call_pc, slice_start, slice_end) = calls[0];
        let (virt_start, slice_words) = dom
            .dominating_slice_words(call_pc, slice_start, slice_end, &boot, BOOT_VA)
            .expect("taken-branch single-predecessor chain must build slice");
        let a2 = slice_pointer_arg_calls(
            &slice_words,
            VirtualAddress::new(virt_start),
            VirtualAddress::new(addr(40)),
            RDRAM_WINDOW_BYTES,
            6,
        )
        .expect("slice $a2");
        assert_eq!(a2.len(), 1);
        assert_eq!(a2[0].pointer.proven().map(|v| v.get()), Some(0x8020_1234));

        // 2-predecessor diamond merge: block 20 sets $a2=0x8020_0000 and branches to 30,
        // block 23 falls through to 30 -> 30 has 2 predecessors, so $a2 must NOT be pulled.
        let mut boot2 = boot.clone();
        boot2[0] = i_type(0x04, 0, 0, (20 - 1) as i16);
        boot2[1] = NOP;
        boot2[20] = u_type(0x0f, 0, 6, 0x8020);
        boot2[21] = i_type(0x05, 8, 0, (30 - 22) as i16);
        boot2[22] = NOP;
        boot2[23] = u_type(0x0f, 0, 6, 0x8030);
        boot2[24] = i_type(0x04, 0, 0, (30 - 25) as i16);
        boot2[25] = NOP;
        boot2[30] = jal(addr(40));
        boot2[31] = NOP;
        boot2[32] = JR_RA;
        let boot2_bytes: Vec<u8> = boot2.iter().flat_map(|w| w.to_be_bytes()).collect();
        let cfg2 = crate::resolve::build_cfg_value_set_closed(
            BOOT_BANK,
            &boot2_bytes,
            BOOT_VA,
            &[BOOT_VA],
        )
        .cfg;
        let dom2 = DominatingChainIndex::build(&cfg2, &[BOOT_VA]);
        let calls2 = dom2.dominating_calls_to(addr(40));
        assert_eq!(calls2.len(), 1);
        let (call_pc2, slice_start2, slice_end2) = calls2[0];
        let (virt_start2, diamond_words) = dom2
            .dominating_slice_words(call_pc2, slice_start2, slice_end2, &boot2, BOOT_VA)
            .expect("diamond block still yields local slice");
        let d_a2 = slice_pointer_arg_calls(
            &diamond_words,
            VirtualAddress::new(virt_start2),
            VirtualAddress::new(addr(40)),
            RDRAM_WINDOW_BYTES,
            6,
        )
        .expect("slice diamond $a2");
        assert_eq!(d_a2.len(), 1);
        assert_eq!(
            d_a2[0].pointer.proven().map(|v| v.get()),
            None,
            "2-predecessor merge diamond must NOT pull predecessor $a2 constant"
        );

        // 2. End-to-end production `scan_boot_pi_dma_banks` enforcement of
        //    `required_zero_arg` and `required_align_mask` (both straight-line
        //    W4-1a and chunked W4-1b wrappers, with real `osRecvMesg` discovery).
        let build_recv_body = |dis: u32, res: u32, yld: u32, pop: u32, start: u32| -> Vec<u32> {
            let mut w = vec![
                i_type(0x09, 29, 29, -40),
                i_type(0x2b, 29, 31, 36),
                i_type(0x2b, 29, 16, 32),
                i_type(0x2b, 29, 4, 40),
                i_type(0x2b, 29, 5, 44),
                i_type(0x2b, 29, 6, 48),
                jal(dis),
                NOP,
                r_type(2, 0, 16, 0x21),
                i_type(0x23, 29, 8, 40),
                i_type(0x23, 8, 9, 8),
                NOP,
                NOP,
                i_type(0x23, 29, 10, 48),
                NOP,
                NOP,
                jal(res),
                r_type(16, 0, 4, 0x21),
                i_type(0x09, 0, 2, -1),
                NOP,
                NOP,
                jal(yld),
                i_type(0x23, 29, 4, 40),
                i_type(0x23, 29, 8, 40),
                i_type(0x23, 29, 12, 44),
                NOP,
                NOP,
                i_type(0x23, 8, 13, 12),
                i_type(0x23, 8, 14, 20),
                (13 << 16) | (15 << 11) | (2 << 6),
                r_type(14, 15, 24, 0x21),
                i_type(0x23, 24, 25, 0),
                i_type(0x2b, 12, 25, 0),
                i_type(0x23, 8, 13, 12),
                i_type(0x09, 13, 13, 1),
                i_type(0x23, 8, 14, 16),
                r_type(13, 14, 0, 0x1a),
                0x0000_7810,
                i_type(0x2b, 8, 15, 12),
                i_type(0x23, 8, 9, 8),
                i_type(0x09, 9, 9, -1),
                i_type(0x2b, 8, 9, 8),
                i_type(0x23, 8, 10, 4),
                i_type(0x23, 10, 11, 0),
                NOP,
                NOP,
                jal(pop),
                i_type(0x23, 8, 4, 4),
                jal(start),
                r_type(2, 0, 4, 0x21),
                jal(res),
                r_type(16, 0, 4, 0x21),
                r_type(0, 0, 2, 0x21),
                i_type(0x23, 29, 16, 32),
                i_type(0x23, 29, 31, 36),
                JR_RA,
                i_type(0x09, 29, 29, 40),
            ];
            w[11] = i_type(0x05, 9, 0, 23 - 12);
            w[14] = i_type(0x05, 10, 0, 21 - 15);
            w[19] = i_type(0x04, 0, 0, 53 - 20);
            w[25] = i_type(0x04, 12, 0, 33 - 26);
            w[44] = i_type(0x04, 11, 0, 50 - 45);
            w
        };

        let run_e2e = |chunked: bool, flag_val: u16, dram_va: u32| -> usize {
            let mut b = vec![NOP; BOOT_LEN / 4];
            let a = |i: usize| BOOT_VA + (i as u32) * 4;
            let (w_i, pi_i, recv_i, hang_i) = (0x100usize, 0x200usize, 0x280usize, 0x300usize);
            let mut entry = Vec::new();
            emit_const32(&mut entry, 4, 0x0010_0000); // rom_start / dev
            if chunked {
                emit_const32(&mut entry, 5, dram_va);
                emit_const32(&mut entry, 6, 0x1800);
            } else {
                emit_const32(&mut entry, 5, 0x0010_1000); // rom_end
                emit_const32(&mut entry, 6, dram_va);
            }
            entry.push(i_type(0x09, 0, 7, flag_val as i16));
            entry.extend([
                jal(a(w_i)),
                NOP,
                jal(dram_va),
                NOP,
                jal(a(recv_i)),
                NOP,
                jal(a(pi_i)),
                NOP,
                JR_RA,
                NOP,
            ]);
            b[..entry.len()].copy_from_slice(&entry);

            if chunked {
                // Chunked wrapper with pre-loop align-hang (`andi 7; beq; jal hang`)
                // and pre-loop masked flag guard (`andi $a3, 2; beq`).
                let mut w = vec![
                    i_type(0x09, 29, 29, -64),
                    i_type(0x2b, 29, 31, 60),
                    r_type(4, 0, 16, 0x21),
                    r_type(5, 0, 17, 0x21),
                    r_type(6, 0, 18, 0x21),
                    i_type(0x0c, 5, 8, 7),
                    i_type(0x04, 8, 0, 3),
                    NOP,
                    jal(a(hang_i)),
                    NOP,
                    i_type(0x0c, 7, 9, 2),
                    i_type(0x04, 9, 0, 3),
                    NOP,
                    NOP,
                    NOP,
                ];
                let exit_br = w.len();
                w.extend([NOP, NOP]);
                let head = w.len();
                w.extend([
                    i_type(0x0b, 18, 2, 0x1001),
                    i_type(0x05, 2, 0, 2),
                    r_type(18, 0, 19, 0x21),
                    i_type(0x09, 0, 19, 0x1000),
                    r_type(0, 0, 6, 0x21),
                    r_type(16, 0, 7, 0x21),
                    i_type(0x2b, 29, 17, 16),
                    jal(a(pi_i)),
                    i_type(0x2b, 29, 19, 20),
                    jal(a(recv_i)),
                    i_type(0x09, 0, 6, 1),
                    r_type(16, 19, 16, 0x21),
                    r_type(17, 19, 17, 0x21),
                    r_type(18, 19, 18, 0x23),
                ]);
                let bi = w.len();
                w.extend([
                    i_type(0x05, 18, 0, (head as isize - bi as isize - 1) as i16),
                    NOP,
                ]);
                let ep = w.len();
                w[exit_br] = i_type(0x04, 18, 0, (ep - exit_br - 1) as i16);
                w.extend([i_type(0x23, 29, 31, 60), JR_RA, i_type(0x09, 29, 29, 64)]);
                b[w_i..w_i + w.len()].copy_from_slice(&w);
            } else {
                // Straight-line W4-1a wrapper: end - start, align-hang (mask 7) on dram,
                // and `bne $s3, $0, epilogue` requiring `$a3 == 0`.
                let w_clean = [
                    i_type(0x09, 29, 29, -0x30),
                    i_type(0x2b, 29, 31, 0x2c),
                    i_type(0x2b, 29, 19, 0x28),
                    r_type(7, 0, 19, 0x21),
                    i_type(0x0c, 6, 8, 7),
                    i_type(0x04, 8, 0, 3),
                    NOP,
                    jal(a(hang_i)),
                    NOP,
                    r_type(6, 0, 10, 0x21),
                    r_type(5, 4, 9, 0x23),
                    r_type(4, 0, 7, 0x21),
                    r_type(0, 0, 6, 0x25),
                    i_type(0x2b, 29, 10, 16),
                    jal(a(pi_i)),
                    i_type(0x2b, 29, 9, 20),
                    i_type(0x05, 19, 0, 3),
                    NOP,
                    jal(a(recv_i)),
                    i_type(0x09, 0, 6, 1),
                    i_type(0x23, 29, 31, 0x2c),
                    i_type(0x23, 29, 19, 0x28),
                    JR_RA,
                    i_type(0x09, 29, 29, 0x30),
                ];
                b[w_i..w_i + w_clean.len()].copy_from_slice(&w_clean);
            }

            let pi_body = pi_start_dma_body(a(pi_i + 0x40));
            b[pi_i..pi_i + pi_body.len()].copy_from_slice(&pi_body);
            for k in [pi_i + 0x40, 0x310, 0x318, 0x328, 0x330] {
                b[k] = JR_RA;
            }
            b[0x320] = 0x4200_0018; // eret yield stub so legacy path does not bypass
            let recv_body = build_recv_body(a(0x310), a(0x318), a(0x320), a(0x328), a(0x330));
            b[recv_i..recv_i + recv_body.len()].copy_from_slice(&recv_body);
            b[hang_i] = 0x0800_0000 | ((a(hang_i) >> 2) & 0x03ff_ffff);
            assert_eq!(
                discover_recv_mesg_host_binding(&b, BOOT_VA)
                    .ok()
                    .flatten()
                    .map(|x| x.vram),
                Some(a(recv_i))
            );
            let (rom, mut db) = build_rom_with_proven_boot(&b, &[(0x10_0000, &[JR_RA, NOP])]);
            scan_boot_pi_dma_banks(&rom, &mut db).admitted_banks
        };

        // Straight-line W4-1a production call-site enforcement:
        assert_eq!(run_e2e(false, 0, 0x8020_0000), 1, "aligned zero-flag straight-line call must admit");
        assert_eq!(run_e2e(false, 1, 0x8020_0000), 0, "nonzero flag straight-line call must reject");
        assert_eq!(run_e2e(false, 0, 0x8020_0004), 0, "unaligned dram straight-line call must reject");

        // Chunked W4-1b production call-site enforcement (including B3 align-hang):
        assert_eq!(run_e2e(true, 0, 0x8020_0000), 1, "aligned zero-flag chunked call must admit");
        assert_eq!(run_e2e(true, 2, 0x8020_0000), 0, "nonzero flag chunked call must reject");
        assert_eq!(run_e2e(true, 0, 0x8020_0004), 0, "unaligned dram chunked call must reject");
    }
}

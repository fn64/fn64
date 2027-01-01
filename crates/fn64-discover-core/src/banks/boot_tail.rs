//! Shared soundness validation for trimming the unexecuted stale tail of IPL3's
//! 1 MiB `boot` copy when an overlay (from deterministic boot capture,
//! recovered overlay tables, or constant `boot_pi_dma`) supersedes it.
//!
//! Resident `boot` code, proven entries, proven executable ranges, jump tables,
//! and intra-function branches/fallthroughs MUST stay strictly inside
//! `[boot.va_start, split)`. Only unexecuted, non-code trailing data/BSS
//! portions of the 1 MiB IPL3 copy may be trimmed so overlays occupying that
//! range compose cleanly through `GenerationTopologyV1` and
//! `BackedPrecompiledGenerationCatalogV1`.

use super::BOOT_BANK;
use crate::cfg::{BlockTerminator, Cfg, WordClass};
use crate::facts::FactDb;
use crate::hardware_address::direct_mapped_physical_span;
use crate::resolve::{
    build_cfg_value_set_closed, resolve_value_sets_with_unchanged_sources, IndirectProofState,
};
use crate::rom::NormalizedRom;
use crate::snapshot::derive_boot_authority_roots;
use fn64_cpu_runtime::decoder::decode;
use std::collections::{BTreeMap, BTreeSet};

/// Physical `boot` bank ROM and VA bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootRomSpan {
    pub rom_start: u32,
    pub rom_end: u32,
    pub va_start: u32,
    pub va_end: u32,
}

/// One overlay image slice evaluated against `boot`'s trimmed tail targets.
#[derive(Debug, Clone, Copy)]
pub struct OverlaySlice<'a> {
    pub va_start: u32,
    pub bytes: &'a [u8],
}

impl<'a> OverlaySlice<'a> {
    pub fn va_end(self) -> Option<u32> {
        let len = u32::try_from(self.bytes.len()).ok()?;
        self.va_start.checked_add(len)
    }

    pub fn contains(self, va: u32) -> bool {
        self.va_end()
            .is_some_and(|end| self.va_start <= va && va < end)
    }
}

/// Verified resident `boot` prefix `[boot.va_start, split)` and its outgoing
/// authoritative transfers into the trimmed tail `[split, boot.va_end)`.
#[derive(Debug, Clone)]
pub struct ResidentBootPrefixCheck {
    pub tail_targets: BTreeSet<u32>,
    pub prefix_cfg: Cfg,
}

/// Exact reason trimming `boot` at `split` was refused (fail-closed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootTailTrimRefusal {
    InvalidSplit,
    BootBytesUnavailable,
    EntryOutsidePrefix,
    ProvenEntryInTail { pc: u32 },
    ProvenExecutableRangeInTail { start: u32, end: u32 },
    ExecutedBootWordInTail { pa: u32 },
    AuthorityRootDerivationFailed,
    BlockRunsIntoTail { block_start: u32 },
    BranchIntoTail { block_start: u32, target: u32 },
    JumpTableMemoryInTail { site_pc: u32, memory_va: u32 },
    OverwrittenResidentPrefixWord { va: u32 },
    UncoveredTailTarget { target: u32 },
    TailHoldsCleanResidentCode,
}

impl std::fmt::Display for BootTailTrimRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidSplit => write!(f, "invalid split boundary"),
            Self::BootBytesUnavailable => write!(f, "boot ROM bytes unavailable"),
            Self::EntryOutsidePrefix => write!(f, "entry point outside resident boot prefix"),
            Self::ProvenEntryInTail { pc } => {
                write!(f, "proven boot entry 0x{pc:08x} lies in trimmed tail")
            }
            Self::ProvenExecutableRangeInTail { start, end } => {
                write!(
                    f,
                    "proven boot executable range [0x{start:08x}, 0x{end:08x}) extends into trimmed tail"
                )
            }
            Self::ExecutedBootWordInTail { pa } => {
                write!(
                    f,
                    "executed original boot word at physical 0x{pa:08x} lies in trimmed tail"
                )
            }
            Self::AuthorityRootDerivationFailed => {
                write!(f, "resident boot authority-root derivation failed")
            }
            Self::BlockRunsIntoTail { block_start } => {
                write!(
                    f,
                    "resident boot block at 0x{block_start:08x} runs or falls through into trimmed tail"
                )
            }
            Self::BranchIntoTail {
                block_start,
                target,
            } => {
                write!(
                    f,
                    "resident boot block at 0x{block_start:08x} branches to 0x{target:08x} in trimmed tail"
                )
            }
            Self::JumpTableMemoryInTail { site_pc, memory_va } => {
                write!(
                    f,
                    "resident boot indirect site 0x{site_pc:08x} reads jump-table memory 0x{memory_va:08x} in trimmed tail"
                )
            }
            Self::OverwrittenResidentPrefixWord { va } => {
                write!(
                    f,
                    "trimmed in-boot overwrite at 0x{va:08x} overlaps resident boot code, entry, or table"
                )
            }
            Self::UncoveredTailTarget { target } => {
                write!(f, "boot tail target 0x{target:08x} is uncovered by overlays")
            }
            Self::TailHoldsCleanResidentCode => {
                write!(f, "boot tail target decodes as clean resident boot code")
            }
        }
    }
}

/// Whether `cfg` decoded cleanly with at least one proven basic block and zero
/// invalid instructions, missing/prohibited delay slots, ran-off-end blocks,
/// self-referential branches, rejected targets, or unsupported delay entries.
pub(crate) fn cfg_decodes_cleanly(cfg: &Cfg, bank_bytes: &[u8], va_start: u32) -> bool {
    cfg.rejected_transfer_targets.is_empty()
        && cfg_blocks_decode_cleanly(cfg, bank_bytes, va_start)
}

/// Like [`cfg_decodes_cleanly`], permitting conservative `j`-target data-island
/// rejections (`cfg.rejected_transfer_targets`, e.g. `j` landing on an `sb`
/// opcode `0xa0xxxxxx` that collides with the KSEG1 pointer range) when every
/// reached block and delay slot decodes cleanly with zero unsupported delay
/// entries.
pub(crate) fn cfg_blocks_decode_cleanly(cfg: &Cfg, bank_bytes: &[u8], va_start: u32) -> bool {
    if cfg.blocks.is_empty() || !cfg.unsupported_delay_entries.is_empty() {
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

/// Verify that trimming resident `boot` to `[boot.va_start, split)` severs zero
/// proven resident `boot` code, entries, executable ranges, intra-function
/// branches/fallthroughs, jump tables, or empirically executed `boot` words.
pub fn validate_resident_boot_prefix_trim(
    rom: &NormalizedRom,
    facts: &FactDb,
    boot: BootRomSpan,
    split: u32,
    boot_executed_max_pa: Option<u32>,
) -> Result<ResidentBootPrefixCheck, BootTailTrimRefusal> {
    validate_resident_boot_prefix_trim_with_overwrites(
        rom,
        facts,
        boot,
        split,
        boot_executed_max_pa,
        &[],
        &[],
    )
}

/// Like [`validate_resident_boot_prefix_trim`], additionally proving that none
/// of the discarded/overwritten in-boot VA intervals in `trimmed_overwrites`
/// overlap any resident `boot` entry, executable range, reachable CFG block or
/// branch target, or indirect table/memory source inside `[boot.va_start, split)`,
/// and permitting an `Open` indirect call (`jalr`) whose tail memory slot is
/// provably non-executable in cold `boot` bytes (unaligned) and superseded in
/// `overlays` by a clean overlay function pointer.
pub fn validate_resident_boot_prefix_trim_with_overwrites(
    rom: &NormalizedRom,
    facts: &FactDb,
    boot: BootRomSpan,
    split: u32,
    boot_executed_max_pa: Option<u32>,
    overlays: &[OverlaySlice<'_>],
    trimmed_overwrites: &[(u32, u32)],
) -> Result<ResidentBootPrefixCheck, BootTailTrimRefusal> {
    if !split.is_multiple_of(4)
        || !boot.va_start.is_multiple_of(4)
        || !boot.va_end.is_multiple_of(4)
        || !(boot.va_start < split && split < boot.va_end)
    {
        return Err(BootTailTrimRefusal::InvalidSplit);
    }
    let Some(boot_phys) = direct_mapped_physical_span(boot.va_start, boot.va_end) else {
        return Err(BootTailTrimRefusal::InvalidSplit);
    };
    let expected_len = boot.va_end - boot.va_start;
    if boot.rom_end.checked_sub(boot.rom_start) != Some(expected_len) {
        return Err(BootTailTrimRefusal::BootBytesUnavailable);
    }
    let Some(boot_bytes) = rom
        .bytes
        .get(boot.rom_start as usize..boot.rom_end as usize)
    else {
        return Err(BootTailTrimRefusal::BootBytesUnavailable);
    };

    let Some(entry_point) = fn64_runtime::Ipl3Build::identify(&rom.bytes)
        .checked_effective_boot_entry(rom.header.entry_point)
    else {
        return Err(BootTailTrimRefusal::EntryOutsidePrefix);
    };
    if !(boot.va_start <= entry_point && entry_point < split) || !entry_point.is_multiple_of(4) {
        return Err(BootTailTrimRefusal::EntryOutsidePrefix);
    }
    for pc in facts.proven_function_entries(BOOT_BANK) {
        if pc < boot.va_start || pc >= split {
            return Err(BootTailTrimRefusal::ProvenEntryInTail { pc });
        }
    }
    for (start, end) in facts.proven_executable_ranges(BOOT_BANK) {
        if start < boot.va_start || end > split {
            return Err(BootTailTrimRefusal::ProvenExecutableRangeInTail { start, end });
        }
    }
    if let Some(max_pa) = boot_executed_max_pa {
        let prefix_phys_end = boot_phys.start + (split - boot.va_start);
        if max_pa >= prefix_phys_end {
            return Err(BootTailTrimRefusal::ExecutedBootWordInTail { pa: max_pa });
        }
    }

    let prefix_len = (split - boot.va_start) as usize;
    let prefix_bytes = &boot_bytes[..prefix_len];
    let Some(derived_roots) =
        derive_boot_authority_roots(prefix_bytes, boot.va_start, split, entry_point)
    else {
        return Err(BootTailTrimRefusal::AuthorityRootDerivationFailed);
    };
    let mut roots: BTreeSet<u32> = derived_roots.into_iter().collect();
    roots.extend(facts.proven_function_entries(BOOT_BANK));
    let root_vec: Vec<u32> = roots.into_iter().collect();
    let closure = build_cfg_value_set_closed(BOOT_BANK, prefix_bytes, boot.va_start, &root_vec);

    let in_tail = |va: u32| split <= va && va < boot.va_end;
    let mut tail_targets = BTreeSet::new();
    for block in &closure.cfg.blocks {
        match &block.terminator {
            BlockTerminator::RanOffEnd | BlockTerminator::MissingDelaySlot { .. } => {
                if block.end_va >= split.saturating_sub(4) {
                    return Err(BootTailTrimRefusal::BlockRunsIntoTail {
                        block_start: block.start_va,
                    });
                }
            }
            BlockTerminator::Fallthrough { next } => {
                if in_tail(*next) {
                    return Err(BootTailTrimRefusal::BlockRunsIntoTail {
                        block_start: block.start_va,
                    });
                }
            }
            BlockTerminator::UntakenBranch { fallthrough, .. } => {
                if in_tail(*fallthrough) {
                    return Err(BootTailTrimRefusal::BlockRunsIntoTail {
                        block_start: block.start_va,
                    });
                }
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
                if in_tail(*target) {
                    return Err(BootTailTrimRefusal::BranchIntoTail {
                        block_start: block.start_va,
                        target: *target,
                    });
                }
                if in_tail(*fallthrough) {
                    return Err(BootTailTrimRefusal::BlockRunsIntoTail {
                        block_start: block.start_va,
                    });
                }
            }
            BlockTerminator::UnconditionalBranch { target } => {
                if in_tail(*target) {
                    return Err(BootTailTrimRefusal::BranchIntoTail {
                        block_start: block.start_va,
                        target: *target,
                    });
                }
            }
            BlockTerminator::Call { target, next } => {
                if in_tail(*next) {
                    return Err(BootTailTrimRefusal::BlockRunsIntoTail {
                        block_start: block.start_va,
                    });
                }
                if in_tail(*target) && target.is_multiple_of(4) {
                    tail_targets.insert(*target);
                }
            }
            BlockTerminator::Tail { target } => {
                if in_tail(*target) && target.is_multiple_of(4) {
                    tail_targets.insert(*target);
                }
            }
            BlockTerminator::ResolvedIndirect { targets, .. } => {
                for &target in targets {
                    if in_tail(target) && target.is_multiple_of(4) {
                        tail_targets.insert(target);
                    }
                }
            }
            BlockTerminator::Return
            | BlockTerminator::Indirect { .. }
            | BlockTerminator::Eret
            | BlockTerminator::Trap
            | BlockTerminator::InvalidInstruction { .. }
            | BlockTerminator::ProhibitedDelaySlot { .. }
            | BlockTerminator::DataFence { .. }
            | BlockTerminator::SelfReferentialBranch { .. } => {}
        }
    }

    // Resolve indirect sites in `closure.cfg` (strictly `< split`) against the
    // FULL `boot_bytes` image so jump tables or `.rodata` pointer arrays living
    // inside `[split, boot.va_end)` are visible and fail closed rather than
    // silently degrading to open indirects on truncated `prefix_bytes`.
    let (full_indirect, unchanged_indirect_sources) =
        resolve_value_sets_with_unchanged_sources(&closure.cfg, boot_bytes, boot.va_start);
    for resolution in closure.indirect.iter().chain(full_indirect.iter()) {
        for &memory_va in &resolution.memory_sources {
            if in_tail(memory_va)
                && !is_overlay_owned_open_indirect_call_slot(
                    resolution,
                    memory_va,
                    &unchanged_indirect_sources,
                    boot.va_start,
                    boot_bytes,
                    overlays,
                )
            {
                return Err(BootTailTrimRefusal::JumpTableMemoryInTail {
                    site_pc: resolution.site_pc,
                    memory_va,
                });
            }
        }
    }

    check_overwrites_against_resident_prefix(
        facts,
        boot.va_start,
        split,
        entry_point,
        &closure.cfg,
        closure.indirect.iter().chain(full_indirect.iter()),
        trimmed_overwrites,
    )?;

    Ok(ResidentBootPrefixCheck {
        tail_targets,
        prefix_cfg: closure.cfg,
    })
}

/// Validate that discarded/overwritten in-boot VA intervals (for example, when
/// a leading trim shortened an in-boot-shadow span all the way to `boot.va_end`)
/// do not overlap any resident `boot` entry, executable range, CFG block/branch
/// target, or indirect table/memory source across the full `boot` bank.
pub fn validate_resident_boot_overwrites(
    rom: &NormalizedRom,
    facts: &FactDb,
    boot: BootRomSpan,
    trimmed_overwrites: &[(u32, u32)],
) -> Result<(), BootTailTrimRefusal> {
    if trimmed_overwrites.is_empty() {
        return Ok(());
    }
    if !boot.va_start.is_multiple_of(4)
        || !boot.va_end.is_multiple_of(4)
        || boot.va_start >= boot.va_end
    {
        return Err(BootTailTrimRefusal::InvalidSplit);
    }
    let expected_len = boot.va_end - boot.va_start;
    if boot.rom_end.checked_sub(boot.rom_start) != Some(expected_len) {
        return Err(BootTailTrimRefusal::BootBytesUnavailable);
    }
    let Some(boot_bytes) = rom
        .bytes
        .get(boot.rom_start as usize..boot.rom_end as usize)
    else {
        return Err(BootTailTrimRefusal::BootBytesUnavailable);
    };
    let Some(entry_point) = fn64_runtime::Ipl3Build::identify(&rom.bytes)
        .checked_effective_boot_entry(rom.header.entry_point)
    else {
        return Err(BootTailTrimRefusal::EntryOutsidePrefix);
    };
    if !(boot.va_start <= entry_point && entry_point < boot.va_end)
        || !entry_point.is_multiple_of(4)
    {
        return Err(BootTailTrimRefusal::EntryOutsidePrefix);
    }
    let Some(derived_roots) =
        derive_boot_authority_roots(boot_bytes, boot.va_start, boot.va_end, entry_point)
    else {
        return Err(BootTailTrimRefusal::AuthorityRootDerivationFailed);
    };
    let mut roots: BTreeSet<u32> = derived_roots.into_iter().collect();
    roots.extend(facts.proven_function_entries(BOOT_BANK));
    let root_vec: Vec<u32> = roots.into_iter().collect();
    let closure = build_cfg_value_set_closed(BOOT_BANK, boot_bytes, boot.va_start, &root_vec);
    check_overwrites_against_resident_prefix(
        facts,
        boot.va_start,
        boot.va_end,
        entry_point,
        &closure.cfg,
        closure.indirect.iter(),
        trimmed_overwrites,
    )
}

fn check_overwrites_against_resident_prefix<'a>(
    facts: &FactDb,
    prefix_start: u32,
    prefix_end: u32,
    entry_point: u32,
    prefix_cfg: &Cfg,
    resolutions: impl Iterator<Item = &'a crate::resolve::IndirectResolution>,
    trimmed_overwrites: &[(u32, u32)],
) -> Result<(), BootTailTrimRefusal> {
    if trimmed_overwrites.is_empty() {
        return Ok(());
    }
    let in_prefix = |va: u32| prefix_start <= va && va < prefix_end;
    let is_overwritten = |va: u32| {
        in_prefix(va)
            && trimmed_overwrites
                .iter()
                .any(|&(s, e)| s <= va && va < e)
    };
    let range_overwritten = |start: u32, end: u32| -> Option<u32> {
        let clamped_start = start.max(prefix_start);
        let clamped_end = end.min(prefix_end);
        if clamped_start >= clamped_end {
            return None;
        }
        trimmed_overwrites
            .iter()
            .filter_map(|&(s, e)| {
                let ov_s = clamped_start.max(s);
                let ov_e = clamped_end.min(e);
                (ov_s < ov_e).then_some(ov_s)
            })
            .min()
    };

    if is_overwritten(entry_point) {
        return Err(BootTailTrimRefusal::OverwrittenResidentPrefixWord { va: entry_point });
    }
    for pc in facts.proven_function_entries(BOOT_BANK) {
        if is_overwritten(pc) {
            return Err(BootTailTrimRefusal::OverwrittenResidentPrefixWord { va: pc });
        }
    }
    for (start, end) in facts.proven_executable_ranges(BOOT_BANK) {
        if let Some(va) = range_overwritten(start, end) {
            return Err(BootTailTrimRefusal::OverwrittenResidentPrefixWord { va });
        }
    }
    for block in &prefix_cfg.blocks {
        if let Some(va) = range_overwritten(block.start_va, block.end_va) {
            return Err(BootTailTrimRefusal::OverwrittenResidentPrefixWord { va });
        }
        match &block.terminator {
            BlockTerminator::Fallthrough { next }
            | BlockTerminator::UntakenBranch {
                fallthrough: next, ..
            } => {
                if is_overwritten(*next) {
                    return Err(BootTailTrimRefusal::OverwrittenResidentPrefixWord { va: *next });
                }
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
                if is_overwritten(*target) {
                    return Err(BootTailTrimRefusal::OverwrittenResidentPrefixWord { va: *target });
                }
                if is_overwritten(*fallthrough) {
                    return Err(BootTailTrimRefusal::OverwrittenResidentPrefixWord {
                        va: *fallthrough,
                    });
                }
            }
            BlockTerminator::UnconditionalBranch { target }
            | BlockTerminator::Tail { target } => {
                if is_overwritten(*target) {
                    return Err(BootTailTrimRefusal::OverwrittenResidentPrefixWord { va: *target });
                }
            }
            BlockTerminator::Call { target, next } => {
                if is_overwritten(*target) {
                    return Err(BootTailTrimRefusal::OverwrittenResidentPrefixWord { va: *target });
                }
                if is_overwritten(*next) {
                    return Err(BootTailTrimRefusal::OverwrittenResidentPrefixWord { va: *next });
                }
            }
            BlockTerminator::ResolvedIndirect { targets, .. } => {
                for &target in targets {
                    if is_overwritten(target) {
                        return Err(BootTailTrimRefusal::OverwrittenResidentPrefixWord {
                            va: target,
                        });
                    }
                }
            }
            BlockTerminator::Return
            | BlockTerminator::Indirect { .. }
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
    for (&va, &class) in &prefix_cfg.word_class {
        if class != WordClass::Unknown && is_overwritten(va) {
            return Err(BootTailTrimRefusal::OverwrittenResidentPrefixWord { va });
        }
    }
    for resolution in resolutions {
        for &memory_va in &resolution.memory_sources {
            let aligned = memory_va & !3;
            if is_overwritten(aligned) {
                return Err(BootTailTrimRefusal::OverwrittenResidentPrefixWord { va: aligned });
            }
        }
    }
    Ok(())
}

fn is_overlay_owned_open_indirect_call_slot(
    resolution: &crate::resolve::IndirectResolution,
    memory_va: u32,
    unchanged_indirect_sources: &BTreeMap<u32, u32>,
    boot_va_start: u32,
    boot_bytes: &[u8],
    overlays: &[OverlaySlice<'_>],
) -> bool {
    if resolution.state != IndirectProofState::Open || !resolution.via_call {
        return false;
    }
    if overlays.is_empty() || !memory_va.is_multiple_of(4) {
        return false;
    }
    // Require proven unchanged-load provenance: the target register at
    // `site_pc` must be the exact word loaded from `memory_va` on every
    // non-widened path (no arithmetic such as `addiu $t9, $t9, -1` that could
    // align an unaligned cold word into a valid resident target).
    if unchanged_indirect_sources.get(&resolution.site_pc) != Some(&memory_va)
        || resolution.memory_sources.as_slice() != [memory_va]
    {
        return false;
    }
    let Some(cold_off) = memory_va.checked_sub(boot_va_start) else {
        return false;
    };
    let Some(cold_bytes) = boot_bytes.get(cold_off as usize..cold_off as usize + 4) else {
        return false;
    };
    let cold_word = u32::from_be_bytes(cold_bytes.try_into().expect("four-byte cold word"));
    // VR4300 instruction fetch unconditionally traps with AdEL on any
    // non-4-byte-aligned PC under every virtual-memory / TLB configuration, so
    // an unaligned cold-ROM word cannot be a valid resident boot function
    // pointer; the call can execute without trapping only after an overlay
    // overwrites `memory_va`.
    if cold_word.is_multiple_of(4) {
        return false;
    }

    let mut covered_count = 0usize;
    for slot_ov in overlays {
        let Some(ov_off) = memory_va.checked_sub(slot_ov.va_start) else {
            continue;
        };
        let Some(ov_bytes) = slot_ov.bytes.get(ov_off as usize..ov_off as usize + 4) else {
            continue;
        };
        covered_count += 1;
        let target = u32::from_be_bytes(ov_bytes.try_into().expect("four-byte overlay word"));
        if target == cold_word || !target.is_multiple_of(4) {
            return false;
        }
        let target_clean = overlays.iter().any(|target_ov| {
            if !target_ov.contains(target) {
                return false;
            }
            let closure = build_cfg_value_set_closed(
                "boot_tail_overlay_indirect_probe",
                target_ov.bytes,
                target_ov.va_start,
                &[target],
            );
            cfg_blocks_decode_cleanly(&closure.cfg, target_ov.bytes, target_ov.va_start)
                && entry_has_nonzero_word(&closure.cfg, target_ov.bytes, target_ov.va_start, target)
        });
        if !target_clean {
            return false;
        }
    }
    covered_count > 0
}

fn entry_has_nonzero_word(cfg: &Cfg, bank_bytes: &[u8], va_start: u32, entry: u32) -> bool {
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

/// Verify that static overlays targeting `[split, boot.va_end)` supersede a
/// strictly stale, non-code IPL3 tail rather than real resident `boot` code.
///
/// When trimmed `boot` has zero transfers into `[split, boot.va_end)`, the tail
/// is statically unreachable and trimming is trivially sound. When trimmed
/// `boot` DOES call/jump into `[split, boot.va_end)`, trimming is permitted
/// ONLY when:
/// 1. Every target in `[split, boot.va_end)` is covered by at least one overlay
///    in `overlays` whose bytes decode cleanly at that target with non-zero
///    instructions; AND
/// 2. Decoding each target in `[split, boot.va_end)` independently inside raw
///    `boot` IPL3 tail bytes demonstrably fails clean resident-code checks
///    (invalid/prohibited/ran-off-end decode, all-zero entry, or an unmapped
///    target outside both `boot` and every overlay), preserving any genuine
///    `ResidentTail` function byte-for-byte even when mixed with stale entries.
pub fn validate_static_boot_tail_trim(
    rom: &NormalizedRom,
    facts: &FactDb,
    boot: BootRomSpan,
    split: u32,
    overlays: &[OverlaySlice<'_>],
    boot_executed_max_pa: Option<u32>,
) -> Result<ResidentBootPrefixCheck, BootTailTrimRefusal> {
    validate_static_boot_tail_trim_with_rom_spans(
        rom,
        facts,
        boot,
        split,
        overlays,
        &[],
        boot_executed_max_pa,
    )
}

/// Like [`validate_static_boot_tail_trim`], additionally accepting each
/// physical ROM-backed overlay's `(rom_start, rom_end, va_start)` span so a
/// stale IPL3 1 MiB tail byte range that lies inside a relocated overlay's
/// cartridge ROM image (strictly after all proven resident `boot` prefix code
/// in ROM, linked at a different delta than `boot`) is recognized as stale
/// IPL3 spillover rather than genuine resident `boot` code.
pub fn validate_static_boot_tail_trim_with_rom_spans(
    rom: &NormalizedRom,
    facts: &FactDb,
    boot: BootRomSpan,
    split: u32,
    overlays: &[OverlaySlice<'_>],
    overlay_rom_spans: &[(u32, u32, u32)],
    boot_executed_max_pa: Option<u32>,
) -> Result<ResidentBootPrefixCheck, BootTailTrimRefusal> {
    let check = validate_resident_boot_prefix_trim_with_overwrites(
        rom,
        facts,
        boot,
        split,
        boot_executed_max_pa,
        overlays,
        &[],
    )?;
    if check.tail_targets.is_empty() {
        return Ok(check);
    }

    let mut clean_tail_overlays: BTreeSet<usize> = BTreeSet::new();
    for &target in &check.tail_targets {
        let mut covered_cleanly = false;
        for (ov_idx, overlay) in overlays.iter().enumerate() {
            if !overlay.contains(target) {
                continue;
            }
            let closure = build_cfg_value_set_closed(
                "boot_tail_overlay_probe",
                overlay.bytes,
                overlay.va_start,
                &[target],
            );
            if cfg_blocks_decode_cleanly(&closure.cfg, overlay.bytes, overlay.va_start)
                && entry_has_nonzero_word(&closure.cfg, overlay.bytes, overlay.va_start, target)
            {
                covered_cleanly = true;
                clean_tail_overlays.insert(ov_idx);
            }
        }
        if !covered_cleanly {
            return Err(BootTailTrimRefusal::UncoveredTailTarget { target });
        }
    }

    let boot_delta = boot.va_start.wrapping_sub(boot.rom_start);
    let mut boot_max_prefix_va_end = boot.va_start;
    for (&va, &class) in &check.prefix_cfg.word_class {
        if class == WordClass::ProvenCode {
            boot_max_prefix_va_end = boot_max_prefix_va_end.max(va.saturating_add(4));
        }
    }
    for block in &check.prefix_cfg.blocks {
        boot_max_prefix_va_end = boot_max_prefix_va_end.max(block.end_va);
    }
    for pc in facts.proven_function_entries(BOOT_BANK) {
        if pc >= boot.va_start && pc < split {
            boot_max_prefix_va_end = boot_max_prefix_va_end.max(pc.saturating_add(4));
        }
    }
    for (start, end) in facts.proven_executable_ranges(BOOT_BANK) {
        if start >= boot.va_start && end <= split {
            boot_max_prefix_va_end = boot_max_prefix_va_end.max(end);
        }
    }
    let boot_max_prefix_rom_end = boot
        .rom_start
        .saturating_add(boot_max_prefix_va_end.saturating_sub(boot.va_start));

    let mut relocated_overlay_rom_spans: Vec<(u32, u32)> = Vec::new();
    for &(ov_rom_start, ov_rom_end, ov_va_start) in overlay_rom_spans {
        if ov_rom_start >= ov_rom_end
            || (ov_rom_end as usize) > rom.bytes.len()
            || !ov_rom_start.is_multiple_of(4)
            || !ov_rom_end.is_multiple_of(4)
            || !ov_va_start.is_multiple_of(4)
            || ov_va_start.wrapping_sub(ov_rom_start) == boot_delta
            || boot_max_prefix_rom_end > ov_rom_start
        {
            continue;
        }
        let Some(ov_bytes) = rom.bytes.get(ov_rom_start as usize..ov_rom_end as usize) else {
            continue;
        };
        let matching_clean_tail = overlays.iter().enumerate().any(|(ov_idx, ov)| {
            clean_tail_overlays.contains(&ov_idx)
                && ov.va_start == ov_va_start
                && ov.bytes == ov_bytes
        });
        let corroborated_at_ov_va = matching_clean_tail
            || crate::overlay_regions::descriptor_mapping_corroborated_probe(
                ov_bytes,
                ov_rom_start,
                ov_rom_end,
                ov_va_start,
            )
            .is_ok()
            || matches!(
                crate::delta_vote::infer_region_delta(
                    ov_bytes,
                    ov_rom_start,
                    &[],
                    &crate::delta_vote::DeltaVoteConfig::default(),
                )
                .outcome,
                crate::delta_vote::DeltaVoteOutcome::Admitted { va_start, .. }
                    if va_start == ov_va_start
            );
        if corroborated_at_ov_va {
            relocated_overlay_rom_spans.push((ov_rom_start, ov_rom_end));
        }
    }

    let boot_bytes = &rom.bytes[boot.rom_start as usize..boot.rom_end as usize];
    let target_is_mapped = |va: u32| {
        (boot.va_start <= va && va < boot.va_end) || overlays.iter().any(|ov| ov.contains(va))
    };

    for &target in &check.tail_targets {
        let target_boot_rom = boot.rom_start.checked_add(target.wrapping_sub(boot.va_start));
        let in_relocated_overlay_rom = target_boot_rom.is_some_and(|rom_off| {
            relocated_overlay_rom_spans
                .iter()
                .any(|&(s, e)| s <= rom_off && rom_off < e)
        });
        if in_relocated_overlay_rom {
            continue;
        }
        let raw_target_cfg =
            build_cfg_value_set_closed(BOOT_BANK, boot_bytes, boot.va_start, &[target]).cfg;
        let target_clean_decode = cfg_decodes_cleanly(&raw_target_cfg, boot_bytes, boot.va_start);
        let target_nonzero =
            entry_has_nonzero_word(&raw_target_cfg, boot_bytes, boot.va_start, target);
        let target_has_unmapped_target = raw_target_cfg.blocks.iter().any(|block| {
            if block.start_va < split {
                return false;
            }
            match &block.terminator {
                BlockTerminator::Call { target, .. }
                | BlockTerminator::Tail { target }
                | BlockTerminator::UnconditionalBranch { target }
                | BlockTerminator::Branch { target, .. }
                | BlockTerminator::BranchLikely { target, .. } => !target_is_mapped(*target),
                BlockTerminator::ResolvedIndirect { targets, .. } => {
                    targets.iter().any(|&t| !target_is_mapped(t))
                }
                _ => false,
            }
        });

        if target_clean_decode && target_nonzero && !target_has_unmapped_target {
            return Err(BootTailTrimRefusal::TailHoldsCleanResidentCode);
        }
    }

    Ok(check)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facts::{
        function_entry_subject, BankAddr, CandidateDetector, Fact, FunctionEntryEvidence,
        ProofState, RomAddressSpace,
    };
    use crate::rom::normalize;

    const BOOT_START: u32 = 0x8000_0400;
    const BOOT_LEN: u32 = 0x2000;
    const SPLIT: u32 = 0x8000_1400;

    fn put_u32(buf: &mut [u8], off: usize, word: u32) {
        buf[off..off + 4].copy_from_slice(&word.to_be_bytes());
    }

    fn boot_facts_with_entry(extra_proven_entry: Option<u32>) -> FactDb {
        let mut facts = FactDb::new();
        let mapping = facts.insert(Fact::RomMapping {
            bank: BOOT_BANK.to_owned(),
            rom_space: RomAddressSpace::Physical,
            rom_start: 0x1000,
            rom_end: 0x1000 + BOOT_LEN,
            va_start: BOOT_START,
            va_end: BOOT_START + BOOT_LEN,
        });
        facts
            .conclude(
                format!("bank:{BOOT_BANK}"),
                ProofState::Proven,
                vec![mapping],
                "test_boot",
            )
            .unwrap();
        let entry = BankAddr::new(BOOT_BANK, BOOT_START);
        let entry_fact = facts.insert(Fact::FunctionEntryClaim {
            target: entry.clone(),
            detector: CandidateDetector::HardwareEntrypoint,
            evidence: FunctionEntryEvidence::RomHeaderEntrypoint,
            proposed_state: ProofState::Proven,
        });
        facts
            .conclude(
                function_entry_subject(&entry),
                ProofState::Proven,
                vec![mapping, entry_fact],
                "test_boot_entry",
            )
            .unwrap();
        if let Some(pc) = extra_proven_entry {
            let target = BankAddr::new(BOOT_BANK, pc);
            let claim = facts.insert(Fact::FunctionEntryClaim {
                target: target.clone(),
                detector: CandidateDetector::HardwareEntrypoint,
                evidence: FunctionEntryEvidence::RomHeaderEntrypoint,
                proposed_state: ProofState::Proven,
            });
            facts
                .conclude(
                    function_entry_subject(&target),
                    ProofState::Proven,
                    vec![mapping, claim],
                    "test_extra_entry",
                )
                .unwrap();
        }
        facts
    }

    #[test]
    fn w7_boot_tail_trim_refuses_executed_boot_word_proven_entry_and_jump_table_in_tail() {
        let boot_span = BootRomSpan {
            rom_start: 0x1000,
            rom_end: 0x1000 + BOOT_LEN,
            va_start: BOOT_START,
            va_end: BOOT_START + BOOT_LEN,
        };

        // 1. Static tail trim below capture-executed DirectBootBank word MUST fail
        //    closed with ExecutedBootWordInTail.
        let mut raw = vec![0u8; 0x3000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, BOOT_START);
        put_u32(&mut raw, 0x1000, 0x03e0_0008); // jr $ra
        put_u32(&mut raw, 0x1004, 0x0000_0000); // nop
        let rom = normalize(&raw).unwrap();
        let facts = boot_facts_with_entry(None);
        let split_phys = SPLIT & 0x1fff_ffff;
        assert_eq!(
            validate_static_boot_tail_trim(&rom, &facts, boot_span, SPLIT, &[], Some(split_phys))
                .unwrap_err(),
            BootTailTrimRefusal::ExecutedBootWordInTail { pa: split_phys }
        );
        // Strictly below split_phys succeeds.
        assert!(validate_static_boot_tail_trim(
            &rom,
            &facts,
            boot_span,
            SPLIT,
            &[],
            Some(split_phys - 4),
        )
        .is_ok());

        // 2. Proven entry inside [split, boot_va_end) MUST fail with ProvenEntryInTail.
        let facts_with_tail_entry = boot_facts_with_entry(Some(SPLIT));
        assert_eq!(
            validate_resident_boot_prefix_trim(&rom, &facts_with_tail_entry, boot_span, SPLIT, None)
                .unwrap_err(),
            BootTailTrimRefusal::ProvenEntryInTail { pc: SPLIT }
        );

        // 3. Jump table in [split, boot_va_end) referenced by a resolved `jr` in
        //    resident boot MUST fail with JumpTableMemoryInTail.
        let mut raw_jt = vec![0u8; 0x3000];
        put_u32(&mut raw_jt, 0x00, 0x8037_1240);
        put_u32(&mut raw_jt, 0x08, BOOT_START);
        // Dispatch switch on $a0 in [0..2) reading jump table at 0x8000_1400 (SPLIT):
        //   0x8000_0400: sltiu $t0, $a0, 2        (0x2c88_0002)
        //   0x8000_0404: beq   $t0, $zero, +7     (0x1100_0007 -> 0x8000_0424)
        //   0x8000_0408: sll   $t1, $a0, 2        (0x0004_4880)
        //   0x8000_040c: lui   $t2, 0x8000        (0x3c0a_8000)
        //   0x8000_0410: addu  $t2, $t2, $t1      (0x0149_5021)
        //   0x8000_0414: lw    $t3, 0x1400($t2)   (0x8d4b_1400)
        //   0x8000_0418: jr    $t3                (0x0160_0008)
        //   0x8000_041c: nop                      (0x0000_0000)
        //   0x8000_0420: jr    $ra                (0x03e0_0008)
        //   0x8000_0424: jr    $ra                (0x03e0_0008)
        //   0x8000_0428: nop                      (0x0000_0000)
        let jt_code = [
            0x2c88_0002u32, // 0x8000_0400: sltiu $t0, $a0, 2
            0x1100_0008,    // 0x8000_0404: beq   $t0, $zero, +8 -> 0x8000_0428
            0x0004_4880,    // 0x8000_0408: sll   $t1, $a0, 2
            0x3c0a_8000,    // 0x8000_040c: lui   $t2, 0x8000
            0x0149_5021,    // 0x8000_0410: addu  $t2, $t2, $t1
            0x8d4b_1400,    // 0x8000_0414: lw    $t3, 0x1400($t2)
            0x0160_0008,    // 0x8000_0418: jr    $t3
            0x0000_0000,    // 0x8000_041c: nop
            0x03e0_0008,    // 0x8000_0420: jr    $ra
            0x0000_0000,    // 0x8000_0424: nop
            0x03e0_0008,    // 0x8000_0428: jr    $ra
            0x0000_0000,    // 0x8000_042c: nop
        ];
        for (idx, &w) in jt_code.iter().enumerate() {
            put_u32(&mut raw_jt, 0x1000 + idx * 4, w);
        }
        // Jump table entries at VA 0x8000_1400 (ROM 0x2000):
        put_u32(&mut raw_jt, 0x2000, 0x8000_0420);
        put_u32(&mut raw_jt, 0x2004, 0x8000_0428);
        let rom_jt = normalize(&raw_jt).unwrap();
        let err_jt =
            validate_resident_boot_prefix_trim(&rom_jt, &facts, boot_span, SPLIT, None)
                .unwrap_err();
        assert!(
            matches!(
                err_jt,
                BootTailTrimRefusal::JumpTableMemoryInTail {
                    memory_va: SPLIT,
                    ..
                }
            ),
            "jump table in tail must fail closed with JumpTableMemoryInTail, got {err_jt:?}"
        );
    }

    #[test]
    fn static_boot_tail_trim_refuses_mixed_resident_and_stale_targets() {
        // Boot prefix [0x8000_0400, 0x8000_1400) directly calls TWO targets inside
        // candidate tail [0x8000_1400, 0x8000_2400):
        //   - RESIDENT_TARGET (0x8000_1500): genuine returning resident function
        //     on raw boot bytes (`addiu $v0, $zero, 1; jr $ra; nop`).
        //   - STALE_TARGET (0x8000_1600): all-zero stale bytes in raw boot that
        //     run off the end of boot at 0x8000_2400.
        // Even though both targets are cleanly covered by the overlay slice and
        // STALE_TARGET fails raw-tail decode, checking each target independently
        // MUST refuse the trim because RESIDENT_TARGET holds clean resident code.
        const RESIDENT_TARGET: u32 = SPLIT + 0x100;
        const STALE_TARGET: u32 = SPLIT + 0x200;

        let jal = |target: u32| (3u32 << 26) | ((target & 0x0fff_ffff) >> 2);
        let addiu = |rs: u32, rt: u32, imm: i16| {
            (9u32 << 26) | (rs << 21) | (rt << 16) | (imm as u16 as u32)
        };
        let sw = |base: u32, rt: u32, off: i16| {
            (43u32 << 26) | (base << 21) | (rt << 16) | (off as u16 as u32)
        };
        let lw = |base: u32, rt: u32, off: i16| {
            (35u32 << 26) | (base << 21) | (rt << 16) | (off as u16 as u32)
        };

        let mut raw = vec![0u8; 0x3000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, BOOT_START);
        let put_va = |buf: &mut [u8], va: u32, word: u32| {
            put_u32(buf, 0x1000 + (va - BOOT_START) as usize, word);
        };

        // Resident boot entry calls both RESIDENT_TARGET and STALE_TARGET.
        put_va(&mut raw, BOOT_START, addiu(29, 29, -24));
        put_va(&mut raw, BOOT_START + 4, sw(29, 31, 20));
        put_va(&mut raw, BOOT_START + 8, jal(RESIDENT_TARGET));
        put_va(&mut raw, BOOT_START + 12, 0);
        put_va(&mut raw, BOOT_START + 16, jal(STALE_TARGET));
        put_va(&mut raw, BOOT_START + 20, 0);
        put_va(&mut raw, BOOT_START + 24, lw(29, 31, 20));
        put_va(&mut raw, BOOT_START + 28, 0x03e0_0008); // jr $ra
        put_va(&mut raw, BOOT_START + 32, addiu(29, 29, 24));

        // Genuine returning resident function at RESIDENT_TARGET in raw boot:
        put_va(&mut raw, RESIDENT_TARGET, addiu(0, 2, 1));
        put_va(&mut raw, RESIDENT_TARGET + 4, 0x03e0_0008);
        put_va(&mut raw, RESIDENT_TARGET + 8, 0);
        // STALE_TARGET..BOOT_END remains all zeros in raw boot.

        // Overlay cleanly covers both targets with returning functions.
        let mut overlay_bytes = vec![0u8; 0x1000];
        let put_ov = |buf: &mut [u8], va: u32, word: u32| {
            put_u32(buf, (va - SPLIT) as usize, word);
        };
        put_ov(&mut overlay_bytes, RESIDENT_TARGET, addiu(0, 2, 7));
        put_ov(&mut overlay_bytes, RESIDENT_TARGET + 4, 0x03e0_0008);
        put_ov(&mut overlay_bytes, RESIDENT_TARGET + 8, 0);
        put_ov(&mut overlay_bytes, STALE_TARGET, addiu(0, 2, 9));
        put_ov(&mut overlay_bytes, STALE_TARGET + 4, 0x03e0_0008);
        put_ov(&mut overlay_bytes, STALE_TARGET + 8, 0);

        let rom = normalize(&raw).unwrap();
        let facts = boot_facts_with_entry(None);
        let boot_span = BootRomSpan {
            rom_start: 0x1000,
            rom_end: 0x1000 + BOOT_LEN,
            va_start: BOOT_START,
            va_end: BOOT_START + BOOT_LEN,
        };
        let overlays = [OverlaySlice {
            va_start: SPLIT,
            bytes: &overlay_bytes,
        }];

        assert_eq!(
            validate_static_boot_tail_trim(&rom, &facts, boot_span, SPLIT, &overlays, None)
                .unwrap_err(),
            BootTailTrimRefusal::TailHoldsCleanResidentCode
        );

        // Control: once RESIDENT_TARGET is also zeroed in raw boot, the same
        // trim succeeds because every target fails raw-tail resident checks.
        put_va(&mut raw, RESIDENT_TARGET, 0);
        put_va(&mut raw, RESIDENT_TARGET + 4, 0);
        let rom_stale = normalize(&raw).unwrap();
        assert!(
            validate_static_boot_tail_trim(&rom_stale, &facts, boot_span, SPLIT, &overlays, None)
                .is_ok()
        );
    }

    #[test]
    fn boot_tail_trim_refuses_reachable_open_indirect_but_allows_provably_unreachable_empty_loop() {
        let boot_span = BootRomSpan {
            rom_start: 0x1000,
            rom_end: 0x1000 + BOOT_LEN,
            va_start: BOOT_START,
            va_end: BOOT_START + BOOT_LEN,
        };
        let facts = boot_facts_with_entry(None);

        // 1. Negative control: a reachable `Open` indirect call reading a
        //    resident tail pointer (`lw $t9, 0x1400($t0); jalr $t9`) MUST fail
        //    closed with JumpTableMemoryInTail (no blanket Open exemption).
        let mut raw_open = vec![0u8; 0x3000];
        put_u32(&mut raw_open, 0x00, 0x8037_1240);
        put_u32(&mut raw_open, 0x08, BOOT_START);
        let reachable_open = [
            0x3c08_8000u32, // 0x8000_0400: lui  $t0, 0x8000
            0x8d19_1400,    // 0x8000_0404: lw   $t9, 0x1400($t0) (reads SPLIT)
            0x0320_f809,    // 0x8000_0408: jalr $t9
            0x0000_0000,    // 0x8000_040c: nop
            0x03e0_0008,    // 0x8000_0410: jr   $ra
            0x0000_0000,    // 0x8000_0414: nop
        ];
        for (idx, &w) in reachable_open.iter().enumerate() {
            put_u32(&mut raw_open, 0x1000 + idx * 4, w);
        }
        put_u32(&mut raw_open, 0x2000, 0x8000_0410);
        let rom_open = normalize(&raw_open).unwrap();
        let mut clean_overlay = vec![0u8; 0x100];
        put_u32(&mut clean_overlay, 0x00, SPLIT + 0x10);
        put_u32(&mut clean_overlay, 0x10, 0x2402_0007); // addiu $v0, $zero, 7
        put_u32(&mut clean_overlay, 0x14, 0x03e0_0008); // jr    $ra
        put_u32(&mut clean_overlay, 0x18, 0x0000_0000); // nop
        let overlays = [OverlaySlice {
            va_start: SPLIT,
            bytes: &clean_overlay,
        }];
        assert_eq!(
            validate_resident_boot_prefix_trim(&rom_open, &facts, boot_span, SPLIT, None)
                .unwrap_err(),
            BootTailTrimRefusal::JumpTableMemoryInTail {
                site_pc: BOOT_START + 8,
                memory_va: SPLIT,
            }
        );
        // Even with a clean overlay covering SPLIT, an aligned cold-ROM pointer
        // (`0x8000_0410`) is still rejected as JumpTableMemoryInTail.
        assert_eq!(
            validate_resident_boot_prefix_trim_with_overwrites(
                &rom_open,
                &facts,
                boot_span,
                SPLIT,
                None,
                &overlays,
                &[],
            )
            .unwrap_err(),
            BootTailTrimRefusal::JumpTableMemoryInTail {
                site_pc: BOOT_START + 8,
                memory_va: SPLIT,
            }
        );

        // 1b. Negative control: an unaligned cold-ROM word (`0x1440_0011`) still
        //     fails closed when there is no covering overlay, when the site is an
        //     intra-function `jr` (not `jalr`), or when the overlay word does not
        //     point to clean overlay code.
        let mut raw_unaligned = raw_open.clone();
        put_u32(&mut raw_unaligned, 0x2000, 0x1440_0011);
        let rom_unaligned = normalize(&raw_unaligned).unwrap();
        assert_eq!(
            validate_resident_boot_prefix_trim(&rom_unaligned, &facts, boot_span, SPLIT, None)
                .unwrap_err(),
            BootTailTrimRefusal::JumpTableMemoryInTail {
                site_pc: BOOT_START + 8,
                memory_va: SPLIT,
            }
        );
        let mut bad_overlay = clean_overlay.clone();
        put_u32(&mut bad_overlay, 0x00, BOOT_START); // points outside overlay
        let bad_overlays = [OverlaySlice {
            va_start: SPLIT,
            bytes: &bad_overlay,
        }];
        assert_eq!(
            validate_resident_boot_prefix_trim_with_overwrites(
                &rom_unaligned,
                &facts,
                boot_span,
                SPLIT,
                None,
                &bad_overlays,
                &[],
            )
            .unwrap_err(),
            BootTailTrimRefusal::JumpTableMemoryInTail {
                site_pc: BOOT_START + 8,
                memory_va: SPLIT,
            }
        );
        let mut raw_jr = raw_unaligned.clone();
        put_u32(&mut raw_jr, 0x1008, 0x0320_0008); // jr $t9 (via_call = false)
        let rom_jr = normalize(&raw_jr).unwrap();
        assert_eq!(
            validate_resident_boot_prefix_trim_with_overwrites(
                &rom_jr,
                &facts,
                boot_span,
                SPLIT,
                None,
                &overlays,
                &[],
            )
            .unwrap_err(),
            BootTailTrimRefusal::JumpTableMemoryInTail {
                site_pc: BOOT_START + 8,
                memory_va: SPLIT,
            }
        );

        // 1c. Negative control: arithmetic on an unaligned cold-ROM word
        //     (`lw $t9, 0x1400($t0)` of `0x8000_0411` + `addiu $t9, $t9, -1`
        //     producing valid resident PC `0x8000_0410` + `jalr $t9`) clears
        //     unchanged-load provenance and MUST fail closed even with a clean
        //     overlay covering `SPLIT`.
        let mut raw_arith = vec![0u8; 0x3000];
        put_u32(&mut raw_arith, 0x00, 0x8037_1240);
        put_u32(&mut raw_arith, 0x08, BOOT_START);
        let arith_open = [
            0x3c08_8000u32, // 0x8000_0400: lui   $t0, 0x8000
            0x8d19_1400,    // 0x8000_0404: lw    $t9, 0x1400($t0) (reads 0x8000_0411)
            0x2739_ffff,    // 0x8000_0408: addiu $t9, $t9, -1 -> 0x8000_0410!
            0x0320_f809,    // 0x8000_040c: jalr  $t9
            0x0000_0000,    // 0x8000_0410: nop
            0x03e0_0008,    // 0x8000_0414: jr    $ra
            0x0000_0000,    // 0x8000_0418: nop
        ];
        for (idx, &w) in arith_open.iter().enumerate() {
            put_u32(&mut raw_arith, 0x1000 + idx * 4, w);
        }
        put_u32(&mut raw_arith, 0x2000, 0x8000_0411);
        let rom_arith = normalize(&raw_arith).unwrap();
        assert_eq!(
            validate_resident_boot_prefix_trim_with_overwrites(
                &rom_arith,
                &facts,
                boot_span,
                SPLIT,
                None,
                &overlays,
                &[],
            )
            .unwrap_err(),
            BootTailTrimRefusal::JumpTableMemoryInTail {
                site_pc: BOOT_START + 0x0c,
                memory_va: SPLIT,
            }
        );

        // 1d. Positive control: a reachable `Open` `jalr` reading a tail slot
        //     with unchanged-load provenance whose cold-ROM word is unaligned
        //     (`0x1440_0011`, hardware-impossible resident PC) AND whose
        //     covering overlay replaces it with a clean overlay entry
        //     (`SPLIT + 0x10`) passes.
        assert!(validate_resident_boot_prefix_trim_with_overwrites(
            &rom_unaligned,
            &facts,
            boot_span,
            SPLIT,
            None,
            &overlays,
            &[],
        )
        .is_ok());

        // 2. Positive control: a statically provable empty `[start, end)` loop
        //    (`$s0 == $s1 == SPLIT`, `sltu $v0, $s0, $s1; beq $v0, $zero, exit`)
        //    folds `sltu` on canonical sign-extended 32-bit addresses to 0 and
        //    proves the loop body unreachable, so trimming at `SPLIT` succeeds.
        let mut raw = vec![0u8; 0x3000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, BOOT_START);
        let empty_ctor_loop = [
            0x3c02_8000u32, // lui   $v0, 0x8000
            0x2450_1400,    // addiu $s0, $v0, 0x1400 (SPLIT)
            0x2451_1400,    // addiu $s1, $v0, 0x1400 (SPLIT)
            0x0211_102b,    // sltu  $v0, $s0, $s1 (folds to 0!)
            0x1040_0007,    // beq   $v0, $zero, +7 -> exit (always taken)
            0x0000_0000,    // nop
            0x8e02_0000,    // lw    $v0, 0($s0) (provably unreachable)
            0x1040_0003,    // beq   $v0, $zero, +3
            0x2610_0010,    // addiu $s0, $s0, 16
            0x0040_f809,    // jalr  $v0
            0x0000_0000,    // nop
            0x0211_102b,    // sltu  $v0, $s0, $s1
            0x1440_fff9,    // bne   $v0, $zero, -7
            0x0000_0000,    // nop
            0x03e0_0008,    // jr    $ra
            0x0000_0000,    // nop
        ];
        for (idx, &w) in empty_ctor_loop.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + idx * 4, w);
        }
        put_u32(&mut raw, 0x2000, 0x1440_000d);
        let rom = normalize(&raw).unwrap();
        assert!(validate_resident_boot_prefix_trim(&rom, &facts, boot_span, SPLIT, None).is_ok());

        // Typed Display formatting preserves refusal kind and offending hex address.
        let refusal = BootTailTrimRefusal::JumpTableMemoryInTail {
            site_pc: 0x8000_0418,
            memory_va: SPLIT,
        };
        let rendered = refusal.to_string();
        assert!(rendered.contains("0x80000418") && rendered.contains("0x80001400"));
        let overwrite_refusal = BootTailTrimRefusal::OverwrittenResidentPrefixWord {
            va: SPLIT - 0x10,
        };
        assert!(overwrite_refusal.to_string().contains("0x800013f0"));
    }

    #[test]
    fn static_boot_tail_trim_with_rom_spans_exempts_relocated_overlay_rom_and_rejects_resident_tail()
    {
        const BOOT_START: u32 = 0x8000_0400;
        const BOOT_LEN: u32 = 0x2000;
        const SPLIT: u32 = BOOT_START + 0x0800; // ROM 0x1800
        const TAIL_TARGET: u32 = SPLIT + 0x0200; // ROM 0x1a00
        const OV_ROM_START: u32 = 0x1900; // Strictly inside boot's 1 MiB ROM tail!
        const OV_ROM_END: u32 = 0x2100;
        const OV_VA_START: u32 = SPLIT; // Relocated to 0x8000_0c00 (delta != boot delta)

        let put_u32 = |buf: &mut [u8], off: usize, word: u32| {
            buf[off..off + 4].copy_from_slice(&word.to_be_bytes());
        };
        let jal = |target: u32| -> u32 { (3 << 26) | ((target >> 2) & 0x03ff_ffff) };

        let mut raw = vec![0u8; 0x4000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, BOOT_START);
        // Boot prefix at ROM 0x1000..0x1018 calls TAIL_TARGET and returns.
        put_u32(&mut raw, 0x1000, 0x27bd_fff0);
        put_u32(&mut raw, 0x1004, 0xafbf_000c);
        put_u32(&mut raw, 0x1008, jal(TAIL_TARGET));
        put_u32(&mut raw, 0x100c, 0x0000_0000);
        put_u32(&mut raw, 0x1010, 0x8fbf_000c);
        put_u32(&mut raw, 0x1014, 0x03e0_0008);
        put_u32(&mut raw, 0x1018, 0x27bd_0010);

        // Place clean MIPS code at ROM 0x1a00 (raw boot's TAIL_TARGET offset AND
        // inside OV_ROM_START..OV_ROM_END) AND at OV_ROM_START + 0x200 (0x1b00,
        // the relocated overlay's view of TAIL_TARGET).
        put_u32(&mut raw, 0x1a00, 0x2402_0001);
        put_u32(&mut raw, 0x1a04, 0x03e0_0008);
        put_u32(&mut raw, 0x1a08, 0x0000_0000);
        put_u32(&mut raw, 0x1b00, 0x2402_0002);
        put_u32(&mut raw, 0x1b04, 0x03e0_0008);
        put_u32(&mut raw, 0x1b08, 0x0000_0000);

        let rom = normalize(&raw).unwrap();
        let facts = FactDb::new();
        let boot_span = BootRomSpan {
            rom_start: 0x1000,
            rom_end: 0x1000 + BOOT_LEN,
            va_start: BOOT_START,
            va_end: BOOT_START + BOOT_LEN,
        };
        let overlays = [OverlaySlice {
            va_start: OV_VA_START,
            bytes: &rom.bytes[OV_ROM_START as usize..OV_ROM_END as usize],
        }];

        // Without overlay ROM span evidence, raw boot decodes cleanly at TAIL_TARGET -> refused.
        assert_eq!(
            validate_static_boot_tail_trim(&rom, &facts, boot_span, SPLIT, &overlays, None)
                .unwrap_err(),
            BootTailTrimRefusal::TailHoldsCleanResidentCode
        );

        // Positive: relocated overlay ROM span strictly after boot prefix exempts TAIL_TARGET.
        assert!(validate_static_boot_tail_trim_with_rom_spans(
            &rom,
            &facts,
            boot_span,
            SPLIT,
            &overlays,
            &[(OV_ROM_START, OV_ROM_END, OV_VA_START)],
            None,
        )
        .is_ok());

        // Negative 1: same link delta as boot (not relocated) MUST still refuse.
        let same_delta_va = BOOT_START + (OV_ROM_START - 0x1000);
        assert_eq!(
            validate_static_boot_tail_trim_with_rom_spans(
                &rom,
                &facts,
                boot_span,
                SPLIT,
                &overlays,
                &[(OV_ROM_START, OV_ROM_END, same_delta_va)],
                None,
            )
            .unwrap_err(),
            BootTailTrimRefusal::TailHoldsCleanResidentCode
        );

        // Negative 2: overlay ROM span overlapping boot's proven prefix MUST still refuse.
        assert_eq!(
            validate_static_boot_tail_trim_with_rom_spans(
                &rom,
                &facts,
                boot_span,
                SPLIT,
                &overlays,
                &[(0x1008, OV_ROM_END, OV_VA_START)],
                None,
            )
            .unwrap_err(),
            BootTailTrimRefusal::TailHoldsCleanResidentCode
        );

        // Negative 3: target ROM offset strictly before overlay ROM start MUST still refuse.
        assert_eq!(
            validate_static_boot_tail_trim_with_rom_spans(
                &rom,
                &facts,
                boot_span,
                SPLIT,
                &overlays,
                &[(0x1a04, OV_ROM_END, OV_VA_START)],
                None,
            )
            .unwrap_err(),
            BootTailTrimRefusal::TailHoldsCleanResidentCode
        );
    }
}

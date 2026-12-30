//! Sound reconciliation of deterministic boot-capture banks against pre-existing
//! proven banks in [`FactDb`].
//!
//! Boot capture (`run_deterministic_boot_capture`) executes purely from a
//! [`NormalizedRom`] without inspecting static discovery strategies. When a
//! strategy such as `boot_tlb_alias` or `recovered_overlays` has already proven
//! a bank covering part or all of a captured span, blind VA-interval rejection
//! blocks admission even when the captured code agrees byte-for-byte with the
//! proven image over the overlap and only carries disjoint code (or trailing
//! non-code `.data`/`.bss` writes) outside it.
//!
//! Reconciliation enforces four strict invariants before trimming or absorbing
//! any overlapping region:
//! 1. **Compatible physical backing** over the intersection (KSEG0/KSEG1 direct
//!    physical identity, or IPL3 boot-copy physical identity for TLB aliases of
//!    the boot image).
//! 2. **Exact code and CFG agreement**: either 100% byte-for-byte equality over
//!    the intersection, or every differing word is a guest-written non-code word
//!    absent from both the captured bank's executed/CFG code and the proven
//!    bank's proven/supported CFG code, with identical value-set-closed CFGs
//!    when evaluated on either image.
//! 3. **Complete overlapping-code accounting**: every captured code word inside
//!    any proven bank must be reconciled by a proven bank covering it, and every
//!    non-swappable overlapping proven bank must reconcile. Any disagreement
//!    fails closed with [`BootCaptureError::OverlapsProvenBank`].
//! 4. **Disjoint trimmed publication**: only non-overlapping complement pieces
//!    that actually contain captured code are emitted, under verified
//!    non-colliding bank names and exact physical sub-spans re-derived by
//!    `DeterministicBootCaptureV1`.

use super::{
    captured_bank_name, sha256_hex, BootCaptureBankV1, BootCaptureError, BootCaptureObservationV1,
    BootCopyGeometry, IsolatedRun, WordBitmap, MAX_BOOT_CAPTURE_RDRAM_BYTES,
};
use crate::banks::{materialize_rom_range_bounded, BOOT_BANK, BOOT_COPY_ROM_START};
use crate::cfg::{classify_control, BlockTerminator, Cfg, ControlOp, WordClass};
use crate::facts::{
    evaluated_image_receipt_sha256_v1, function_entry_subject, BankBackingV1,
    EvaluatedImageReceiptV1, Fact, FactDb, ProofState, ProvenBankImageV1, RomAddressSpace,
};
use crate::hardware_address::direct_mapped_physical_span;
use crate::materialized_image::{evaluate_materialized_image_v1, MaterializedImageLimitsV1};
use crate::resolve::{build_cfg_value_set_closed, IndirectResolution};
use crate::NormalizedRom;
use std::collections::BTreeSet;

/// One captured bank newly published into [`FactDb`] after reconciling any
/// overlap with pre-existing proven banks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmittedBootCaptureBankV1 {
    pub bank: BootCaptureBankV1,
    pub evaluated_receipt: EvaluatedImageReceiptV1,
}

/// Result of admitting a validated [`super::BootCaptureReceiptV1`] into
/// [`FactDb`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootCaptureAdmissionV1 {
    /// Additional raw generations that must share this capture's guarded catalog.
    pub pi_generations: Vec<(String, crate::overlay_recipe::OverlayLoadRecipeV1)>,
    /// Captured banks published into `facts`, each strictly disjoint in VA space
    /// from all pre-existing proven banks and from each other.
    pub admitted_banks: Vec<AdmittedBootCaptureBankV1>,
    /// Pre-existing proven banks that reconciled overlapping captured regions
    /// (sorted, deduplicated).
    pub reconciled_proven_banks: Vec<String>,
    /// When one or more captured banks occupy `boot`'s unexecuted stale tail
    /// (validated disjoint from executed and statically proven resident `boot`
    /// code), the trimmed exclusive VA end of resident `boot`. Composition
    /// MUST trim `boot` to this boundary and route through
    /// `GenerationTopologyV1` + `BackedPrecompiledGenerationCatalogV1`.
    pub boot_trim_va_end: Option<u32>,
    /// Highest physical RDRAM word executed as original IPL3 `DirectBootBank`
    /// code during the verified capture replay (in-memory only, never
    /// serialized into receipt JSON). Downstream static tail trims MUST NOT
    /// trim `boot` at or below this word.
    pub boot_executed_max_pa: Option<u32>,
    /// True when downstream composition MUST route admitted captured banks
    /// through `GenerationTopologyV1` + `BackedPrecompiledGenerationCatalogV1`
    /// (live SHA-256 verification + write-watch invalidation) rather than flat
    /// unguarded resident admission. Set for generational receipts, non-neutral
    /// V2 scripted-input receipts, in-boot-shadow captures
    /// (`boot_trim_va_end.is_some()`), and captures that introduce competing
    /// code into a proven swappable overlay slot.
    pub requires_guarded_catalog: bool,
    /// Physical RDRAM write/fetch observations from the verified capture replay
    /// (conservatively unioned across any contrast reruns). In-memory only.
    pub observation: BootCaptureObservationV1,
}

pub(super) struct ReconciliationPlan {
    pub(super) banks_to_publish: Vec<BootCaptureBankV1>,
    pub(super) reconciled_proven_banks: Vec<String>,
    pub(super) requires_guarded_catalog: bool,
}

pub(super) fn plan_captured_bank_reconciliation(
    rom: &NormalizedRom,
    facts: &FactDb,
    receipt_banks: &[BootCaptureBankV1],
    boot_bank: BootCopyGeometry,
    initially_guarded_catalog: bool,
    boot_trim_va_end: Option<u32>,
    replay: &IsolatedRun,
) -> Result<ReconciliationPlan, BootCaptureError> {
    let mut existing_images = facts.proven_bank_images();
    if let Some(trim_end) = boot_trim_va_end {
        for img in &mut existing_images {
            if img.bank == BOOT_BANK && img.va_start < trim_end && trim_end < img.va_end {
                let trim_len = trim_end - img.va_start;
                img.va_end = trim_end;
                if let BankBackingV1::RomAffine {
                    rom_start,
                    rom_end,
                    ..
                } = &mut img.backing
                {
                    if let Some(trimmed_rom_end) = rom_start.checked_add(trim_len) {
                        if trimmed_rom_end <= *rom_end {
                            *rom_end = trimmed_rom_end;
                        }
                    }
                }
            }
        }
    }
    let mut planned_names: BTreeSet<String> = existing_images
        .iter()
        .map(|img| img.bank.clone())
        .collect();
    let mut banks_to_publish: Vec<BootCaptureBankV1> = Vec::new();
    let mut reconciled_proven_banks = BTreeSet::new();
    let mut requires_guarded_catalog = initially_guarded_catalog;

    for bank in receipt_banks {
        if existing_images.iter().any(|img| img.bank == bank.bank)
            || facts.conclusion(&format!("bank:{}", bank.bank)).is_some()
        {
            return Err(BootCaptureError::BankAlreadyExists {
                bank: bank.bank.clone(),
            });
        }

        let overlapping: Vec<&ProvenBankImageV1> = existing_images
            .iter()
            .filter(|img| bank.va_start < img.va_end && img.va_start < bank.va_end)
            .collect();

        if overlapping.is_empty() {
            check_cross_va_physical_overlaps(
                rom,
                facts,
                &existing_images,
                bank,
                &mut requires_guarded_catalog,
            )?;
            if let Some(existing) = banks_to_publish.iter_mut().find(|published| {
                published.va_start == bank.va_start
                    && published.va_end == bank.va_end
                    && published.physical_start == bank.physical_start
                    && published.bytes_sha256 == bank.bytes_sha256
                    && published.bytes == bank.bytes
            }) {
                existing.seed_roots.extend(bank.seed_roots.iter().copied());
                existing.seed_roots.sort_unstable();
                existing.seed_roots.dedup();
                continue;
            }
            if !planned_names.insert(bank.bank.clone()) {
                return Err(BootCaptureError::BankAlreadyExists {
                    bank: bank.bank.clone(),
                });
            }
            banks_to_publish.push(bank.clone());
            continue;
        }

        let empty_executed = BTreeSet::new();
        let bank_executed_vas = replay
            .executed_vas_by_bank
            .get(&bank.bank)
            .unwrap_or(&empty_executed);
        let captured_analysis = analyze_captured_bank(bank, bank_executed_vas);

        // Evaluate reconciliation against each overlapping proven bank.
        let mut reconciled_flags = vec![false; overlapping.len()];
        let mut exact_match_flags = vec![false; overlapping.len()];
        let mut swappable_flags = vec![false; overlapping.len()];
        for (idx, proven) in overlapping.iter().enumerate() {
            swappable_flags[idx] = is_swappable_proven_bank(facts, &existing_images, proven);
            let Some(proven_bytes) = materialize_proven_bank_bytes(rom, facts, proven) else {
                continue;
            };
            let outcome = check_proven_bank_reconciliation(
                boot_bank,
                facts,
                bank,
                &captured_analysis,
                proven,
                &proven_bytes,
                &replay.guest_written,
            );
            reconciled_flags[idx] = outcome.reconciles;
            exact_match_flags[idx] = outcome.exact_bytes_equal;
        }

        // Invariant 2 (checked first so non-swappable proven banks ALWAYS
        // reconcile, for both resident and generational receipts).
        let mut reconciled_indices = BTreeSet::new();
        for (idx, proven) in overlapping.iter().enumerate() {
            if !swappable_flags[idx] && !reconciled_flags[idx] {
                return Err(overlap_error(bank, proven));
            }
            if reconciled_flags[idx] && (!swappable_flags[idx] || exact_match_flags[idx]) {
                reconciled_indices.insert(idx);
            }
        }

        // Invariant 1: every captured protected word (code, CFG block, delay
        // slot, or resolved jump-table/indirect memory source) inside ANY
        // overlapping proven bank must be covered by a proven bank that
        // reconciled it - except that a capture may introduce competing code
        // or protected tables into a swappable overlay slot (when every
        // overlapping proven bank covering that word is swappable), which
        // promotes the admission to guarded catalog composition
        // (`GenerationTopologyV1` + `BackedPrecompiledGenerationCatalogV1`).
        let mut unreconciled_swappable_indices = BTreeSet::new();
        for &protected_va in &captured_analysis.protected_words {
            let mut first_covering: Option<(usize, &ProvenBankImageV1)> = None;
            let mut matched_idx: Option<usize> = None;
            let mut covering_swappable_indices = Vec::new();
            for (idx, proven) in overlapping.iter().enumerate() {
                if proven.va_start <= protected_va && protected_va < proven.va_end {
                    first_covering.get_or_insert((idx, *proven));
                    if swappable_flags[idx] {
                        covering_swappable_indices.push(idx);
                    }
                    if reconciled_flags[idx]
                        && (matched_idx.is_none()
                            || (exact_match_flags[idx]
                                && !exact_match_flags[matched_idx.unwrap()]))
                    {
                        matched_idx = Some(idx);
                    }
                }
            }
            if let Some((_, covering)) = first_covering {
                if let Some(idx) = matched_idx {
                    reconciled_indices.insert(idx);
                } else if !covering_swappable_indices.is_empty()
                    && overlapping
                        .iter()
                        .enumerate()
                        .filter(|(_, proven)| {
                            proven.va_start <= protected_va && protected_va < proven.va_end
                        })
                        .all(|(idx, _)| swappable_flags[idx])
                {
                    unreconciled_swappable_indices.extend(covering_swappable_indices);
                } else {
                    return Err(overlap_error(bank, covering));
                }
            }
        }
        if !unreconciled_swappable_indices.is_empty() {
            requires_guarded_catalog = true;
        }

        // Any unreconciled swappable overlay that transitively overlaps a kept
        // competing swappable slot belongs to that same competing slot and must
        // not be subtracted (which would otherwise punch holes in the competing
        // BootCapture generation's SHA-256 image). Reconciled overlays are still
        // subtracted cleanly unless subtracting them would orphan a protected
        // word (such as a jump table separated from its dispatcher).
        let expand_competing_swappable =
            |kept: &mut BTreeSet<usize>, reconciled: &BTreeSet<usize>| {
                if kept.is_empty() {
                    return;
                }
                let mut changed = true;
                while changed {
                    changed = false;
                    for (idx, proven) in overlapping.iter().enumerate() {
                        if !swappable_flags[idx]
                            || reconciled.contains(&idx)
                            || kept.contains(&idx)
                        {
                            continue;
                        }
                        let touches_kept = kept.iter().any(|&kept_idx| {
                            let kept_bank = overlapping[kept_idx];
                            proven.va_start < kept_bank.va_end && kept_bank.va_start < proven.va_end
                        });
                        if touches_kept {
                            kept.insert(idx);
                            changed = true;
                        }
                    }
                }
            };

        let mut kept_swappable = unreconciled_swappable_indices;
        expand_competing_swappable(&mut kept_swappable, &reconciled_indices);

        // Iteratively compute uncovered segments and verify that trimming never
        // orphans a protected word (e.g. a competing jump table left in a
        // rootless dropped segment) or splits an emitted indirect site from its
        // in-bank memory sources. When every subtracted bank bridging the broken
        // dependency is swappable, preserve the contiguous capture across those
        // swappable banks under guarded catalog admission; otherwise fail closed.
        let emitted_segments: Vec<(u32, u32, Vec<u32>)> = loop {
            let intervals_to_subtract = overlapping
                .iter()
                .enumerate()
                .filter(|(idx, _)| !kept_swappable.contains(idx))
                .map(|(_, img)| (img.va_start, img.va_end));
            let uncovered = subtract_intervals(bank.va_start, bank.va_end, intervals_to_subtract);
            let mut emitted: Vec<(u32, u32, Vec<u32>)> = Vec::new();
            let mut dropped: Vec<(u32, u32)> = Vec::new();
            for (seg_start, seg_end) in uncovered {
                let seg_roots = collect_segment_roots(bank, &captured_analysis, seg_start, seg_end);
                if seg_roots.is_empty() {
                    dropped.push((seg_start, seg_end));
                } else {
                    emitted.push((seg_start, seg_end, seg_roots));
                }
            }

            let mut broken_dependencies: Vec<(Option<u32>, u32)> = Vec::new();
            for &(drop_start, drop_end) in &dropped {
                for &protected_va in captured_analysis.protected_words.range(drop_start..drop_end) {
                    let anchor = captured_analysis
                        .indirect
                        .iter()
                        .find(|res| {
                            res.memory_sources
                                .iter()
                                .any(|&raw_src| (raw_src & !3) == protected_va)
                        })
                        .map(|res| res.site_pc)
                        .or_else(|| {
                            emitted
                                .iter()
                                .map(|&(s, e, _)| {
                                    if protected_va < s {
                                        s
                                    } else {
                                        e - 4
                                    }
                                })
                                .min_by_key(|&a| a.abs_diff(protected_va))
                        })
                        .or_else(|| {
                            captured_analysis
                                .code_words
                                .iter()
                                .copied()
                                .min_by_key(|&a| a.abs_diff(protected_va))
                        });
                    broken_dependencies.push((anchor, protected_va));
                }
            }
            for res in &captured_analysis.indirect {
                let Some(&(s_start, s_end, _)) = emitted
                    .iter()
                    .find(|&&(s, e, _)| s <= res.site_pc && res.site_pc < e)
                else {
                    continue;
                };
                for &raw_src in &res.memory_sources {
                    let src = raw_src & !3;
                    if bank.va_start <= src
                        && src < bank.va_end
                        && !(s_start <= src && src < s_end)
                    {
                        broken_dependencies.push((Some(res.site_pc), src));
                    }
                }
            }

            if broken_dependencies.is_empty() {
                break emitted;
            }

            let mut newly_bridged = BTreeSet::new();
            for (anchor, target_va) in &broken_dependencies {
                let Some(anchor_va) = *anchor else {
                    let offender = overlapping
                        .iter()
                        .copied()
                        .find(|p| p.va_start <= *target_va && *target_va < p.va_end)
                        .unwrap_or(overlapping[0]);
                    return Err(overlap_error(bank, offender));
                };
                let bridge_start = anchor_va.min(*target_va);
                let bridge_end = anchor_va.max(*target_va).saturating_add(4);
                for (idx, proven) in overlapping.iter().enumerate() {
                    if kept_swappable.contains(&idx) {
                        continue;
                    }
                    if proven.va_start < bridge_end && bridge_start < proven.va_end {
                        if !swappable_flags[idx] {
                            return Err(overlap_error(bank, proven));
                        }
                        newly_bridged.insert(idx);
                    }
                }
            }

            if newly_bridged.is_empty() {
                let target_va = broken_dependencies[0].1;
                let offender = overlapping
                    .iter()
                    .copied()
                    .find(|p| p.va_start <= target_va && target_va < p.va_end)
                    .unwrap_or(overlapping[0]);
                return Err(overlap_error(bank, offender));
            }

            for idx in newly_bridged {
                kept_swappable.insert(idx);
                reconciled_indices.remove(&idx);
            }
            requires_guarded_catalog = true;
            expand_competing_swappable(&mut kept_swappable, &reconciled_indices);
        };

        for idx in &reconciled_indices {
            reconciled_proven_banks.insert(overlapping[*idx].bank.clone());
        }

        for (seg_start, seg_end, seg_roots) in emitted_segments {
            let start_off = (seg_start - bank.va_start) as usize;
            let end_off = (seg_end - bank.va_start) as usize;
            let seg_bytes = bank.bytes[start_off..end_off].to_vec();
            let seg_sha256 = sha256_hex(&seg_bytes);
            let seg_phys_start = bank.physical_start + (seg_start - bank.va_start);
            let candidate = BootCaptureBankV1 {
                bank: if seg_start == bank.va_start {
                    bank.bank.clone()
                } else {
                    captured_bank_name(seg_start, bank.generation)
                },
                va_start: seg_start,
                va_end: seg_end,
                physical_start: seg_phys_start,
                bytes_sha256: seg_sha256,
                bytes: seg_bytes,
                seed_roots: seg_roots,
                generation: bank.generation,
            };
            check_cross_va_physical_overlaps(
                rom,
                facts,
                &existing_images,
                &candidate,
                &mut requires_guarded_catalog,
            )?;
            // If an earlier generation trimmed down to the exact same VA,
            // physical span, and bytes, merge seed roots instead of emitting a
            // duplicate image that would trip `AmbiguousImageIdentity`.
            if let Some(existing) = banks_to_publish.iter_mut().find(|published| {
                published.va_start == candidate.va_start
                    && published.va_end == candidate.va_end
                    && published.physical_start == candidate.physical_start
                    && published.bytes_sha256 == candidate.bytes_sha256
                    && published.bytes == candidate.bytes
            }) {
                existing.seed_roots.extend(candidate.seed_roots);
                existing.seed_roots.sort_unstable();
                existing.seed_roots.dedup();
                continue;
            }
            if facts.conclusion(&format!("bank:{}", candidate.bank)).is_some()
                || !planned_names.insert(candidate.bank.clone())
            {
                return Err(BootCaptureError::BankAlreadyExists {
                    bank: candidate.bank,
                });
            }
            banks_to_publish.push(candidate);
        }
    }

    Ok(ReconciliationPlan {
        banks_to_publish,
        reconciled_proven_banks: reconciled_proven_banks.into_iter().collect(),
        requires_guarded_catalog,
    })
}

fn overlap_error(bank: &BootCaptureBankV1, existing: &ProvenBankImageV1) -> BootCaptureError {
    BootCaptureError::OverlapsProvenBank {
        bank: bank.bank.clone(),
        va_start: bank.va_start,
        va_end: bank.va_end,
        existing_bank: existing.bank.clone(),
        existing_va_start: existing.va_start,
        existing_va_end: existing.va_end,
    }
}

/// Enforce physical-address soundness for a published captured bank against
/// proven banks at distinct virtual addresses (for example KSEG1 or KUSEG TLB
/// views aliasing a KSEG0 proven bank). Physical overlap with a swappable
/// overlay promotes guarded catalog admission; physical overlap with a
/// non-swappable non-`boot` bank requires exact byte identity.
fn check_cross_va_physical_overlaps(
    rom: &NormalizedRom,
    facts: &FactDb,
    existing_images: &[ProvenBankImageV1],
    published: &BootCaptureBankV1,
    requires_guarded_catalog: &mut bool,
) -> Result<(), BootCaptureError> {
    let byte_len = published.va_end - published.va_start;
    let Some(pub_phys_end) = published.physical_start.checked_add(byte_len) else {
        return Err(BootCaptureError::OutOfRdramPhysicalSpan {
            bank: published.bank.clone(),
            physical_start: published.physical_start,
            byte_len,
        });
    };
    for img in existing_images {
        if img.bank == BOOT_BANK
            || (published.va_start < img.va_end && img.va_start < published.va_end)
        {
            continue;
        }
        let Some(img_phys) = direct_mapped_physical_span(img.va_start, img.va_end) else {
            continue;
        };
        let phys_ov_start = published.physical_start.max(img_phys.start);
        let phys_ov_end = pub_phys_end.min(img_phys.end);
        if phys_ov_start >= phys_ov_end {
            continue;
        }
        if is_swappable_proven_bank(facts, existing_images, img) {
            *requires_guarded_catalog = true;
            continue;
        }
        let Some(proven_bytes) = materialize_proven_bank_bytes(rom, facts, img) else {
            return Err(overlap_error(published, img));
        };
        let Ok(proven_len) = u32::try_from(proven_bytes.len()) else {
            return Err(overlap_error(published, img));
        };
        let Some(img_backed_phys_end) = img_phys.start.checked_add(proven_len) else {
            return Err(overlap_error(published, img));
        };
        if phys_ov_end > img_backed_phys_end {
            return Err(overlap_error(published, img));
        }
        let c_off = (phys_ov_start - published.physical_start) as usize;
        let p_off = (phys_ov_start - img_phys.start) as usize;
        let len = (phys_ov_end - phys_ov_start) as usize;
        if published.bytes[c_off..c_off + len] != proven_bytes[p_off..p_off + len] {
            return Err(overlap_error(published, img));
        }
    }
    Ok(())
}

fn is_swappable_proven_bank(
    facts: &FactDb,
    existing_images: &[ProvenBankImageV1],
    proven: &ProvenBankImageV1,
) -> bool {
    // Resident `boot` is never a swappable overlay bank; any unexecuted stale
    // tail trim is validated explicitly before reconciliation via
    // `validate_resident_boot_prefix_trim`.
    if proven.bank == BOOT_BANK {
        return false;
    }
    !facts.proven_activation_load_addresses(&proven.bank).is_empty()
        || existing_images.iter().any(|other| {
            other.bank != proven.bank
                && proven.va_start < other.va_end
                && other.va_start < proven.va_end
        })
}

pub(super) struct CapturedBankCodeAnalysis {
    pub(super) executed_vas: BTreeSet<u32>,
    pub(super) code_words: BTreeSet<u32>,
    /// Every aligned word VA in the bank whose value participates in executable
    /// code, CFG basic blocks, non-`Unknown` word classifications, or resolved
    /// indirect/jump-table memory loads.
    pub(super) protected_words: BTreeSet<u32>,
    pub(super) cfg: Cfg,
    pub(super) indirect: Vec<IndirectResolution>,
}

pub(super) fn analyze_captured_bank(
    bank: &BootCaptureBankV1,
    bank_executed_vas: &BTreeSet<u32>,
) -> CapturedBankCodeAnalysis {
    analyze_captured_bank_parts(
        &bank.bank,
        bank.va_start,
        bank.va_end,
        &bank.bytes,
        &bank.seed_roots,
        bank_executed_vas,
    )
}

pub(super) fn analyze_captured_bank_parts(
    bank_name: &str,
    va_start: u32,
    va_end: u32,
    bytes: &[u8],
    seed_roots: &[u32],
    bank_executed_vas: &BTreeSet<u32>,
) -> CapturedBankCodeAnalysis {
    let executed_vas: BTreeSet<u32> = bank_executed_vas
        .range(va_start..va_end)
        .copied()
        .collect();
    // Seed the CFG from `seed_roots` only (never from every executed word,
    // which includes branch/return delay slots that would fall straight through
    // past `jr $ra` into trailing `.data`). Every executed word is still added
    // to `code_words` so word-for-word byte agreement covers dynamic targets too.
    let closure = build_cfg_value_set_closed(bank_name, bytes, va_start, seed_roots);
    let mut code_words: BTreeSet<u32> = seed_roots.iter().copied().collect();
    code_words.extend(executed_vas.iter().copied());
    for (&va, &class) in &closure.cfg.word_class {
        if class == WordClass::ProvenCode {
            code_words.insert(va);
        }
    }
    let mut protected_words = code_words.clone();
    for (&va, &class) in &closure.cfg.word_class {
        if class != WordClass::Unknown && va >= va_start && va < va_end {
            protected_words.insert(va);
        }
    }
    for block in &closure.cfg.blocks {
        let mut pc = block.start_va.max(va_start);
        let end = block.end_va.min(va_end);
        while pc < end {
            protected_words.insert(pc);
            let Some(next) = pc.checked_add(4) else {
                break;
            };
            pc = next;
        }
    }
    for &va in &executed_vas {
        let off = (va - va_start) as usize;
        if let Some(word_bytes) = bytes.get(off..off + 4) {
            let word = u32::from_be_bytes([
                word_bytes[0],
                word_bytes[1],
                word_bytes[2],
                word_bytes[3],
            ]);
            if !matches!(
                classify_control(word),
                ControlOp::Plain | ControlOp::Trap | ControlOp::Eret | ControlOp::Invalid { .. }
            ) {
                if let Some(delay_va) = va.checked_add(4) {
                    if delay_va < va_end {
                        protected_words.insert(delay_va);
                    }
                }
            }
        }
    }
    for resolution in &closure.indirect {
        for &src in &resolution.memory_sources {
            let aligned = src & !3;
            if aligned >= va_start && aligned < va_end {
                protected_words.insert(aligned);
            }
        }
    }
    CapturedBankCodeAnalysis {
        executed_vas,
        code_words,
        protected_words,
        cfg: closure.cfg,
        indirect: closure.indirect,
    }
}

struct OverlapCheckOutcome {
    reconciles: bool,
    exact_bytes_equal: bool,
}

fn check_proven_bank_reconciliation(
    boot_bank: BootCopyGeometry,
    facts: &FactDb,
    captured: &BootCaptureBankV1,
    captured_analysis: &CapturedBankCodeAnalysis,
    proven: &ProvenBankImageV1,
    proven_bytes: &[u8],
    guest_written: &WordBitmap,
) -> OverlapCheckOutcome {
    let fail = OverlapCheckOutcome {
        reconciles: false,
        exact_bytes_equal: false,
    };
    let ov_start = captured.va_start.max(proven.va_start);
    let ov_end = captured.va_end.min(proven.va_end);
    if ov_start >= ov_end || !ov_start.is_multiple_of(4) || !ov_end.is_multiple_of(4) {
        return fail;
    }
    if !compatible_physical_backing(boot_bank, captured, proven, ov_start, ov_end) {
        return fail;
    }
    let Ok(proven_bytes_len_u32) = u32::try_from(proven_bytes.len()) else {
        return fail;
    };
    let Some(proven_backed_end) = proven.va_start.checked_add(proven_bytes_len_u32) else {
        return fail;
    };
    // If captured code or protected CFG/jump-table words land inside an
    // unbacked BSS suffix of `proven`, refuse.
    if ov_end > proven_backed_end
        && captured_analysis
            .protected_words
            .range(proven_backed_end..ov_end)
            .next()
            .is_some()
    {
        return fail;
    }
    let backed_ov_end = ov_end.min(proven_backed_end);
    if backed_ov_end <= ov_start || !backed_ov_end.is_multiple_of(4) {
        return fail;
    }

    let c_off_start = (ov_start - captured.va_start) as usize;
    let c_off_end = (backed_ov_end - captured.va_start) as usize;
    let p_off_start = (ov_start - proven.va_start) as usize;
    let p_off_end = (backed_ov_end - proven.va_start) as usize;
    let c_slice = &captured.bytes[c_off_start..c_off_end];
    let p_slice = &proven_bytes[p_off_start..p_off_end];

    if c_slice == p_slice && backed_ov_end == ov_end {
        return OverlapCheckOutcome {
            reconciles: true,
            exact_bytes_equal: true,
        };
    }

    // Non-identical bytes over the intersection are permitted ONLY when:
    // 1. Captured code actually resides inside the backed intersection.
    // 2. Every differing word was written by the guest during boot capture and
    //    is absent from both `captured`'s code words and `proven`'s
    //    proven/supported code words.
    // 3. Value-set-closed CFG recovery over the intersection is identical on
    //    both `captured` and `proven` images (catching mutated jump tables or
    //    delay slots).
    let has_captured_code_in_ov = captured_analysis
        .code_words
        .range(ov_start..backed_ov_end)
        .next()
        .is_some();
    if !has_captured_code_in_ov {
        return fail;
    }

    let proven_code_words = proven_bank_code_words(facts, proven, proven_bytes);
    let mut off = 0usize;
    while off < c_slice.len() {
        if c_slice[off..off + 4] != p_slice[off..off + 4] {
            let va = ov_start + off as u32;
            if captured_analysis.protected_words.contains(&va) || proven_code_words.contains(&va) {
                return fail;
            }
            let pa = captured.physical_start + (va - captured.va_start);
            if !guest_written.get((pa >> 2) as usize) {
                return fail;
            }
        }
        off += 4;
    }

    let ov_seeds = collect_overlap_cfg_seeds(captured, captured_analysis, ov_start, backed_ov_end);
    if ov_seeds.is_empty() {
        return fail;
    }
    let cfg_on_c = build_cfg_value_set_closed(&proven.bank, c_slice, ov_start, &ov_seeds).cfg;
    let cfg_on_p = build_cfg_value_set_closed(&proven.bank, p_slice, ov_start, &ov_seeds).cfg;
    if cfg_on_c.word_class != cfg_on_p.word_class
        || cfg_on_c.blocks != cfg_on_p.blocks
        || cfg_on_c.direct_calls != cfg_on_p.direct_calls
        || cfg_on_c.tail_transfers != cfg_on_p.tail_transfers
        || cfg_on_c.proven_roots != cfg_on_p.proven_roots
    {
        return fail;
    }
    for (&va, &class) in &cfg_on_p.word_class {
        if class == WordClass::ProvenCode {
            let word_off = (va - ov_start) as usize;
            if c_slice[word_off..word_off + 4] != p_slice[word_off..word_off + 4] {
                return fail;
            }
        }
    }

    OverlapCheckOutcome {
        reconciles: true,
        exact_bytes_equal: false,
    }
}

fn compatible_physical_backing(
    boot_bank: BootCopyGeometry,
    captured: &BootCaptureBankV1,
    proven: &ProvenBankImageV1,
    ov_start: u32,
    ov_end: u32,
) -> bool {
    let Some(c_phys) = captured
        .physical_start
        .checked_add(ov_start - captured.va_start)
    else {
        return false;
    };
    let ov_len = ov_end - ov_start;
    if c_phys
        .checked_add(ov_len)
        .is_none_or(|end| end > MAX_BOOT_CAPTURE_RDRAM_BYTES)
    {
        return false;
    }

    let last_byte = ov_end - 1;
    let in_kseg0 = ov_start >= 0x8000_0000 && last_byte < 0xa000_0000;
    let in_kseg1 = ov_start >= 0xa000_0000 && last_byte < 0xc000_0000;
    let in_kuseg = last_byte < 0x8000_0000;
    let in_kseg2 = ov_start >= 0xc000_0000;

    if in_kseg0 || in_kseg1 {
        return c_phys == (ov_start & 0x1fff_ffff);
    }
    if !(in_kuseg || in_kseg2) {
        // Intersection straddles a VR4300 address-space segment boundary.
        return false;
    }

    // TLB-mapped (KUSEG / KSEG2): if `proven` is backed by the IPL3 boot copy,
    // verify exact physical identity with the cold-boot RDRAM copy.
    if let BankBackingV1::RomAffine {
        rom_space: RomAddressSpace::Physical,
        rom_start,
        rom_end,
    } = &proven.backing
    {
        let boot_rom_end = BOOT_COPY_ROM_START.saturating_add(boot_bank.copy_len);
        if *rom_start >= BOOT_COPY_ROM_START && *rom_end <= boot_rom_end {
            let expected_phys = boot_bank
                .phys_start
                .checked_add(*rom_start - BOOT_COPY_ROM_START)
                .and_then(|p| p.checked_add(ov_start - proven.va_start));
            return expected_phys == Some(c_phys);
        }
    }

    true
}

fn materialize_proven_bank_bytes(
    rom: &NormalizedRom,
    facts: &FactDb,
    proven: &ProvenBankImageV1,
) -> Option<Vec<u8>> {
    let va_len = proven.va_end.checked_sub(proven.va_start)?;
    if va_len == 0 {
        return None;
    }
    match &proven.backing {
        BankBackingV1::RomAffine {
            rom_space,
            rom_start,
            rom_end,
        } => {
            let rom_len = rom_end.checked_sub(*rom_start)?;
            if rom_len == 0 || rom_len > va_len {
                return None;
            }
            match rom_space {
                RomAddressSpace::Physical => rom
                    .bytes
                    .get(*rom_start as usize..*rom_end as usize)
                    .map(|slice| slice.to_vec()),
                RomAddressSpace::Virtual => materialize_rom_range_bounded(
                    rom,
                    facts,
                    *rom_space,
                    *rom_start,
                    *rom_end,
                    MaterializedImageLimitsV1::default().max_decoded_vrom_file_bytes,
                )
                .ok()
                .map(|m| m.bytes),
            }
        }
        BankBackingV1::Materialized { receipt_sha256, .. } => {
            let conclusion = facts.conclusion(&format!("bank:{}", proven.bank))?;
            if conclusion.state != ProofState::Proven {
                return None;
            }
            let receipt = facts.facts().iter().enumerate().find_map(|(idx, fact)| {
                let Fact::EvaluatedImage { bank, receipt, .. } = fact else {
                    return None;
                };
                (bank == &proven.bank
                    && conclusion.justified_by.contains(&idx)
                    && evaluated_image_receipt_sha256_v1(receipt) == *receipt_sha256)
                    .then_some(receipt)
            })?;
            let eval = evaluate_materialized_image_v1(
                rom,
                facts,
                &receipt.source,
                &receipt.evaluator,
                MaterializedImageLimitsV1::default(),
            )
            .ok()?;
            (eval.receipt().output_sha256 == receipt.output_sha256)
                .then(|| eval.bytes().to_vec())
        }
    }
}

fn proven_bank_code_words(
    facts: &FactDb,
    proven: &ProvenBankImageV1,
    proven_bytes: &[u8],
) -> BTreeSet<u32> {
    let Ok(bytes_len_u32) = u32::try_from(proven_bytes.len()) else {
        return BTreeSet::new();
    };
    let Some(backed_end) = proven.va_start.checked_add(bytes_len_u32) else {
        return BTreeSet::new();
    };
    let mut entries = BTreeSet::new();
    for fact in facts.facts() {
        let Fact::FunctionEntryClaim { target, .. } = fact else {
            continue;
        };
        if target.bank != proven.bank
            || target.pc < proven.va_start
            || target.pc >= backed_end
            || !target.pc.is_multiple_of(4)
        {
            continue;
        }
        if facts
            .conclusion(&function_entry_subject(target))
            .is_some_and(|c| matches!(c.state, ProofState::Proven | ProofState::Supported))
        {
            entries.insert(target.pc);
        }
    }
    if entries.is_empty() {
        return entries;
    }
    let seeds: Vec<u32> = entries.iter().copied().collect();
    let cfg = build_cfg_value_set_closed(&proven.bank, proven_bytes, proven.va_start, &seeds).cfg;
    let mut code = entries;
    for (&va, &class) in &cfg.word_class {
        if class == WordClass::ProvenCode {
            code.insert(va);
        }
    }
    code
}

fn collect_overlap_cfg_seeds(
    bank: &BootCaptureBankV1,
    analysis: &CapturedBankCodeAnalysis,
    ov_start: u32,
    ov_end: u32,
) -> Vec<u32> {
    let mut seeds: BTreeSet<u32> = bank
        .seed_roots
        .iter()
        .copied()
        .filter(|&r| ov_start <= r && r < ov_end)
        .collect();
    collect_incoming_cfg_entries(&analysis.cfg, ov_start, ov_end, &mut seeds);
    seeds.into_iter().collect()
}

pub(super) fn collect_segment_roots(
    bank: &BootCaptureBankV1,
    analysis: &CapturedBankCodeAnalysis,
    seg_start: u32,
    seg_end: u32,
) -> Vec<u32> {
    let mut roots: BTreeSet<u32> = bank
        .seed_roots
        .iter()
        .copied()
        .filter(|&r| seg_start <= r && r < seg_end)
        .collect();
    let has_code = analysis
        .code_words
        .range(seg_start..seg_end)
        .next()
        .is_some();
    if roots.is_empty() && !has_code {
        return Vec::new();
    }
    if roots.is_empty() {
        roots.extend(analysis.executed_vas.range(seg_start..seg_end).copied());
        collect_incoming_cfg_entries(&analysis.cfg, seg_start, seg_end, &mut roots);
        if roots.is_empty() {
            if let Some(&first_code) = analysis.code_words.range(seg_start..seg_end).next() {
                roots.insert(first_code);
            }
        }
    }
    roots.into_iter().collect()
}

/// Collect block start addresses inside `[range_start, range_end)` that are
/// targeted by control transfers originating outside `[range_start, range_end)`.
pub(super) fn collect_incoming_cfg_entries(
    cfg: &Cfg,
    range_start: u32,
    range_end: u32,
    out: &mut BTreeSet<u32>,
) {
    let in_range = |va: u32| range_start <= va && va < range_end && va.is_multiple_of(4);
    for block in &cfg.blocks {
        if in_range(block.start_va) {
            continue;
        }
        match &block.terminator {
            BlockTerminator::Fallthrough { next } => {
                if in_range(*next) {
                    out.insert(*next);
                }
            }
            BlockTerminator::UntakenBranch { fallthrough, .. } => {
                if in_range(*fallthrough) {
                    out.insert(*fallthrough);
                }
            }
            BlockTerminator::Call { target, next } => {
                if in_range(*target) {
                    out.insert(*target);
                }
                if in_range(*next) {
                    out.insert(*next);
                }
            }
            BlockTerminator::Tail { target }
            | BlockTerminator::UnconditionalBranch { target } => {
                if in_range(*target) {
                    out.insert(*target);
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
                if in_range(*target) {
                    out.insert(*target);
                }
                if in_range(*fallthrough) {
                    out.insert(*fallthrough);
                }
            }
            BlockTerminator::ResolvedIndirect { targets, .. } => {
                for &target in targets {
                    if in_range(target) {
                        out.insert(target);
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
}

/// Compute `[start, end) \ ∪ intervals`, returning sorted, disjoint, non-empty
/// half-open sub-intervals.
pub(super) fn subtract_intervals(
    start: u32,
    end: u32,
    intervals: impl IntoIterator<Item = (u32, u32)>,
) -> Vec<(u32, u32)> {
    let mut clipped: Vec<(u32, u32)> = intervals
        .into_iter()
        .filter_map(|(s, e)| {
            let cs = s.max(start);
            let ce = e.min(end);
            (cs < ce).then_some((cs, ce))
        })
        .collect();
    clipped.sort_unstable();
    let mut result = Vec::new();
    let mut cursor = start;
    for (s, e) in clipped {
        if s > cursor {
            result.push((cursor, s));
        }
        if e > cursor {
            cursor = e;
        }
    }
    if cursor < end {
        result.push((cursor, end));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boot_capture::{
        admit_boot_capture_receipt_reconciled, run_deterministic_boot_capture, BootCaptureConfigV1,
    };
    use crate::facts::{
        CandidateDetector, FunctionEntryEvidence, MappingAddressSpace,
    };
    use crate::rom::normalize;

    const ENTRY_VA: u32 = 0x8000_0400;
    const CODE_ROM_OFFSET: u32 = 0x2000;
    const PAYLOAD_VA: u32 = 0x8020_0000;

    fn put_u32(buf: &mut [u8], off: usize, word: u32) {
        buf[off..off + 4].copy_from_slice(&word.to_be_bytes());
    }

    fn jal(target: u32) -> u32 {
        (3 << 26) | ((target >> 2) & 0x03ff_ffff)
    }

    /// Build a synthetic `.z64` ROM that copies `payload_words` from cartridge
    /// ROM `CODE_ROM_OFFSET` to `PAYLOAD_VA` via synchronous PI DMA and calls
    /// `call_va`, then returns cleanly to the sentinel.
    fn synthetic_pi_dma_rom(
        payload_words: &[u32],
        call_va: u32,
        extra_writes: &[(u32, u32)],
    ) -> NormalizedRom {
        let mut raw = vec![0u8; 0x10_000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, ENTRY_VA);

        let payload_len = (payload_words.len() * 4) as u32;
        for (i, &w) in payload_words.iter().enumerate() {
            put_u32(&mut raw, CODE_ROM_OFFSET as usize + i * 4, w);
        }

        // Boot routine at 0x8000_0400 (ROM 0x1000):
        //   PI_DRAM_ADDR = PAYLOAD_VA & 0x1fff_ffff
        //   PI_CART_ADDR = 0x1000_0000 | CODE_ROM_OFFSET
        //   PI_WR_LEN    = payload_len - 1
        //   optional extra sw writes
        //   jal call_va; nop
        //   jr $ra; nop
        let dram_phys = PAYLOAD_VA & 0x1fff_ffff;
        let cart_addr = 0x1000_0000 | CODE_ROM_OFFSET;
        let mut boot_words = vec![
            0x27bd_fff0, // addiu $sp, $sp, -16
            0xafbf_000c, // sw $ra, 12($sp)
            0x3c08_a460, // lui $t0, 0xa460 (PI_BASE)
            0x3c09_0000 | (dram_phys >> 16),
            0x3529_0000 | (dram_phys & 0xffff),
            0xad09_0000, // sw $t1, 0($t0) -> PI_DRAM_ADDR
            0x3c09_0000 | (cart_addr >> 16),
            0x3529_0000 | (cart_addr & 0xffff),
            0xad09_0004, // sw $t1, 4($t0) -> PI_CART_ADDR
            0x2409_0000 | ((payload_len - 1) & 0xffff),
            0xad09_000c, // sw $t1, 12($t0) -> PI_WR_LEN
        ];
        for &(va, val) in extra_writes {
            boot_words.push(0x3c0a_0000 | (va >> 16));
            boot_words.push(0x354a_0000 | (va & 0xffff));
            boot_words.push(0x3c0b_0000 | (val >> 16));
            boot_words.push(0x356b_0000 | (val & 0xffff));
            boot_words.push(0xad4b_0000); // sw $t3, 0($t2)
        }
        boot_words.extend_from_slice(&[
            jal(call_va),
            0x0000_0000, // nop
            0x8fbf_000c, // lw $ra, 12($sp)
            0x27bd_0010, // addiu $sp, $sp, 16
            0x03e0_0008, // jr $ra
            0x0000_0000, // nop
        ]);
        for (i, &w) in boot_words.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + i * 4, w);
        }
        normalize(&raw).expect("synthetic ROM normalizes")
    }

    fn insert_proven_rom_bank(
        facts: &mut FactDb,
        bank: &str,
        rom_start: u32,
        rom_end: u32,
        va_start: u32,
        va_end: u32,
        as_overlay: bool,
    ) {
        let map_fact = facts.insert(Fact::RomMapping {
            bank: bank.to_owned(),
            rom_space: RomAddressSpace::Physical,
            rom_start,
            rom_end,
            va_start,
            va_end,
        });
        let mut justified = vec![map_fact];
        if as_overlay {
            let load_fact = facts.insert(Fact::LoadImageTableRecord {
                table: "test_overlays".to_owned(),
                bank: Some(bank.to_owned()),
                table_space: RomAddressSpace::Physical,
                table_offset: 0x1000,
                index: 0,
                source_space: MappingAddressSpace::PhysicalRom,
                source_start: rom_start,
                source_end: rom_end,
                destination_space: MappingAddressSpace::Vram,
                destination_start: va_start,
                destination_end: va_end,
            });
            justified.push(load_fact);
        }
        facts
            .conclude(
                format!("bank:{bank}"),
                ProofState::Proven,
                justified,
                "test_proven_bank",
            )
            .unwrap();
    }

    fn insert_supported_entry(facts: &mut FactDb, bank: &str, pc: u32) {
        let target = crate::facts::BankAddr::new(bank, pc);
        let claim = facts.insert(Fact::FunctionEntryClaim {
            target: target.clone(),
            detector: CandidateDetector::JalTarget,
            evidence: FunctionEntryEvidence::DirectJal {
                call_site: crate::facts::BankAddr::new("boot", ENTRY_VA),
            },
            proposed_state: ProofState::Supported,
        });
        facts
            .conclude(
                function_entry_subject(&target),
                ProofState::Supported,
                vec![claim],
                "test_supported_entry",
            )
            .unwrap();
    }

    fn three_section_payload() -> Vec<u32> {
        // Section A @ 0x00..0x20: calls B (0x20)
        // Section B @ 0x20..0x40: calls C (0x40)
        // Section C @ 0x40..0x50: leaf return
        vec![
            // A: 0x8020_0000..0x8020_0020
            0x27bd_fff0,
            0xafbf_000c,
            jal(PAYLOAD_VA + 0x20),
            0x0000_0000,
            0x8fbf_000c,
            0x27bd_0010,
            0x03e0_0008,
            0x0000_0000,
            // B: 0x8020_0020..0x8020_0040
            0x27bd_fff0,
            0xafbf_000c,
            jal(PAYLOAD_VA + 0x40),
            0x0000_0000,
            0x8fbf_000c,
            0x27bd_0010,
            0x03e0_0008,
            0x0000_0000,
            // C: 0x8020_0040..0x8020_0050
            0x2402_002a,
            0x03e0_0008,
            0x0000_0000,
            0x0000_0000,
        ]
    }

    #[test]
    fn byte_identical_exact_overlap_absorbs_without_duplicate_bank() {
        let payload = vec![0x2402_002a, 0x03e0_0008, 0x0000_0000, 0x0000_0000];
        let rom = synthetic_pi_dma_rom(&payload, PAYLOAD_VA, &[]);
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(10_000),
        )
        .unwrap();
        assert_eq!(receipt.banks.len(), 1);
        assert_eq!(receipt.banks[0].va_start, PAYLOAD_VA);
        assert_eq!(receipt.banks[0].va_end, PAYLOAD_VA + 0x10);

        let mut facts = FactDb::new();
        insert_proven_rom_bank(
            &mut facts,
            "proven_exact",
            CODE_ROM_OFFSET,
            CODE_ROM_OFFSET + 0x10,
            PAYLOAD_VA,
            PAYLOAD_VA + 0x10,
            false,
        );

        let admission = admit_boot_capture_receipt_reconciled(&rom, &mut facts, &receipt).unwrap();
        assert!(admission.admitted_banks.is_empty());
        assert_eq!(admission.reconciled_proven_banks, vec!["proven_exact"]);
        assert_eq!(facts.proven_bank_images().len(), 1);
    }

    #[test]
    fn strict_containment_proven_contains_captured_absorbs_cleanly() {
        let payload = vec![0x2402_002a, 0x03e0_0008, 0x0000_0000, 0x0000_0000];
        let rom = synthetic_pi_dma_rom(&payload, PAYLOAD_VA, &[]);
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(10_000),
        )
        .unwrap();

        let mut facts = FactDb::new();
        // Proven bank strictly contains captured [0x8020_0000, 0x8020_0010).
        insert_proven_rom_bank(
            &mut facts,
            "proven_superset",
            CODE_ROM_OFFSET,
            CODE_ROM_OFFSET + 0x40,
            PAYLOAD_VA,
            PAYLOAD_VA + 0x40,
            false,
        );

        let admission = admit_boot_capture_receipt_reconciled(&rom, &mut facts, &receipt).unwrap();
        assert!(admission.admitted_banks.is_empty());
        assert_eq!(admission.reconciled_proven_banks, vec!["proven_superset"]);
    }

    #[test]
    fn strict_containment_captured_contains_proven_trims_code_tail() {
        let payload = three_section_payload();
        let rom = synthetic_pi_dma_rom(&payload, PAYLOAD_VA, &[]);
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(10_000),
        )
        .unwrap();
        assert_eq!(receipt.banks[0].va_start, PAYLOAD_VA);
        assert_eq!(receipt.banks[0].va_end, PAYLOAD_VA + 0x50);

        let mut facts = FactDb::new();
        // Proven bank covers only section A [0x8020_0000, 0x8020_0020).
        insert_proven_rom_bank(
            &mut facts,
            "proven_prefix",
            CODE_ROM_OFFSET,
            CODE_ROM_OFFSET + 0x20,
            PAYLOAD_VA,
            PAYLOAD_VA + 0x20,
            false,
        );

        let admission = admit_boot_capture_receipt_reconciled(&rom, &mut facts, &receipt).unwrap();
        assert_eq!(admission.reconciled_proven_banks, vec!["proven_prefix"]);
        assert_eq!(admission.admitted_banks.len(), 1);
        let tail = &admission.admitted_banks[0].bank;
        assert_eq!(tail.bank, "boot_capture_80200020");
        assert_eq!(tail.va_start, PAYLOAD_VA + 0x20);
        assert_eq!(tail.va_end, PAYLOAD_VA + 0x50);
        assert_eq!(tail.physical_start, (PAYLOAD_VA & 0x1fff_ffff) + 0x20);
        assert!(tail.seed_roots.contains(&(PAYLOAD_VA + 0x20)));
        assert!(tail.seed_roots.contains(&(PAYLOAD_VA + 0x40)));
    }

    #[test]
    fn interior_overlap_splits_captured_bank_into_two_disjoint_banks() {
        let payload = three_section_payload();
        let rom = synthetic_pi_dma_rom(&payload, PAYLOAD_VA, &[]);
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(10_000),
        )
        .unwrap();

        let mut facts = FactDb::new();
        // Proven bank sits strictly in the middle: section B [0x8020_0020, 0x8020_0040).
        insert_proven_rom_bank(
            &mut facts,
            "proven_middle",
            CODE_ROM_OFFSET + 0x20,
            CODE_ROM_OFFSET + 0x40,
            PAYLOAD_VA + 0x20,
            PAYLOAD_VA + 0x40,
            false,
        );

        let admission = admit_boot_capture_receipt_reconciled(&rom, &mut facts, &receipt).unwrap();
        assert_eq!(admission.reconciled_proven_banks, vec!["proven_middle"]);
        assert_eq!(admission.admitted_banks.len(), 2);
        assert_eq!(admission.admitted_banks[0].bank.bank, "boot_capture_80200000");
        assert_eq!(admission.admitted_banks[0].bank.va_start, PAYLOAD_VA);
        assert_eq!(admission.admitted_banks[0].bank.va_end, PAYLOAD_VA + 0x20);
        assert_eq!(admission.admitted_banks[1].bank.bank, "boot_capture_80200040");
        assert_eq!(admission.admitted_banks[1].bank.va_start, PAYLOAD_VA + 0x40);
        assert_eq!(admission.admitted_banks[1].bank.va_end, PAYLOAD_VA + 0x50);
    }

    #[test]
    fn partial_overlap_on_right_trims_to_non_overlapping_prefix() {
        let payload = three_section_payload();
        let rom = synthetic_pi_dma_rom(&payload, PAYLOAD_VA, &[]);
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(10_000),
        )
        .unwrap();

        let mut facts = FactDb::new();
        // Proven bank partially overlaps suffix [0x8020_0040, 0x8020_0050) and extends past it.
        insert_proven_rom_bank(
            &mut facts,
            "proven_suffix",
            CODE_ROM_OFFSET + 0x40,
            CODE_ROM_OFFSET + 0x80,
            PAYLOAD_VA + 0x40,
            PAYLOAD_VA + 0x80,
            false,
        );

        let admission = admit_boot_capture_receipt_reconciled(&rom, &mut facts, &receipt).unwrap();
        assert_eq!(admission.reconciled_proven_banks, vec!["proven_suffix"]);
        assert_eq!(admission.admitted_banks.len(), 1);
        assert_eq!(admission.admitted_banks[0].bank.va_start, PAYLOAD_VA);
        assert_eq!(admission.admitted_banks[0].bank.va_end, PAYLOAD_VA + 0x40);
    }

    #[test]
    fn byte_mismatch_in_overlapping_code_rejects_atomically() {
        let payload = three_section_payload();
        let rom = synthetic_pi_dma_rom(&payload, PAYLOAD_VA, &[]);
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(10_000),
        )
        .unwrap();

        let mut facts = FactDb::new();
        // Point proven bank at a different ROM offset (all zeros) covering section A.
        insert_proven_rom_bank(
            &mut facts,
            "proven_mismatched",
            CODE_ROM_OFFSET + 0x1000,
            CODE_ROM_OFFSET + 0x1020,
            PAYLOAD_VA,
            PAYLOAD_VA + 0x20,
            false,
        );
        let before = facts.proven_bank_images();

        let err = admit_boot_capture_receipt_reconciled(&rom, &mut facts, &receipt).unwrap_err();
        assert!(matches!(
            err,
            BootCaptureError::OverlapsProvenBank {
                existing_bank,
                ..
            } if existing_bank == "proven_mismatched"
        ));
        assert_eq!(facts.proven_bank_images(), before);
    }

    #[test]
    fn guest_mutated_data_tail_reconciles_when_code_and_cfg_match_but_mutated_code_rejects() {
        // Section A (0x00..0x10) is code; 0x10..0x20 is mutable .data written by boot;
        // 0x20..0x30 is trailing .bss written past proven_bank's end (zero roots).
        let payload = vec![
            0x2402_002a, // 0x00: addiu $v0, $zero, 42
            0x03e0_0008, // 0x04: jr $ra
            0x0000_0000, // 0x08: nop
            0x0000_0000, // 0x0c: nop
            0x1111_1111, // 0x10: .data word (mutated by boot to 0xdead_beef)
            0x2222_2222, // 0x14: .data word
            0x3333_3333, // 0x18
            0x4444_4444, // 0x1c
        ];
        let rom = synthetic_pi_dma_rom(
            &payload,
            PAYLOAD_VA,
            &[
                (PAYLOAD_VA + 0x10, 0xdead_beef),
                (PAYLOAD_VA + 0x20, 0xcafe_babe),
            ],
        );
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(10_000),
        )
        .unwrap();
        assert_eq!(receipt.banks[0].va_start, PAYLOAD_VA);
        assert_eq!(receipt.banks[0].va_end, PAYLOAD_VA + 0x24);

        // Proven bank covers [0x8020_0000, 0x8020_0020) with unmodified ROM bytes.
        let mut facts = FactDb::new();
        insert_proven_rom_bank(
            &mut facts,
            "proven_with_data",
            CODE_ROM_OFFSET,
            CODE_ROM_OFFSET + 0x20,
            PAYLOAD_VA,
            PAYLOAD_VA + 0x20,
            false,
        );
        insert_supported_entry(&mut facts, "proven_with_data", PAYLOAD_VA);

        let admission = admit_boot_capture_receipt_reconciled(&rom, &mut facts, &receipt).unwrap();
        assert_eq!(admission.reconciled_proven_banks, vec!["proven_with_data"]);
        // Trailing [0x8020_0020, 0x8020_0024) has zero code -> dropped!
        assert!(admission.admitted_banks.is_empty());

        // Now mark 0x8020_0010 (the mutated word) as a Supported function entry
        // in `proven_with_data` -> must now REJECT because proven code was mutated!
        let mut facts_code_mutated = FactDb::new();
        insert_proven_rom_bank(
            &mut facts_code_mutated,
            "proven_with_data",
            CODE_ROM_OFFSET,
            CODE_ROM_OFFSET + 0x20,
            PAYLOAD_VA,
            PAYLOAD_VA + 0x20,
            false,
        );
        insert_supported_entry(&mut facts_code_mutated, "proven_with_data", PAYLOAD_VA + 0x10);
        let err = admit_boot_capture_receipt_reconciled(&rom, &mut facts_code_mutated, &receipt)
            .unwrap_err();
        assert!(matches!(err, BootCaptureError::OverlapsProvenBank { .. }));
    }

    #[test]
    fn swappable_overlay_slot_trims_resident_prefix_and_rejects_unmatched_overlay_code() {
        // Section A (0x00..0x20): resident code calling active overlay B (0x20..0x40).
        // Trailing non-code heap write at 0x44 (inside longer competing overlay's slot).
        let payload = vec![
            // Resident A: 0x8020_0000..0x8020_0020
            0x27bd_fff0,
            0xafbf_000c,
            jal(PAYLOAD_VA + 0x20),
            0x0000_0000,
            0x8fbf_000c,
            0x27bd_0010,
            0x03e0_0008,
            0x0000_0000,
            // Active overlay B: 0x8020_0020..0x8020_0030
            0x2402_0001,
            0x03e0_0008,
            0x0000_0000,
            0x0000_0000,
        ];
        let rom = synthetic_pi_dma_rom(
            &payload,
            PAYLOAD_VA,
            &[(PAYLOAD_VA + 0x30, 0x0000_0001), (PAYLOAD_VA + 0x34, 0x0000_0002)],
        );
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(10_000),
        )
        .unwrap();
        assert_eq!(receipt.banks[0].va_start, PAYLOAD_VA);
        assert_eq!(receipt.banks[0].va_end, PAYLOAD_VA + 0x38);

        // Two competing swappable overlays at 0x8020_0020:
        //   overlay_0: longer [0x8020_0020, 0x8020_0040), DIFFERENT ROM bytes
        //   overlay_1: active [0x8020_0020, 0x8020_0030), EXACT matching ROM bytes
        let mut facts = FactDb::new();
        insert_proven_rom_bank(
            &mut facts,
            "recovered_overlay_0",
            CODE_ROM_OFFSET + 0x1000,
            CODE_ROM_OFFSET + 0x1020,
            PAYLOAD_VA + 0x20,
            PAYLOAD_VA + 0x40,
            true,
        );
        insert_proven_rom_bank(
            &mut facts,
            "recovered_overlay_1",
            CODE_ROM_OFFSET + 0x20,
            CODE_ROM_OFFSET + 0x30,
            PAYLOAD_VA + 0x20,
            PAYLOAD_VA + 0x30,
            true,
        );

        let admission = admit_boot_capture_receipt_reconciled(&rom, &mut facts, &receipt).unwrap();
        assert_eq!(admission.reconciled_proven_banks, vec!["recovered_overlay_1"]);
        assert!(!admission.requires_guarded_catalog);
        assert_eq!(admission.admitted_banks.len(), 1);
        assert_eq!(admission.admitted_banks[0].bank.bank, "boot_capture_80200000");
        assert_eq!(admission.admitted_banks[0].bank.va_start, PAYLOAD_VA);
        assert_eq!(admission.admitted_banks[0].bank.va_end, PAYLOAD_VA + 0x20);

        // Without `recovered_overlay_1` (only mismatching swappable `recovered_overlay_0`),
        // competing code in the swappable overlay slot promotes to guarded catalog
        // admission (`requires_guarded_catalog == true`) and keeps the competing span
        // intact so `BackedPrecompiledGenerationCatalogV1` guards both generations.
        let mut facts_missing_active = FactDb::new();
        insert_proven_rom_bank(
            &mut facts_missing_active,
            "recovered_overlay_0",
            CODE_ROM_OFFSET + 0x1000,
            CODE_ROM_OFFSET + 0x1020,
            PAYLOAD_VA + 0x20,
            PAYLOAD_VA + 0x40,
            true,
        );
        let promoted =
            admit_boot_capture_receipt_reconciled(&rom, &mut facts_missing_active, &receipt)
                .unwrap();
        assert!(promoted.requires_guarded_catalog);
        assert!(promoted.reconciled_proven_banks.is_empty());
        assert_eq!(promoted.admitted_banks.len(), 1);
        assert_eq!(promoted.admitted_banks[0].bank.va_start, PAYLOAD_VA);
        assert_eq!(promoted.admitted_banks[0].bank.va_end, PAYLOAD_VA + 0x38);

        // Negative control: when the overlapping proven bank is NON-swappable,
        // mismatched code MUST still fail closed with `OverlapsProvenBank`.
        let mut facts_non_swappable = FactDb::new();
        insert_proven_rom_bank(
            &mut facts_non_swappable,
            "resident_proven_0",
            CODE_ROM_OFFSET + 0x1000,
            CODE_ROM_OFFSET + 0x1020,
            PAYLOAD_VA + 0x20,
            PAYLOAD_VA + 0x40,
            false,
        );
        let err = admit_boot_capture_receipt_reconciled(&rom, &mut facts_non_swappable, &receipt)
            .unwrap_err();
        assert!(matches!(err, BootCaptureError::OverlapsProvenBank { .. }));
    }

    #[test]
    fn partial_overlap_on_left_trims_to_non_overlapping_suffix() {
        let payload = three_section_payload();
        let rom = synthetic_pi_dma_rom(&payload, PAYLOAD_VA, &[]);
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(10_000),
        )
        .unwrap();

        let mut facts = FactDb::new();
        // Proven bank starts BEFORE captured VA (0x801f_ffe0..0x8020_0020) and
        // overlaps captured prefix [0x8020_0000, 0x8020_0020).
        insert_proven_rom_bank(
            &mut facts,
            "proven_left_overlap",
            CODE_ROM_OFFSET - 0x20,
            CODE_ROM_OFFSET + 0x20,
            PAYLOAD_VA - 0x20,
            PAYLOAD_VA + 0x20,
            false,
        );

        let admission = admit_boot_capture_receipt_reconciled(&rom, &mut facts, &receipt).unwrap();
        assert_eq!(
            admission.reconciled_proven_banks,
            vec!["proven_left_overlap"]
        );
        assert_eq!(admission.admitted_banks.len(), 1);
        let suffix = &admission.admitted_banks[0].bank;
        assert_eq!(suffix.bank, "boot_capture_80200020");
        assert_eq!(suffix.va_start, PAYLOAD_VA + 0x20);
        assert_eq!(suffix.va_end, PAYLOAD_VA + 0x50);
    }

    #[test]
    fn non_code_byte_mismatch_on_non_swappable_bank_rejects() {
        // Captured bank covers [0x8020_0000, 0x8020_0024): code at 0x00..0x10,
        // non-code data at 0x10..0x24. Proven bank overlaps ONLY the non-code
        // tail [0x8020_0010, 0x8020_0020) with mismatched bytes.
        let payload = vec![
            0x2402_002a,
            0x03e0_0008,
            0x0000_0000,
            0x0000_0000,
            0x1111_1111,
            0x2222_2222,
            0x3333_3333,
            0x4444_4444,
        ];
        let rom = synthetic_pi_dma_rom(&payload, PAYLOAD_VA, &[(PAYLOAD_VA + 0x20, 0x5555_5555)]);
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(10_000),
        )
        .unwrap();

        let mut facts = FactDb::new();
        // Proven non-swappable bank with different bytes (zeros) over [0x8020_0010, 0x8020_0020).
        insert_proven_rom_bank(
            &mut facts,
            "proven_non_swappable_tail",
            CODE_ROM_OFFSET + 0x1000,
            CODE_ROM_OFFSET + 0x1010,
            PAYLOAD_VA + 0x10,
            PAYLOAD_VA + 0x20,
            false,
        );

        let err = admit_boot_capture_receipt_reconciled(&rom, &mut facts, &receipt).unwrap_err();
        assert!(matches!(err, BootCaptureError::OverlapsProvenBank { .. }));
    }

    fn check_short_boot(ipl3: crate::banks::RecognizedIpl3, count: u32, expected_len: u32) {
        use crate::boot_capture::{
            boot_geometry_from_probe, execute_boot_capture_run_isolated, RunFills,
        };

        let mut raw = vec![0; BOOT_COPY_ROM_START as usize + 64];
        put_u32(&mut raw, 0, 0x8037_1240);
        put_u32(&mut raw, 8, ENTRY_VA);
        put_u32(&mut raw, 0x10, count);
        put_u32(&mut raw, BOOT_COPY_ROM_START as usize, 0x03e0_0008); // jr $ra
        let rom = normalize(&raw).unwrap();
        let mut facts = FactDb::new();
        let discovery = crate::banks::publish_test_boot_bank(&rom, &mut facts, ipl3);
        assert!(matches!(
            discovery,
            crate::banks::BootBankDiscovery::Proven { .. }
        ));
        let geometry = boot_geometry_from_probe(&rom, discovery, &facts).unwrap();
        assert_eq!(geometry.copy_len, expected_len);
        let run = execute_boot_capture_run_isolated(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(32),
            ipl3.to_build(),
            RunFills::CANONICAL,
            geometry,
        )
        .unwrap();
        assert_eq!(run.snapshot.retired_instructions, 2);

        // A TLB alias of the second half must match the initial physical copy
        // only when the loader actually transferred it.
        let offset = BOOT_COPY_ROM_START + 32;
        let va = 0x0020_0000;
        insert_proven_rom_bank(&mut facts, "alias", offset, offset + 8, va, va + 8, false);
        let alias = BootCaptureBankV1 {
            bank: "captured".to_owned(),
            va_start: va,
            va_end: va + 8,
            physical_start: 0x0030_0000,
            bytes_sha256: sha256_hex(&[0; 8]),
            bytes: vec![0; 8],
            seed_roots: vec![va],
            generation: 0,
        };
        let result =
            plan_captured_bank_reconciliation(&rom, &facts, &[alias], geometry, false, None, &run);
        if expected_len == 32 {
            assert_eq!(result.unwrap().reconciled_proven_banks, ["alias"]);
        } else {
            assert!(matches!(
                result,
                Err(BootCaptureError::OverlapsProvenBank { .. })
            ));
        }
    }

    #[test]
    fn short_boot_capture_and_reconciliation_use_alternate_6102_prefix() {
        check_short_boot(crate::banks::RecognizedIpl3::Alternate6102, 0, 64);
    }

    #[test]
    fn short_boot_capture_and_reconciliation_use_flat_header_count() {
        check_short_boot(crate::banks::RecognizedIpl3::FlatHeader, 32, 32);
    }

    #[test]
    fn incompatible_physical_backing_rejects_overlap() {
        let payload = vec![0x2402_002a, 0x03e0_0008, 0x0000_0000, 0x0000_0000];
        let rom = synthetic_pi_dma_rom(&payload, PAYLOAD_VA, &[]);
        let boot_bank = super::super::resolve_initial_boot_geometry(&rom).unwrap();

        // Direct-mapped KSEG0 VA [0x8020_0000, 0x8020_0010) claiming wrong physical_start.
        let bad_kseg0 = BootCaptureBankV1 {
            bank: "boot_capture_80200000".to_owned(),
            va_start: PAYLOAD_VA,
            va_end: PAYLOAD_VA + 0x10,
            physical_start: 0x0030_0000, // disagrees with PAYLOAD_VA & 0x1fff_ffff == 0x0020_0000
            bytes_sha256: sha256_hex(&[0; 16]),
            bytes: vec![0; 16],
            seed_roots: vec![PAYLOAD_VA],
            generation: 0,
        };
        let proven_kseg0 = ProvenBankImageV1 {
            bank: "proven_kseg0".to_owned(),
            va_start: PAYLOAD_VA,
            va_end: PAYLOAD_VA + 0x10,
            backing: BankBackingV1::RomAffine {
                rom_space: RomAddressSpace::Physical,
                rom_start: CODE_ROM_OFFSET,
                rom_end: CODE_ROM_OFFSET + 0x10,
            },
        };
        assert!(!compatible_physical_backing(
            boot_bank,
            &bad_kseg0,
            &proven_kseg0,
            PAYLOAD_VA,
            PAYLOAD_VA + 0x10
        ));

        // KUSEG IPL3 boot-copy alias claiming wrong physical_start (!= boot_phys 0x400).
        let bad_alias = BootCaptureBankV1 {
            bank: "boot_capture_00200400".to_owned(),
            va_start: 0x0020_0400,
            va_end: 0x0020_0410,
            physical_start: 0x0050_0400, // disagrees with boot_phys 0x0000_0400
            bytes_sha256: sha256_hex(&[0; 16]),
            bytes: vec![0; 16],
            seed_roots: vec![0x0020_0400],
            generation: 0,
        };
        let proven_alias = ProvenBankImageV1 {
            bank: "boot_tlb_alias_0".to_owned(),
            va_start: 0x0020_0400,
            va_end: 0x0020_0410,
            backing: BankBackingV1::RomAffine {
                rom_space: RomAddressSpace::Physical,
                rom_start: BOOT_COPY_ROM_START,
                rom_end: BOOT_COPY_ROM_START + 0x10,
            },
        };
        assert!(!compatible_physical_backing(
            boot_bank,
            &bad_alias,
            &proven_alias,
            0x0020_0400,
            0x0020_0410
        ));

        let good_alias = BootCaptureBankV1 {
            physical_start: 0x0000_0400,
            ..bad_alias
        };
        assert!(compatible_physical_backing(
            boot_bank,
            &good_alias,
            &proven_alias,
            0x0020_0400,
            0x0020_0410
        ));
    }

    #[test]
    fn same_generation_containment_slicing_and_generational_reconciliation() {
        use super::super::{
            admit_boot_capture_receipt_reconciled, extract_boot_capture_physical_span_v1,
            rederive_boot_capture_physical_span_v1, run_deterministic_boot_capture,
            BootCaptureConfigV1, BootCaptureRunSnapshotV1, BootInputScheduleV1, RspLaunchPolicyV1,
        };

        // 1. Same-generation containment slicing must NEVER slice bytes from a
        //    different generation at an overlapping physical sub-span.
        let g0_words: [u32; 4] = [0x2402_0011, 0x2402_0012, 0x03e0_0008, 0x0000_0000];
        let g1_words: [u32; 4] = [0x2402_0021, 0x2402_0022, 0x03e0_0008, 0x0000_0000];
        let g0_bytes: Vec<u8> = g0_words.iter().flat_map(|w| w.to_be_bytes()).collect();
        let g1_bytes: Vec<u8> = g1_words.iter().flat_map(|w| w.to_be_bytes()).collect();
        let snapshot = BootCaptureRunSnapshotV1 {
            normalized_rom_sha256: "a".repeat(64),
            instruction_budget: 4_096,
            retired_instructions: 100,
            rsp_launch_policy: RspLaunchPolicyV1::StopAtFirstLaunch,
            rsp_modeled_tasks: 0,
            input_schedule: BootInputScheduleV1::Neutral,
            vi_cadence: Default::default(),
            superseded_banks: 1,
            banks: vec![
                BootCaptureBankV1 {
                    bank: "boot_capture_80200000".to_owned(),
                    va_start: 0x8020_0000,
                    va_end: 0x8020_0010,
                    physical_start: 0x0020_0000,
                    bytes_sha256: sha256_hex(&g0_bytes),
                    bytes: g0_bytes.clone(),
                    seed_roots: vec![0x8020_0000],
                    generation: 0,
                },
                BootCaptureBankV1 {
                    bank: "boot_capture_80200000_g1".to_owned(),
                    va_start: 0x8020_0000,
                    va_end: 0x8020_0010,
                    physical_start: 0x0020_0000,
                    bytes_sha256: sha256_hex(&g1_bytes),
                    bytes: g1_bytes.clone(),
                    seed_roots: vec![0x8020_0000],
                    generation: 1,
                },
            ],
        };
        let cfg = BootCaptureConfigV1::stop_at_first_launch(4_096);
        let sub_g0 =
            extract_boot_capture_physical_span_v1(&snapshot, cfg, 0x0020_0004, 8, 0).unwrap();
        let sub_g1 =
            extract_boot_capture_physical_span_v1(&snapshot, cfg, 0x0020_0004, 8, 1).unwrap();
        assert_eq!(sub_g0, g0_bytes[4..12]);
        assert_eq!(sub_g1, g1_bytes[4..12]);
        assert_ne!(sub_g0, sub_g1);
        assert!(matches!(
            extract_boot_capture_physical_span_v1(&snapshot, cfg, 0x0020_0004, 8, 2),
            Err(BootCaptureError::RederivationFailed { .. })
        ));

        // 2. Generational boot capture overlapping a non-swappable proven bank:
        //    boot loads Image A ([prefix_fn @ 0x8020_0000, tail_a @ 0x8020_0010])
        //    and calls both, then loads Image B ([prefix_fn @ 0x8020_0000,
        //    tail_b @ 0x8020_0010]) with identical prefix bytes and different
        //    tail bytes, and calls both. A pre-existing non-swappable proven
        //    bank covers [0x8020_0000, 0x8020_0010).
        const BOOT_START: u32 = 0x8000_0400;
        const SLOT: u32 = 0x8020_0000;
        let put_u32 = |buf: &mut [u8], off: usize, word: u32| {
            buf[off..off + 4].copy_from_slice(&word.to_be_bytes());
        };
        let mut raw = vec![0u8; 0x3000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, BOOT_START);
        raw[0x20..0x24].copy_from_slice(b"GREC");
        let pi_load_and_call_both = |rom_off: u32| -> Vec<u32> {
            vec![
                0x3c08_a460,                      // lui $t0, 0xa460
                0x3c09_0020,                      // lui $t1, 0x0020 (dram)
                0xad09_0000,                      // sw  $t1, 0($t0)
                0x3c09_1000,                      // lui $t1, 0x1000 (cart)
                0x3529_0000 | (rom_off & 0xffff), // ori $t1, $t1, rom_off
                0xad09_0004,                      // sw  $t1, 4($t0)
                0x2409_001b,                      // addiu $t1, $zero, 27 (28 bytes)
                0xad09_000c,                      // sw  $t1, 12($t0)
                0x0c08_0000,                      // jal 0x8020_0000 (prefix)
                0x0000_0000,                      // nop
                0x0c08_0004,                      // jal 0x8020_0010 (tail)
                0x0000_0000,                      // nop
            ]
        };
        let mut boot_words = Vec::new();
        boot_words.extend(pi_load_and_call_both(0x2000));
        boot_words.extend(pi_load_and_call_both(0x2100));
        boot_words.push(0x03e0_0008); // jr $ra
        boot_words.push(0x0000_0000); // nop
        for (i, w) in boot_words.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + i * 4, *w);
        }
        // Image A at ROM 0x2000 (28 bytes): shared prefix [0..16) + tail A [16..28)
        let img_a: [u32; 7] = [
            0x2402_0007, 0x03e0_0008, 0x0000_0000, 0x0000_0000, // prefix [0x8020_0000..0x8020_0010)
            0x2402_0001, 0x03e0_0008, 0x0000_0000,              // tail A [0x8020_0010..0x8020_001c)
        ];
        // Image B at ROM 0x2100 (28 bytes): identical prefix [0..16) + tail B [16..28)
        let img_b: [u32; 7] = [
            0x2402_0007, 0x03e0_0008, 0x0000_0000, 0x0000_0000, // prefix [0x8020_0000..0x8020_0010)
            0x2402_0002, 0x03e0_0008, 0x0000_0000,              // tail B [0x8020_0010..0x8020_001c)
        ];
        for (i, w) in img_a.iter().enumerate() {
            put_u32(&mut raw, 0x2000 + i * 4, *w);
        }
        for (i, w) in img_b.iter().enumerate() {
            put_u32(&mut raw, 0x2100 + i * 4, *w);
        }
        let rom = crate::normalize(&raw).unwrap();
        let receipt = run_deterministic_boot_capture(&rom, cfg).unwrap();
        assert!(receipt.is_generational());
        assert_eq!(receipt.banks.len(), 2);

        // Pre-existing non-swappable proven bank covering the shared prefix [0x8020_0000..0x8020_0010).
        let mut facts = FactDb::new();
        let prefix_map = facts.insert(Fact::RomMapping {
            bank: "proven_prefix".to_owned(),
            rom_space: RomAddressSpace::Physical,
            rom_start: 0x2000,
            rom_end: 0x2010,
            va_start: SLOT,
            va_end: SLOT + 0x10,
        });
        facts
            .conclude("bank:proven_prefix", ProofState::Proven, vec![prefix_map], "test")
            .unwrap();

        let admission = admit_boot_capture_receipt_reconciled(&rom, &mut facts, &receipt).unwrap();
        assert_eq!(admission.reconciled_proven_banks, vec!["proven_prefix"]);
        assert_eq!(admission.admitted_banks.len(), 2);
        // Both trimmed sub-spans preserve their distinct generation and re-derive cleanly.
        assert_eq!(admission.admitted_banks[0].bank.bank, "boot_capture_80200010");
        assert_eq!(admission.admitted_banks[0].bank.generation, 0);
        assert_eq!(admission.admitted_banks[0].bank.va_start, SLOT + 0x10);
        assert_eq!(admission.admitted_banks[0].bank.va_end, SLOT + 0x1c);
        assert_eq!(admission.admitted_banks[1].bank.bank, "boot_capture_80200010_g1");
        assert_eq!(admission.admitted_banks[1].bank.generation, 1);
        assert_eq!(admission.admitted_banks[1].bank.va_start, SLOT + 0x10);
        assert_eq!(admission.admitted_banks[1].bank.va_end, SLOT + 0x1c);
        assert_eq!(
            rederive_boot_capture_physical_span_v1(&rom, cfg, 0x0020_0010, 12, 0).unwrap(),
            admission.admitted_banks[0].bank.bytes
        );
        assert_eq!(
            rederive_boot_capture_physical_span_v1(&rom, cfg, 0x0020_0010, 12, 1).unwrap(),
            admission.admitted_banks[1].bank.bytes
        );
        assert_ne!(
            admission.admitted_banks[0].bank.bytes,
            admission.admitted_banks[1].bank.bytes
        );

        // Negative control: if a non-swappable proven bank DISAGREES with a
        // generational bank over the overlap, admission MUST still fail closed
        // with OverlapsProvenBank.
        let mut mismatch_facts = FactDb::new();
        let bad_prefix = mismatch_facts.insert(Fact::RomMapping {
            bank: "mismatched_prefix".to_owned(),
            rom_space: RomAddressSpace::Physical,
            rom_start: 0x2010, // tail bytes != prefix bytes!
            rom_end: 0x201c,
            va_start: SLOT,
            va_end: SLOT + 0x0c,
        });
        mismatch_facts
            .conclude(
                "bank:mismatched_prefix",
                ProofState::Proven,
                vec![bad_prefix],
                "test",
            )
            .unwrap();
        assert!(matches!(
            admit_boot_capture_receipt_reconciled(&rom, &mut mismatch_facts, &receipt),
            Err(BootCaptureError::OverlapsProvenBank { existing_bank, .. })
                if existing_bank == "mismatched_prefix"
        ));
    }

    #[test]
    fn batch6a_swappable_overlay_promotion_enforces_boot_physical_immutability_and_resident_boot_protection()
    {
        // Build a synthetic non-generational (`superseded_banks == 0`,
        // `generation == 0`) V1 Neutral ROM that:
        //   1. Installs a KUSEG TLB alias (`0x0020_0400 -> PA 0x0000_0400`,
        //      physically aliasing resident `boot`) and calls `0x0020_04c0`.
        //   2. PI-DMAs a payload from ROM 0x2000 to `PAYLOAD_VA` (`0x8020_0000`)
        //      and calls `PAYLOAD_VA`.
        const ALIAS_VA: u32 = 0x0020_04c0;
        let mut raw = vec![0u8; 0x10_000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, ENTRY_VA);

        let dram_phys = PAYLOAD_VA & 0x1fff_ffff;
        let cart_addr = 0x1000_0000 | CODE_ROM_OFFSET;
        let boot_words: &[u32] = &[
            0x27bd_fff0, // addiu $sp, $sp, -16
            0xafbf_000c, // sw    $ra, 12($sp)
            // Map KUSEG 0x0020_0000..0x0020_1000 -> PA 0x0000_0000..0x0000_1000 (aliases boot!).
            0x4080_2800, // mtc0  $zero, PageMask (4 KiB pages)
            0x3c08_0020, // lui   $t0, 0x0020 (EntryHi VPN2 = 0x0020_0000)
            0x4088_5000, // mtc0  $t0, EntryHi
            0x2408_001b, // addiu $t0, $zero, 0x1b (EntryLo0: PFN=0, C=3, D=0, V=1, G=1)
            0x4088_1000, // mtc0  $t0, EntryLo0
            0x2408_0001, // addiu $t0, $zero, 0x01 (EntryLo1: invalid, G=1)
            0x4088_1800, // mtc0  $t0, EntryLo1
            0x4080_0000, // mtc0  $zero, Index (slot 0)
            0x4200_0002, // tlbwi
            // Call KUSEG alias of resident boot routine at 0x0020_04c0.
            0x3c08_0020, // lui   $t0, 0x0020
            0x3508_04c0, // ori   $t0, $t0, 0x04c0
            0x0100_f809, // jalr  $ra, $t0
            0x0000_0000, // nop
            // PI DMA 16 bytes from ROM 0x2000 to 0x8020_0000.
            0x3c08_a460, // lui   $t0, 0xa460 (PI_BASE)
            0x3c09_0000 | (dram_phys >> 16),
            0x3529_0000 | (dram_phys & 0xffff),
            0xad09_0000, // sw    $t1, 0($t0) -> PI_DRAM_ADDR
            0x3c09_0000 | (cart_addr >> 16),
            0x3529_0000 | (cart_addr & 0xffff),
            0xad09_0004, // sw    $t1, 4($t0) -> PI_CART_ADDR
            0x2409_000f, // addiu $t1, $zero, 15 (16 bytes)
            0xad09_000c, // sw    $t1, 12($t0) -> PI_WR_LEN
            jal(PAYLOAD_VA),
            0x0000_0000, // nop
            0x8fbf_000c, // lw    $ra, 12($sp)
            0x27bd_0010, // addiu $sp, $sp, 16
            0x03e0_0008, // jr    $ra
            0x0000_0000, // nop
        ];
        for (i, &w) in boot_words.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + i * 4, w);
        }
        // Resident boot helper at VA 0x8000_04c0 (ROM 0x10c0, PA 0x4c0), called via KUSEG 0x0020_04c0.
        put_u32(&mut raw, 0x10c0, 0x2402_0077); // addiu $v0, $zero, 0x77
        put_u32(&mut raw, 0x10c4, 0x03e0_0008); // jr    $ra
        put_u32(&mut raw, 0x10c8, 0x0000_0000); // nop
        // Payload at ROM 0x2000 -> VA 0x8020_0000:
        put_u32(&mut raw, CODE_ROM_OFFSET as usize, 0x2402_002a);
        put_u32(&mut raw, CODE_ROM_OFFSET as usize + 4, 0x03e0_0008);
        put_u32(&mut raw, CODE_ROM_OFFSET as usize + 8, 0x0000_0000);
        put_u32(&mut raw, CODE_ROM_OFFSET as usize + 12, 0x0000_0000);

        let rom = normalize(&raw).expect("synthetic ROM normalizes");
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(10_000),
        )
        .unwrap();
        assert!(!receipt.requires_guarded_catalog_admission());
        assert_eq!(receipt.superseded_banks, 0);
        assert!(receipt.banks.iter().any(|b| b.va_start <= ALIAS_VA && ALIAS_VA < b.va_end));
        assert!(receipt.banks.iter().any(|b| b.va_start == PAYLOAD_VA));

        // 1. Without a conflicting swappable overlay, the V1 Neutral receipt stays
        //    on the flat resident path (`requires_guarded_catalog == false`).
        let mut resident_facts = FactDb::new();
        let resident_adm =
            admit_boot_capture_receipt_reconciled(&rom, &mut resident_facts, &receipt).unwrap();
        assert!(!resident_adm.requires_guarded_catalog);

        // 2. When a swappable `recovered_overlay_0` conflicts with `PAYLOAD_VA`,
        //    reconciliation promotes `requires_guarded_catalog = true`, which MUST
        //    re-verify resident `boot` physical immutability and reject the KUSEG
        //    boot alias with `GenerationalBootPhysicalAlias` BEFORE mutating `facts`.
        let mut alias_conflict_facts = FactDb::new();
        insert_proven_rom_bank(
            &mut alias_conflict_facts,
            "recovered_overlay_0",
            CODE_ROM_OFFSET + 0x1000,
            CODE_ROM_OFFSET + 0x1010,
            PAYLOAD_VA,
            PAYLOAD_VA + 0x10,
            true,
        );
        let before = alias_conflict_facts.proven_bank_images();
        let err =
            admit_boot_capture_receipt_reconciled(&rom, &mut alias_conflict_facts, &receipt)
                .unwrap_err();
        assert!(
            matches!(err, BootCaptureError::GenerationalBootPhysicalAlias { .. }),
            "promoted swappable-overlay capture must reject KUSEG resident boot alias with GenerationalBootPhysicalAlias, got {err:?}"
        );
        assert_eq!(
            alias_conflict_facts.proven_bank_images(),
            before,
            "failed admission must not mutate FactDb"
        );

        // 3. `is_swappable_proven_bank` MUST always return false for `BOOT_BANK`,
        //    even if another proven bank overlaps `boot` in `existing_images`.
        let boot_img = ProvenBankImageV1 {
            bank: BOOT_BANK.to_owned(),
            va_start: ENTRY_VA,
            va_end: ENTRY_VA + 0x1000,
            backing: BankBackingV1::RomAffine {
                rom_space: RomAddressSpace::Physical,
                rom_start: 0x1000,
                rom_end: 0x2000,
            },
        };
        let overlapping_ov = ProvenBankImageV1 {
            bank: "recovered_overlay_0".to_owned(),
            va_start: ENTRY_VA + 0x800,
            va_end: ENTRY_VA + 0x1000,
            backing: BankBackingV1::RomAffine {
                rom_space: RomAddressSpace::Physical,
                rom_start: 0x2000,
                rom_end: 0x2800,
            },
        };
        let empty_facts = FactDb::new();
        assert!(
            !is_swappable_proven_bank(
                &empty_facts,
                &[boot_img.clone(), overlapping_ov.clone()],
                &boot_img,
            ),
            "BOOT_BANK must never be classified as swappable"
        );
        assert!(is_swappable_proven_bank(
            &empty_facts,
            &[boot_img, overlapping_ov.clone()],
            &overlapping_ov,
        ));
    }

    #[test]
    fn oam_shape_a_captured_contains_competing_overlay_models_distinct_catalog_generations() {
        use crate::dense_aot_pack::{build_dense_aot_pack_v1, DenseAotGenerationInput};
        use crate::generation_topology::{
            build_generation_topology_with_boot_captures_v1, CatalogGenerationRoleV1,
        };
        use crate::overlay_recipe::{OverlayLoadRecipeV1, OVERLAY_RECIPE_SCHEMA_V1};
        use crate::runtime_generation_catalog::build_backed_dense_generation_catalog_with_boot_captures_v1;
        use fn64_cpu_runtime::{CodeOrigin, GenerationLookupError, GuestPc, Rdram, RDRAM_LEN};

        // Shape A: captured [0x8020_0000, 0x8020_0050) strictly contains
        // swappable `recovered_overlay_0` [0x8020_0020, 0x8020_0040) with
        // competing code bytes in both the overlay slot and surrounding span.
        let payload = three_section_payload();
        let mut rom = synthetic_pi_dma_rom(&payload, PAYLOAD_VA, &[]);
        // Place distinct competing overlay code at ROM 0x3000..0x3020.
        let ov_rom: u32 = 0x3000;
        let ov_words: [u32; 8] = [
            0x2402_0077,
            0x03e0_0008,
            0x0000_0000,
            0x0000_0000,
            0x2402_0088,
            0x03e0_0008,
            0x0000_0000,
            0x0000_0000,
        ];
        {
            let mut raw = rom.bytes.clone();
            for (i, &w) in ov_words.iter().enumerate() {
                put_u32(&mut raw, ov_rom as usize + i * 4, w);
            }
            rom = normalize(&raw).unwrap();
        }
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(10_000),
        )
        .unwrap();
        assert_eq!(receipt.banks.len(), 1);
        assert_eq!(receipt.banks[0].va_start, PAYLOAD_VA);
        assert_eq!(receipt.banks[0].va_end, PAYLOAD_VA + 0x50);

        let mut facts = FactDb::new();
        insert_proven_rom_bank(
            &mut facts,
            "recovered_overlay_0",
            ov_rom,
            ov_rom + 0x20,
            PAYLOAD_VA + 0x20,
            PAYLOAD_VA + 0x40,
            true,
        );

        let admission = admit_boot_capture_receipt_reconciled(&rom, &mut facts, &receipt).unwrap();
        assert!(admission.requires_guarded_catalog);
        assert!(admission.reconciled_proven_banks.is_empty());
        assert_eq!(admission.admitted_banks.len(), 1);
        let cap_bank = &admission.admitted_banks[0].bank;
        assert_eq!(cap_bank.va_start, PAYLOAD_VA);
        assert_eq!(cap_bank.va_end, PAYLOAD_VA + 0x50);

        // Compose both generations into `GenerationTopologyV1` and
        // `BackedPrecompiledGenerationCatalogV1` and verify live SHA-256
        // switching + write-watch invalidation.
        let ov_sha = sha256_hex(&rom.bytes[ov_rom as usize..(ov_rom + 0x20) as usize]);
        let ov_recipe = OverlayLoadRecipeV1 {
            schema: OVERLAY_RECIPE_SCHEMA_V1.to_owned(),
            descriptor_rom_offset: 0x1800,
            rom_start: ov_rom,
            rom_end: ov_rom + 0x20,
            load_start: PAYLOAD_VA + 0x20,
            text_start: PAYLOAD_VA + 0x20,
            text_end: PAYLOAD_VA + 0x40,
            data_start: PAYLOAD_VA + 0x40,
            data_end: PAYLOAD_VA + 0x40,
            bss_start: PAYLOAD_VA + 0x40,
            bss_end: PAYLOAD_VA + 0x40,
            loaded_sha256: ov_sha.clone(),
            text_sha256: ov_sha,
        };
        let dense_pack = build_dense_aot_pack_v1(
            &rom,
            &[
                DenseAotGenerationInput {
                    name: BOOT_BANK,
                    source_rom_start: 0x1000,
                    source_rom_end: 0x2000,
                    load_start: ENTRY_VA,
                    text_start: ENTRY_VA,
                    text_end: ENTRY_VA + 0x1000,
                    data_start: ENTRY_VA + 0x1000,
                    data_end: ENTRY_VA + 0x1000,
                    bss_start: ENTRY_VA + 0x1000,
                    bss_end: ENTRY_VA + 0x1000,
                },
                DenseAotGenerationInput::from(("recovered_overlay_0", &ov_recipe)),
            ],
        )
        .unwrap();
        let captured = vec![cap_bank.clone()];
        let topology = build_generation_topology_with_boot_captures_v1(
            &rom,
            &dense_pack,
            BOOT_BANK,
            b"fn64:test-oam-shape-a:v1:",
            &[ov_recipe],
            &captured,
        )
        .unwrap();
        assert_eq!(topology.generations.len(), 2);
        assert!(topology
            .generations
            .iter()
            .any(|g| g.role == CatalogGenerationRoleV1::Overlay));
        assert!(topology
            .generations
            .iter()
            .any(|g| g.role == CatalogGenerationRoleV1::BootCapture));

        let mut catalog = build_backed_dense_generation_catalog_with_boot_captures_v1(
            &rom,
            &dense_pack,
            &topology,
            &captured,
        )
        .unwrap();
        let ov_gen_id = catalog
            .generations()
            .iter()
            .find(|g| g.origin() == CodeOrigin::ProvenOverlay)
            .unwrap()
            .id();
        let cap_gen_id = catalog
            .generations()
            .iter()
            .find(|g| g.origin() == CodeOrigin::BootCapture)
            .unwrap()
            .id();

        let mut storage = vec![0u8; RDRAM_LEN];
        {
            let mut mem = Rdram::new(&mut storage);
            for (i, &w) in ov_words.iter().enumerate() {
                mem.store_w(u64::from(PAYLOAD_VA + 0x20) + (i as u64) * 4, w);
            }
            let act = catalog
                .activate_for_fetch(GuestPc::new(PAYLOAD_VA + 0x20), &mem)
                .expect("overlay bytes activate ProvenOverlay generation");
            assert_eq!(act.generation, ov_gen_id);
        }
        let retired = catalog
            .invalidate_physical_write(
                (PAYLOAD_VA + 0x20) & 0x1fff_ffff,
                (PAYLOAD_VA + 0x40) & 0x1fff_ffff,
            )
            .unwrap();
        assert_eq!(retired, vec![ov_gen_id]);
        {
            let mut mem = Rdram::new(&mut storage);
            for (i, &w) in payload.iter().enumerate() {
                mem.store_w(u64::from(PAYLOAD_VA) + (i as u64) * 4, w);
            }
            let act = catalog
                .activate_for_fetch(GuestPc::new(PAYLOAD_VA + 0x20), &mem)
                .expect("captured bytes activate BootCapture generation");
            assert_eq!(act.generation, cap_gen_id);
        }
        catalog
            .invalidate_physical_write(PAYLOAD_VA & 0x1fff_ffff, (PAYLOAD_VA & 0x1fff_ffff) + 4)
            .unwrap();
        {
            let mut mem = Rdram::new(&mut storage);
            mem.store_w(u64::from(PAYLOAD_VA), payload[0] ^ 1);
            assert!(matches!(
                catalog.activate_for_fetch(GuestPc::new(PAYLOAD_VA + 0x20), &mem),
                Err(GenerationLookupError::NoGenerationMatched { .. })
            ));
        }
    }

    #[test]
    fn oam_shape_b_large_capture_reconciles_one_of_many_overlays_and_cuts_slot() {
        // Shape B: captured [0x8020_0000, 0x8020_0078) contains a shared slot
        // held by 3 proven swappable overlays at 0x8020_0020 (matching exactly
        // `recovered_overlay_1`), with resident code before (0x00..0x20) and
        // after (0x60..0x70) plus non-code heap writes in the longer slot
        // (0x40..0x50) and trailing zero-root writes (0x70..0x78).
        let mut payload = three_section_payload();
        // Extend to 0x70 bytes: 0x50..0x60 data, 0x60..0x70 resident tail fn.
        payload.extend_from_slice(&[
            0x0000_0000, // 0x50
            0x0000_0000, // 0x54
            0x0000_0000, // 0x58
            0x0000_0000, // 0x5c
            0x2402_0099, // 0x60: resident tail fn
            0x03e0_0008, // 0x64
            0x0000_0000, // 0x68
            0x0000_0000, // 0x6c
        ]);
        // Make section C (0x40..0x50) call 0x60 before returning, while active
        // overlay_1 is section B (0x20..0x40).
        let rom = synthetic_pi_dma_rom(
            &payload,
            PAYLOAD_VA,
            &[(PAYLOAD_VA + 0x70, 0x1122_3344), (PAYLOAD_VA + 0x74, 0x5566_7788)],
        );
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(10_000),
        )
        .unwrap();
        assert_eq!(receipt.banks[0].va_start, PAYLOAD_VA);
        assert_eq!(receipt.banks[0].va_end, PAYLOAD_VA + 0x78);

        let mut facts = FactDb::new();
        // Overlay 0 (shorter, mismatched)
        insert_proven_rom_bank(
            &mut facts,
            "recovered_overlay_0",
            CODE_ROM_OFFSET + 0x1000,
            CODE_ROM_OFFSET + 0x1010,
            PAYLOAD_VA + 0x20,
            PAYLOAD_VA + 0x30,
            true,
        );
        // Overlay 1 (EXACT match on [0x20..0x40))
        insert_proven_rom_bank(
            &mut facts,
            "recovered_overlay_1",
            CODE_ROM_OFFSET + 0x20,
            CODE_ROM_OFFSET + 0x40,
            PAYLOAD_VA + 0x20,
            PAYLOAD_VA + 0x40,
            true,
        );
        // Overlay 2 (longer mismatched covering [0x20..0x40) only; code at 0x40..0x50 stays outside)
        insert_proven_rom_bank(
            &mut facts,
            "recovered_overlay_2",
            CODE_ROM_OFFSET + 0x2000,
            CODE_ROM_OFFSET + 0x2020,
            PAYLOAD_VA + 0x20,
            PAYLOAD_VA + 0x40,
            true,
        );

        let admission = admit_boot_capture_receipt_reconciled(&rom, &mut facts, &receipt).unwrap();
        assert_eq!(admission.reconciled_proven_banks, vec!["recovered_overlay_1"]);
        assert!(!admission.requires_guarded_catalog);
        assert_eq!(admission.admitted_banks.len(), 2);
        assert_eq!(admission.admitted_banks[0].bank.va_start, PAYLOAD_VA);
        assert_eq!(admission.admitted_banks[0].bank.va_end, PAYLOAD_VA + 0x20);
        assert_eq!(admission.admitted_banks[1].bank.va_start, PAYLOAD_VA + 0x40);
        assert_eq!(admission.admitted_banks[1].bank.va_end, PAYLOAD_VA + 0x78);
    }

    #[test]
    fn oam_shape_c_capture_starts_at_overlay_start_absorbs_matching_or_promotes_competing() {
        // Shape C: captured span starts at overlay start [C, D + tail).
        // Payload has code at 0x00..0x10 and mutable .data at 0x10..0x20, plus
        // trailing non-code write at 0x20..0x24.
        let payload = vec![
            0x2402_002a,
            0x03e0_0008,
            0x0000_0000,
            0x0000_0000,
            0x1111_1111,
            0x2222_2222,
            0x3333_3333,
            0x4444_4444,
        ];
        let rom = synthetic_pi_dma_rom(
            &payload,
            PAYLOAD_VA,
            &[(PAYLOAD_VA + 0x10, 0xdead_beef), (PAYLOAD_VA + 0x20, 0xabcd_1234)],
        );
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(10_000),
        )
        .unwrap();
        assert_eq!(receipt.banks[0].va_start, PAYLOAD_VA);
        assert_eq!(receipt.banks[0].va_end, PAYLOAD_VA + 0x24);

        // C1: matching swappable overlay (with guest-mutated .data) absorbs cleanly.
        let mut facts_match = FactDb::new();
        insert_proven_rom_bank(
            &mut facts_match,
            "recovered_overlay_10",
            CODE_ROM_OFFSET,
            CODE_ROM_OFFSET + 0x20,
            PAYLOAD_VA,
            PAYLOAD_VA + 0x20,
            true,
        );
        insert_supported_entry(&mut facts_match, "recovered_overlay_10", PAYLOAD_VA);
        let adm_match =
            admit_boot_capture_receipt_reconciled(&rom, &mut facts_match, &receipt).unwrap();
        assert_eq!(
            adm_match.reconciled_proven_banks,
            vec!["recovered_overlay_10"]
        );
        assert!(adm_match.admitted_banks.is_empty());
        assert!(!adm_match.requires_guarded_catalog);

        // C2: competing swappable overlay (different code at [C, D)) promotes
        // to guarded catalog and preserves the captured span as a distinct generation.
        let mut facts_compete = FactDb::new();
        insert_proven_rom_bank(
            &mut facts_compete,
            "recovered_overlay_10",
            CODE_ROM_OFFSET + 0x1000,
            CODE_ROM_OFFSET + 0x1020,
            PAYLOAD_VA,
            PAYLOAD_VA + 0x20,
            true,
        );
        let adm_compete =
            admit_boot_capture_receipt_reconciled(&rom, &mut facts_compete, &receipt).unwrap();
        assert!(adm_compete.requires_guarded_catalog);
        assert!(adm_compete.reconciled_proven_banks.is_empty());
        assert_eq!(adm_compete.admitted_banks.len(), 1);
        assert_eq!(adm_compete.admitted_banks[0].bank.va_start, PAYLOAD_VA);
        assert_eq!(
            adm_compete.admitted_banks[0].bank.va_end,
            PAYLOAD_VA + 0x24
        );
    }

    #[test]
    fn oam_shape_d_partial_and_multigen_preserves_competing_slot_and_dedups_trimmed_prefixes() {
        use crate::dense_aot_pack::{build_dense_aot_pack_v1, DenseAotGenerationInput};
        use crate::generation_topology::build_generation_topology_with_boot_captures_v1;
        use crate::overlay_recipe::{OverlayLoadRecipeV1, OVERLAY_RECIPE_SCHEMA_V1};
        use crate::runtime_generation_catalog::build_backed_dense_generation_catalog_with_boot_captures_v1;

        // D1: Captured [0x8020_0000, 0x8020_0050) overlaps:
        //   - reconciled prefix overlay `recovered_overlay_4` [0x8020_0000, 0x8020_0020)
        //   - unreconciled sibling overlay `recovered_overlay_61` [0x8020_0020, 0x8020_0030)
        //     (overlapping non-code data inside the competing slot)
        //   - competing partial overlay `recovered_overlay_8` [0x8020_0028, 0x8020_0080)
        //     (covering code at 0x8020_0040)
        // `recovered_overlay_4` must be subtracted, while `recovered_overlay_61`
        // (touching kept `recovered_overlay_8`) must NOT punch a hole at [0x20..0x30).
        let payload = vec![
            // 0x00..0x20: matches recovered_overlay_4; calls 0x40
            0x27bd_fff0,
            0xafbf_000c,
            jal(PAYLOAD_VA + 0x40),
            0x0000_0000,
            0x8fbf_000c,
            0x27bd_0010,
            0x03e0_0008,
            0x0000_0000,
            // 0x20..0x40: rodata/constants inside competing slot
            0x1111_2222,
            0x3333_4444,
            0x5555_6666,
            0x7777_8888,
            0x9999_aaaa,
            0xbbbb_cccc,
            0xdddd_eeee,
            0xffff_0001,
            // 0x40..0x50: competing code inside recovered_overlay_8
            0x2402_002a,
            0x03e0_0008,
            0x0000_0000,
            0x0000_0000,
        ];
        let rom = synthetic_pi_dma_rom(&payload, PAYLOAD_VA, &[]);
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(10_000),
        )
        .unwrap();

        let mut facts = FactDb::new();
        insert_proven_rom_bank(
            &mut facts,
            "recovered_overlay_4",
            CODE_ROM_OFFSET,
            CODE_ROM_OFFSET + 0x20,
            PAYLOAD_VA,
            PAYLOAD_VA + 0x20,
            true,
        );
        insert_proven_rom_bank(
            &mut facts,
            "recovered_overlay_61",
            CODE_ROM_OFFSET + 0x1000,
            CODE_ROM_OFFSET + 0x1010,
            PAYLOAD_VA + 0x20,
            PAYLOAD_VA + 0x30,
            true,
        );
        insert_proven_rom_bank(
            &mut facts,
            "recovered_overlay_8",
            CODE_ROM_OFFSET + 0x2000,
            CODE_ROM_OFFSET + 0x2058,
            PAYLOAD_VA + 0x28,
            PAYLOAD_VA + 0x80,
            true,
        );

        let adm = admit_boot_capture_receipt_reconciled(&rom, &mut facts, &receipt).unwrap();
        assert!(adm.requires_guarded_catalog);
        assert_eq!(adm.reconciled_proven_banks, vec!["recovered_overlay_4"]);
        assert_eq!(adm.admitted_banks.len(), 1);
        // Starts at 0x8020_0020 (only reconciled overlay_4 subtracted; sibling
        // unreconciled overlay_61 did NOT punch a hole at [0x20..0x30)).
        assert_eq!(adm.admitted_banks[0].bank.va_start, PAYLOAD_VA + 0x20);
        assert_eq!(adm.admitted_banks[0].bank.va_end, PAYLOAD_VA + 0x50);

        // D2: Multi-generation capture where gen 0 and gen 1 share identical
        // resident prefix [0x8020_0000, 0x8020_0020) (two distinct functions at
        // 0x8020_0000 and 0x8020_0010, called by tail_a in gen 0 and tail_b in
        // gen 1 respectively) and differ on swappable suffix [0x8020_0020, 0x8020_0040)
        // matching overlay_a and overlay_b. Deduplicating the trimmed identical
        // prefix merges both disjoint seed-root sets and prevents spurious
        // `AmbiguousImageIdentity` when building `BackedPrecompiledGenerationCatalogV1`.
        let mut raw = vec![0u8; 0x3000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, ENTRY_VA);
        let load_and_call_tail = |rom_off: u32| -> Vec<u32> {
            vec![
                0x3c08_a460,
                0x3c09_0020,
                0xad09_0000,
                0x3c09_1000,
                0x3529_0000 | (rom_off & 0xffff),
                0xad09_0004,
                0x2409_003f, // 64 bytes (0x40)
                0xad09_000c,
                jal(PAYLOAD_VA + 0x20),
                0x0000_0000,
            ]
        };
        let mut boot_words = vec![
            0x27bd_fff0, // addiu $sp, $sp, -16
            0xafbf_000c, // sw $ra, 12($sp)
        ];
        boot_words.extend(load_and_call_tail(0x2000));
        // Clear 0x8020_0000 before reloading img_b so gen 0 is superseded and
        // its observed root 0x8020_0000 is forgotten before gen 1 runs.
        boot_words.extend_from_slice(&[
            0x3c0a_8020, // lui $t2, 0x8020
            0xad40_0000, // sw  $zero, 0($t2)
        ]);
        boot_words.extend(load_and_call_tail(0x2100));
        boot_words.extend_from_slice(&[
            0x8fbf_000c, // lw $ra, 12($sp)
            0x27bd_0010, // addiu $sp, $sp, 16
            0x03e0_0008, // jr $ra
            0x0000_0000, // nop
        ]);
        for (i, &w) in boot_words.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + i * 4, w);
        }
        let img_a: [u32; 16] = [
            0x2402_0007, 0x03e0_0008, 0x0000_0000, 0x0000_0000, // fn_p0 @ 0x00
            0x2402_0008, 0x03e0_0008, 0x0000_0000, 0x0000_0000, // fn_p1 @ 0x10
            // tail_a @ 0x20..0x40: calls fn_p0 (0x00)
            0x27bd_fff0, 0xafbf_000c, jal(PAYLOAD_VA), 0x0000_0000,
            0x8fbf_000c, 0x27bd_0010, 0x03e0_0008, 0x0000_0000,
        ];
        let img_b: [u32; 16] = [
            0x2402_0007, 0x03e0_0008, 0x0000_0000, 0x0000_0000, // fn_p0 @ 0x00
            0x2402_0008, 0x03e0_0008, 0x0000_0000, 0x0000_0000, // fn_p1 @ 0x10
            // tail_b @ 0x20..0x40: calls fn_p1 (0x10)
            0x27bd_fff0, 0xafbf_000c, jal(PAYLOAD_VA + 0x10), 0x0000_0000,
            0x8fbf_000c, 0x27bd_0010, 0x03e0_0008, 0x0000_0000,
        ];
        for (i, &w) in img_a.iter().enumerate() {
            put_u32(&mut raw, 0x2000 + i * 4, w);
        }
        for (i, &w) in img_b.iter().enumerate() {
            put_u32(&mut raw, 0x2100 + i * 4, w);
        }
        let multi_rom = normalize(&raw).unwrap();
        let multi_receipt = run_deterministic_boot_capture(
            &multi_rom,
            BootCaptureConfigV1::stop_at_first_launch(10_000),
        )
        .unwrap();
        assert!(multi_receipt.is_generational());
        assert_eq!(multi_receipt.banks.len(), 2);
        // Verify gen 0 and gen 1 carry genuinely disjoint prefix roots before
        // deduplication so root-union is directly proved.
        assert_eq!(
            multi_receipt.banks[0].seed_roots,
            vec![PAYLOAD_VA, PAYLOAD_VA + 0x20]
        );
        assert_eq!(
            multi_receipt.banks[1].seed_roots,
            vec![PAYLOAD_VA + 0x10, PAYLOAD_VA + 0x20]
        );

        let mut multi_facts = FactDb::new();
        insert_proven_rom_bank(
            &mut multi_facts,
            "recovered_overlay_a",
            0x2020,
            0x2040,
            PAYLOAD_VA + 0x20,
            PAYLOAD_VA + 0x40,
            true,
        );
        insert_proven_rom_bank(
            &mut multi_facts,
            "recovered_overlay_b",
            0x2120,
            0x2140,
            PAYLOAD_VA + 0x20,
            PAYLOAD_VA + 0x40,
            true,
        );
        let multi_adm =
            admit_boot_capture_receipt_reconciled(&multi_rom, &mut multi_facts, &multi_receipt)
                .unwrap();
        assert_eq!(multi_adm.admitted_banks.len(), 1);
        assert_eq!(multi_adm.admitted_banks[0].bank.va_start, PAYLOAD_VA);
        assert_eq!(multi_adm.admitted_banks[0].bank.va_end, PAYLOAD_VA + 0x20);
        assert_eq!(
            multi_adm.admitted_banks[0].bank.seed_roots,
            vec![PAYLOAD_VA, PAYLOAD_VA + 0x10]
        );
        assert_eq!(
            multi_adm.reconciled_proven_banks,
            vec!["recovered_overlay_a", "recovered_overlay_b"]
        );

        let make_recipe = |rom_start: u32, rom_end: u32| {
            let sha = sha256_hex(&multi_rom.bytes[rom_start as usize..rom_end as usize]);
            OverlayLoadRecipeV1 {
                schema: OVERLAY_RECIPE_SCHEMA_V1.to_owned(),
                descriptor_rom_offset: 0x1800,
                rom_start,
                rom_end,
                load_start: PAYLOAD_VA + 0x20,
                text_start: PAYLOAD_VA + 0x20,
                text_end: PAYLOAD_VA + 0x40,
                data_start: PAYLOAD_VA + 0x40,
                data_end: PAYLOAD_VA + 0x40,
                bss_start: PAYLOAD_VA + 0x40,
                bss_end: PAYLOAD_VA + 0x40,
                loaded_sha256: sha.clone(),
                text_sha256: sha,
            }
        };
        let rec_a = make_recipe(0x2020, 0x2040);
        let rec_b = make_recipe(0x2120, 0x2140);
        let dense_pack = build_dense_aot_pack_v1(
            &multi_rom,
            &[
                DenseAotGenerationInput {
                    name: BOOT_BANK,
                    source_rom_start: 0x1000,
                    source_rom_end: 0x1800,
                    load_start: ENTRY_VA,
                    text_start: ENTRY_VA,
                    text_end: ENTRY_VA + 0x800,
                    data_start: ENTRY_VA + 0x800,
                    data_end: ENTRY_VA + 0x800,
                    bss_start: ENTRY_VA + 0x800,
                    bss_end: ENTRY_VA + 0x800,
                },
                DenseAotGenerationInput::from(("recovered_overlay_a", &rec_a)),
                DenseAotGenerationInput::from(("recovered_overlay_b", &rec_b)),
            ],
        )
        .unwrap();
        let captured = vec![multi_adm.admitted_banks[0].bank.clone()];
        let topology = build_generation_topology_with_boot_captures_v1(
            &multi_rom,
            &dense_pack,
            BOOT_BANK,
            b"fn64:test-oam-shape-d2:v1:",
            &[rec_a, rec_b],
            &captured,
        )
        .unwrap();
        let catalog = build_backed_dense_generation_catalog_with_boot_captures_v1(
            &multi_rom,
            &dense_pack,
            &topology,
            &captured,
        )
        .expect("deduplicated trimmed prefix must not trip AmbiguousImageIdentity");
        assert_eq!(catalog.generations().len(), 3);
    }

    #[test]
    fn negative_soundness_tampered_receipt_cross_va_physical_alias_and_protected_jump_table() {
        // 1. Tampered receipt bytes or digest overlapping a swappable overlay
        //    must fail closed before any FactDb mutation.
        let payload = vec![0x2402_002a, 0x03e0_0008, 0x0000_0000, 0x0000_0000];
        let rom = synthetic_pi_dma_rom(&payload, PAYLOAD_VA, &[]);
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(10_000),
        )
        .unwrap();
        let mut tampered_bytes = receipt.clone();
        tampered_bytes.banks[0].bytes[0] ^= 0xff;
        let mut facts = FactDb::new();
        insert_proven_rom_bank(
            &mut facts,
            "recovered_overlay_0",
            CODE_ROM_OFFSET + 0x1000,
            CODE_ROM_OFFSET + 0x1010,
            PAYLOAD_VA,
            PAYLOAD_VA + 0x10,
            true,
        );
        let before = facts.proven_bank_images();
        assert!(matches!(
            admit_boot_capture_receipt_reconciled(&rom, &mut facts, &tampered_bytes),
            Err(BootCaptureError::BankDigestMismatch { .. })
        ));
        assert_eq!(facts.proven_bank_images(), before);

        let mut tampered_rederive = tampered_bytes;
        tampered_rederive.banks[0].bytes_sha256 = sha256_hex(&tampered_rederive.banks[0].bytes);
        assert!(matches!(
            admit_boot_capture_receipt_reconciled(&rom, &mut facts, &tampered_rederive),
            Err(BootCaptureError::RederivationMismatch { .. })
        ));
        assert_eq!(facts.proven_bank_images(), before);

        // 2. Cross-VA KSEG1 physical alias of a KSEG0 proven bank:
        //    Boot PI-DMAs payload to PA 0x0020_0000 and calls KSEG1 0xa020_0000.
        let mut kseg1_raw = vec![0u8; 0x10_000];
        put_u32(&mut kseg1_raw, 0x00, 0x8037_1240);
        put_u32(&mut kseg1_raw, 0x08, ENTRY_VA);
        for (i, &w) in payload.iter().enumerate() {
            put_u32(&mut kseg1_raw, CODE_ROM_OFFSET as usize + i * 4, w);
        }
        let kseg1_boot: [u32; 17] = [
            0x27bd_fff0,
            0xafbf_000c,
            0x3c08_a460,
            0x3c09_0020,
            0xad09_0000,
            0x3c09_1000,
            0x3529_2000,
            0xad09_0004,
            0x2409_000f,
            0xad09_000c,
            0x3c0a_a020, // lui $t2, 0xa020 (KSEG1 alias of PA 0x0020_0000)
            0x0140_f809, // jalr $ra, $t2
            0x0000_0000,
            0x8fbf_000c,
            0x27bd_0010,
            0x03e0_0008,
            0x0000_0000,
        ];
        for (i, &w) in kseg1_boot.iter().enumerate() {
            put_u32(&mut kseg1_raw, 0x1000 + i * 4, w);
        }
        let kseg1_rom = normalize(&kseg1_raw).unwrap();
        let kseg1_receipt = run_deterministic_boot_capture(
            &kseg1_rom,
            BootCaptureConfigV1::stop_at_first_launch(10_000),
        )
        .unwrap();
        assert_eq!(kseg1_receipt.banks.len(), 1);
        assert_eq!(kseg1_receipt.banks[0].va_start, 0xa020_0000);
        assert_eq!(kseg1_receipt.banks[0].physical_start, 0x0020_0000);

        // 2a. Against a swappable KSEG0 overlay at the same physical RDRAM:
        //     must promote `requires_guarded_catalog = true` (never resident).
        let mut swappable_facts = FactDb::new();
        insert_proven_rom_bank(
            &mut swappable_facts,
            "recovered_overlay_0",
            CODE_ROM_OFFSET + 0x1000,
            CODE_ROM_OFFSET + 0x1010,
            PAYLOAD_VA,
            PAYLOAD_VA + 0x10,
            true,
        );
        let kseg1_adm = admit_boot_capture_receipt_reconciled(
            &kseg1_rom,
            &mut swappable_facts,
            &kseg1_receipt,
        )
        .unwrap();
        assert!(
            kseg1_adm.requires_guarded_catalog,
            "KSEG1 physical alias of swappable KSEG0 overlay must require guarded catalog"
        );

        // 2b. Against a non-swappable KSEG0 proven bank with conflicting bytes:
        //     must fail closed with OverlapsProvenBank.
        let mut conflict_facts = FactDb::new();
        insert_proven_rom_bank(
            &mut conflict_facts,
            "resident_proven_0",
            CODE_ROM_OFFSET + 0x1000,
            CODE_ROM_OFFSET + 0x1010,
            PAYLOAD_VA,
            PAYLOAD_VA + 0x10,
            false,
        );
        let conflict_before = conflict_facts.proven_bank_images();
        assert!(matches!(
            admit_boot_capture_receipt_reconciled(&kseg1_rom, &mut conflict_facts, &kseg1_receipt),
            Err(BootCaptureError::OverlapsProvenBank { existing_bank, .. })
                if existing_bank == "resident_proven_0"
        ));
        assert_eq!(conflict_facts.proven_bank_images(), conflict_before);

        // 2c. Against a non-swappable KSEG0 proven bank with identical bytes:
        //     read-only physical alias succeeds without forcing guarded catalog.
        let mut exact_facts = FactDb::new();
        insert_proven_rom_bank(
            &mut exact_facts,
            "resident_exact_0",
            CODE_ROM_OFFSET,
            CODE_ROM_OFFSET + 0x10,
            PAYLOAD_VA,
            PAYLOAD_VA + 0x10,
            false,
        );
        let exact_adm = admit_boot_capture_receipt_reconciled(
            &kseg1_rom,
            &mut exact_facts,
            &kseg1_receipt,
        )
        .unwrap();
        assert!(!exact_adm.requires_guarded_catalog);

        // 3. Protected jump table inside an unreconciled swappable overlay:
        //    code at [0x8020_0000, 0x8020_0034) dispatches through a 2-entry
        //    jump table at [0x8020_0040, 0x8020_0048). Overlapping swappable
        //    `recovered_overlay_0` [0x8020_0040, 0x8020_0050) has different bytes.
        //    Reconciliation must NOT slice away the jump table and must promote
        //    `requires_guarded_catalog = true`.
        let jt_payload: Vec<u32> = vec![
            // 0x00: sltiu $t0, $a0, 2
            0x2c88_0002,
            // 0x04: beq $t0, $zero, 0x30 (offset +10 words from 0x08 -> 0x30)
            0x1100_000a,
            // 0x08: sll $t0, $a0, 2
            0x0004_4080,
            // 0x0c: lui $t1, 0x8020
            0x3c09_8020,
            // 0x10: addiu $t1, $t1, 0x0040
            0x2529_0040,
            // 0x14: addu $t1, $t1, $t0
            0x0128_4821,
            // 0x18: lw $t1, 0($t1)
            0x8d29_0000,
            // 0x1c: jr $t1
            0x0120_0008,
            // 0x20: nop
            0x0000_0000,
            // 0x24: arm 0 -> return 1
            0x2402_0001,
            0x03e0_0008,
            0x0000_0000,
            // 0x30: arm 1 / default -> return 2
            0x2402_0002,
            0x03e0_0008,
            0x0000_0000,
            0x0000_0000,
            // 0x40: jump table [arm 0 = 0x8020_0024, arm 1 = 0x8020_0030]
            PAYLOAD_VA + 0x24,
            PAYLOAD_VA + 0x30,
            0x0000_0000,
            0x0000_0000,
        ];
        let jt_rom = synthetic_pi_dma_rom(&jt_payload, PAYLOAD_VA, &[]);
        let jt_receipt = run_deterministic_boot_capture(
            &jt_rom,
            BootCaptureConfigV1::stop_at_first_launch(10_000),
        )
        .unwrap();
        assert_eq!(jt_receipt.banks[0].va_start, PAYLOAD_VA);
        assert_eq!(jt_receipt.banks[0].va_end, PAYLOAD_VA + 0x50);

        let mut jt_facts = FactDb::new();
        insert_proven_rom_bank(
            &mut jt_facts,
            "recovered_overlay_jt",
            CODE_ROM_OFFSET + 0x1000,
            CODE_ROM_OFFSET + 0x1010,
            PAYLOAD_VA + 0x40,
            PAYLOAD_VA + 0x50,
            true,
        );
        let jt_adm =
            admit_boot_capture_receipt_reconciled(&jt_rom, &mut jt_facts, &jt_receipt).unwrap();
        assert!(
            jt_adm.requires_guarded_catalog,
            "jump table overlapping unreconciled swappable overlay must promote guarded catalog"
        );
        assert_eq!(jt_adm.admitted_banks.len(), 1);
        assert_eq!(jt_adm.admitted_banks[0].bank.va_start, PAYLOAD_VA);
        assert_eq!(jt_adm.admitted_banks[0].bank.va_end, PAYLOAD_VA + 0x50);

        // Negative control: same jump table overlapping a NON-swappable proven
        // bank with mismatched bytes must fail closed with OverlapsProvenBank.
        let mut jt_non_swappable = FactDb::new();
        insert_proven_rom_bank(
            &mut jt_non_swappable,
            "resident_jt",
            CODE_ROM_OFFSET + 0x1000,
            CODE_ROM_OFFSET + 0x1010,
            PAYLOAD_VA + 0x40,
            PAYLOAD_VA + 0x50,
            false,
        );
        assert!(matches!(
            admit_boot_capture_receipt_reconciled(&jt_rom, &mut jt_non_swappable, &jt_receipt),
            Err(BootCaptureError::OverlapsProvenBank { existing_bank, .. })
                if existing_bank == "resident_jt"
        ));

        // 4. Split-table regression (Astra R1 blocker): exact swappable overlay
        //    at [0x30, 0x40) sits between the dispatcher [0x00, 0x30) and the
        //    competing jump table at [0x40, 0x50). Subtracting [0x30, 0x40)
        //    would leave [0x40, 0x50) as a rootless segment and silently drop
        //    the competing jump table from SHA-256 and invalidation coverage.
        //    4a. When the intervening exact bank is swappable, preserve the
        //        full contiguous guarded span [0x00, 0x50) without manufacturing
        //        fake executable roots for the jump table.
        let mut jt_split_swappable = FactDb::new();
        insert_proven_rom_bank(
            &mut jt_split_swappable,
            "recovered_overlay_exact_mid",
            CODE_ROM_OFFSET + 0x30,
            CODE_ROM_OFFSET + 0x40,
            PAYLOAD_VA + 0x30,
            PAYLOAD_VA + 0x40,
            true,
        );
        insert_proven_rom_bank(
            &mut jt_split_swappable,
            "recovered_overlay_compete_jt",
            CODE_ROM_OFFSET + 0x1000,
            CODE_ROM_OFFSET + 0x1010,
            PAYLOAD_VA + 0x40,
            PAYLOAD_VA + 0x50,
            true,
        );
        let split_adm = admit_boot_capture_receipt_reconciled(
            &jt_rom,
            &mut jt_split_swappable,
            &jt_receipt,
        )
        .unwrap();
        assert!(split_adm.requires_guarded_catalog);
        assert!(
            split_adm.reconciled_proven_banks.is_empty(),
            "bridged exact swappable overlay must not be reported as subtracted/reconciled"
        );
        assert_eq!(split_adm.admitted_banks.len(), 1);
        let split_bank = &split_adm.admitted_banks[0].bank;
        assert_eq!(split_bank.va_start, PAYLOAD_VA);
        assert_eq!(split_bank.va_end, PAYLOAD_VA + 0x50);
        assert_eq!(split_bank.bytes_sha256, jt_receipt.banks[0].bytes_sha256);
        assert!(
            split_bank
                .seed_roots
                .iter()
                .all(|&r| r < PAYLOAD_VA + 0x40),
            "must not manufacture fake executable roots inside jump-table data"
        );

        //    4b. When the intervening exact bank at [0x30, 0x40) is NON-swappable,
        //        bridging across a non-swappable resident bank is unsound, so
        //        admission must fail closed with OverlapsProvenBank without
        //        mutating FactDb.
        let mut jt_split_resident = FactDb::new();
        insert_proven_rom_bank(
            &mut jt_split_resident,
            "resident_exact_mid",
            CODE_ROM_OFFSET + 0x30,
            CODE_ROM_OFFSET + 0x40,
            PAYLOAD_VA + 0x30,
            PAYLOAD_VA + 0x40,
            false,
        );
        insert_proven_rom_bank(
            &mut jt_split_resident,
            "recovered_overlay_compete_jt",
            CODE_ROM_OFFSET + 0x1000,
            CODE_ROM_OFFSET + 0x1010,
            PAYLOAD_VA + 0x40,
            PAYLOAD_VA + 0x50,
            true,
        );
        let split_before = jt_split_resident.proven_bank_images();
        assert!(matches!(
            admit_boot_capture_receipt_reconciled(
                &jt_rom,
                &mut jt_split_resident,
                &jt_receipt,
            ),
            Err(BootCaptureError::OverlapsProvenBank { existing_bank, .. })
                if existing_bank == "resident_exact_mid"
        ));
        assert_eq!(jt_split_resident.proven_bank_images(), split_before);

        //    4c. When a single swappable exact overlay covers [0x30, 0x50)
        //        (both arm 1 and the jump table), subtracting it would strip
        //        the jump table from the emitted dispatcher [0x00, 0x30);
        //        reconciliation must bridge across the swappable overlay and
        //        keep [0x00, 0x50) guarded.
        let mut jt_exact_swappable_tail = FactDb::new();
        insert_proven_rom_bank(
            &mut jt_exact_swappable_tail,
            "recovered_overlay_exact_tail",
            CODE_ROM_OFFSET + 0x30,
            CODE_ROM_OFFSET + 0x50,
            PAYLOAD_VA + 0x30,
            PAYLOAD_VA + 0x50,
            true,
        );
        let tail_adm = admit_boot_capture_receipt_reconciled(
            &jt_rom,
            &mut jt_exact_swappable_tail,
            &jt_receipt,
        )
        .unwrap();
        assert!(tail_adm.requires_guarded_catalog);
        assert_eq!(tail_adm.admitted_banks.len(), 1);
        assert_eq!(tail_adm.admitted_banks[0].bank.va_start, PAYLOAD_VA);
        assert_eq!(tail_adm.admitted_banks[0].bank.va_end, PAYLOAD_VA + 0x50);
    }
}

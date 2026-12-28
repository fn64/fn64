//! Code-only fill-independence contrast, non-code `.bss`/data trimming, and
//! structured contrast-diff diagnostics (`boot-capture-contrast-diff.v1`).
//!
//! When a contrast rerun under a different unestablished fill produces
//! byte-identical banks, `require_fill_independence` takes the fast path with
//! zero overhead. When raw bytes differ between the canonical run and a
//! contrast run (for example, a scheduler telemetry ring buffer or SRAM save
//! scratch buffer inside `.bss` within a captured span), this module proves
//! that:
//! 1. Bank set, geometry, generations, `seed_roots`, `executed_vas`, and
//!    `superseded_banks` are 100% identical across both runs;
//! 2. Value-set-closed CFGs and indirect/jump-table resolutions are 100%
//!    identical on both images (`reconcile::analyze_captured_bank`);
//! 3. Every differing aligned word is strictly non-code, non-CFG,
//!    non-jump-table/memory-source data that was guest-written in BOTH runs;
//! 4. All fill-dependent non-code words are trimmed or split out of the
//!    published banks BEFORE computing `bytes_sha256`, while keeping 100% of
//!    protected code and jump-table/indirect-resolution words intact and
//!    preserving deterministic re-derivation (`DeterministicBootCaptureV1`).
//!
//! Any bank-set, geometry, root, executed-VA, CFG, jump-table, or code-word
//! divergence emits a concise single-line `boot-capture-contrast-diff.v1` JSON
//! record to stderr and fails closed.

use super::generations::captured_bank_name;
use super::reconcile::{
    analyze_captured_bank, collect_incoming_cfg_entries, collect_segment_roots,
    subtract_intervals, CapturedBankCodeAnalysis,
};
use super::{
    sha256_hex, validate_captured_banks, validate_superseded_bank_count, BootCaptureBankV1,
    BootCaptureError, IsolatedRun, Unestablished,
};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

const CONTRAST_DIFF_SCHEMA_V1: &str = "boot-capture-contrast-diff.v1";
const MAX_DIAGNOSTIC_RANGES: usize = 32;

#[derive(Serialize)]
struct BootCaptureContrastDiffV1 {
    schema: &'static str,
    vary_cold_sp: bool,
    vary_save: bool,
    vary_modeled_dpc: bool,
    vary_modeled_sp_readback: bool,
    reason: String,
    canonical_superseded: u32,
    contrast_superseded: u32,
    canonical_bank_count: usize,
    contrast_bank_count: usize,
    bank_diffs: Vec<ContrastBankDiffV1>,
}

#[derive(Serialize)]
struct ContrastBankDiffV1 {
    bank: String,
    kind: &'static str,
    va_start: u32,
    va_end: u32,
    physical_start: u32,
    generation: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    contrast_va_start: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    contrast_va_end: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    contrast_physical_start: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    contrast_generation: Option<u32>,
    diff_word_count: usize,
    code_diff_word_count: usize,
    guest_written_data_diff_word_count: usize,
    unwritten_data_diff_word_count: usize,
    code_diff_pa_ranges: Vec<String>,
    data_diff_pa_ranges: Vec<String>,
}

fn emit_contrast_diff_diagnostic(diag: &BootCaptureContrastDiffV1) {
    if let Ok(line) = serde_json::to_string(diag) {
        eprintln!("{line}");
    }
}

pub(super) fn emit_contrast_run_error_diagnostic(
    canonical: &IsolatedRun,
    vary: Unestablished,
    error: &BootCaptureError,
) {
    let diag = BootCaptureContrastDiffV1 {
        schema: CONTRAST_DIFF_SCHEMA_V1,
        vary_cold_sp: vary.cold_sp,
        vary_save: vary.save,
        vary_modeled_dpc: vary.modeled_dpc,
        vary_modeled_sp_readback: vary.modeled_sp_readback,
        reason: format!("contrast run failed: {error}"),
        canonical_superseded: canonical.snapshot.superseded_banks,
        contrast_superseded: 0,
        canonical_bank_count: canonical.snapshot.banks.len(),
        contrast_bank_count: 0,
        bank_diffs: Vec::new(),
    };
    emit_contrast_diff_diagnostic(&diag);
}

fn format_coalesced_pa_ranges(pas: &BTreeSet<u32>) -> Vec<String> {
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    for &pa in pas {
        match ranges.last_mut() {
            Some((_, end)) if *end == pa => {
                *end = pa.saturating_add(4);
            }
            _ => ranges.push((pa, pa.saturating_add(4))),
        }
    }
    let total = ranges.len();
    let mut out: Vec<String> = ranges
        .into_iter()
        .take(MAX_DIAGNOSTIC_RANGES)
        .map(|(start, end)| format!("0x{start:08x}..0x{end:08x}"))
        .collect();
    if total > MAX_DIAGNOSTIC_RANGES {
        out.push(format!("... (+{} more ranges)", total - MAX_DIAGNOSTIC_RANGES));
    }
    out
}

fn coalesced_va_intervals(vas: &BTreeSet<u32>) -> Vec<(u32, u32)> {
    let mut intervals: Vec<(u32, u32)> = Vec::new();
    for &va in vas {
        match intervals.last_mut() {
            Some((_, end)) if *end == va => {
                *end = va.saturating_add(4);
            }
            _ => intervals.push((va, va.saturating_add(4))),
        }
    }
    intervals
}

fn bank_geometry_matches(a: &BootCaptureBankV1, b: &BootCaptureBankV1) -> bool {
    a.bank == b.bank
        && a.va_start == b.va_start
        && a.va_end == b.va_end
        && a.physical_start == b.physical_start
        && a.generation == b.generation
        && a.bytes.len() == b.bytes.len()
}

fn cfgs_and_indirects_equal(a: &CapturedBankCodeAnalysis, b: &CapturedBankCodeAnalysis) -> bool {
    a.cfg.word_class == b.cfg.word_class
        && a.cfg.blocks == b.cfg.blocks
        && a.cfg.direct_calls == b.cfg.direct_calls
        && a.cfg.tail_transfers == b.cfg.tail_transfers
        && a.cfg.proven_roots == b.cfg.proven_roots
        && a.indirect == b.indirect
}

fn build_structural_diff_entries(
    canonical: &IsolatedRun,
    contrast: &IsolatedRun,
) -> Vec<ContrastBankDiffV1> {
    let canon_by_name: BTreeMap<&str, &BootCaptureBankV1> = canonical
        .snapshot
        .banks
        .iter()
        .map(|b| (b.bank.as_str(), b))
        .collect();
    let contrast_by_name: BTreeMap<&str, &BootCaptureBankV1> = contrast
        .snapshot
        .banks
        .iter()
        .map(|b| (b.bank.as_str(), b))
        .collect();
    let all_names: BTreeSet<&str> = canon_by_name
        .keys()
        .chain(contrast_by_name.keys())
        .copied()
        .collect();
    let mut diffs = Vec::new();
    for name in all_names {
        match (canon_by_name.get(name), contrast_by_name.get(name)) {
            (Some(c), None) => diffs.push(ContrastBankDiffV1 {
                bank: c.bank.clone(),
                kind: "only_in_canonical",
                va_start: c.va_start,
                va_end: c.va_end,
                physical_start: c.physical_start,
                generation: c.generation,
                contrast_va_start: None,
                contrast_va_end: None,
                contrast_physical_start: None,
                contrast_generation: None,
                diff_word_count: 0,
                code_diff_word_count: 0,
                guest_written_data_diff_word_count: 0,
                unwritten_data_diff_word_count: 0,
                code_diff_pa_ranges: Vec::new(),
                data_diff_pa_ranges: Vec::new(),
            }),
            (None, Some(k)) => diffs.push(ContrastBankDiffV1 {
                bank: k.bank.clone(),
                kind: "only_in_contrast",
                va_start: 0,
                va_end: 0,
                physical_start: 0,
                generation: 0,
                contrast_va_start: Some(k.va_start),
                contrast_va_end: Some(k.va_end),
                contrast_physical_start: Some(k.physical_start),
                contrast_generation: Some(k.generation),
                diff_word_count: 0,
                code_diff_word_count: 0,
                guest_written_data_diff_word_count: 0,
                unwritten_data_diff_word_count: 0,
                code_diff_pa_ranges: Vec::new(),
                data_diff_pa_ranges: Vec::new(),
            }),
            (Some(c), Some(k)) => {
                let kind = if !bank_geometry_matches(c, k) {
                    Some("geometry_mismatch")
                } else if c.seed_roots != k.seed_roots {
                    Some("roots_mismatch")
                } else if canonical.executed_vas_by_bank.get(&c.bank)
                    != contrast.executed_vas_by_bank.get(&k.bank)
                {
                    Some("executed_vas_mismatch")
                } else {
                    None
                };
                if let Some(kind) = kind {
                    diffs.push(ContrastBankDiffV1 {
                        bank: c.bank.clone(),
                        kind,
                        va_start: c.va_start,
                        va_end: c.va_end,
                        physical_start: c.physical_start,
                        generation: c.generation,
                        contrast_va_start: Some(k.va_start),
                        contrast_va_end: Some(k.va_end),
                        contrast_physical_start: Some(k.physical_start),
                        contrast_generation: Some(k.generation),
                        diff_word_count: 0,
                        code_diff_word_count: 0,
                        guest_written_data_diff_word_count: 0,
                        unwritten_data_diff_word_count: 0,
                        code_diff_pa_ranges: Vec::new(),
                        data_diff_pa_ranges: Vec::new(),
                    });
                }
            }
            (None, None) => unreachable!(),
        }
    }
    diffs
}

/// Compare one contrast run against the untrimmed `canonical` run.
///
/// Fast path: if all banks and `superseded_banks` are byte-identical, returns
/// `Ok(())` immediately without running CFG analysis.
///
/// Slow path: requires identical bank set, geometry, generations, `seed_roots`,
/// `executed_vas_by_bank`, and `superseded_banks`, then proves via
/// `reconcile::analyze_captured_bank` (`build_cfg_value_set_closed`) that every
/// differing word is non-code, non-CFG, non-jump-table/memory-source data that
/// was guest-written in BOTH runs, with 100% identical value-set-closed CFGs
/// and indirect resolutions. Accumulates differing word VAs per bank into
/// `accumulated_diffs` for post-loop trimming.
pub(super) fn verify_contrast_and_collect_diffs(
    canonical: &IsolatedRun,
    contrast: &IsolatedRun,
    vary: Unestablished,
    accumulated_diffs: &mut BTreeMap<String, BTreeSet<u32>>,
    first_diff_vary: &mut BTreeMap<String, Unestablished>,
) -> Result<(), BootCaptureError> {
    // Fast path: raw byte-identical banks, identical superseded count, AND
    // identical per-bank executed VAs (so a save/fill-dependent branch inside
    // an identical bank cannot bypass contrast verification).
    if contrast.snapshot.banks == canonical.snapshot.banks
        && contrast.snapshot.superseded_banks == canonical.snapshot.superseded_banks
        && contrast.executed_vas_by_bank == canonical.executed_vas_by_bank
    {
        return Ok(());
    }

    // Structural invariant check: bank set, geometry, generations, roots,
    // executed VAs, and superseded count must match identically.
    let structure_matches = contrast.snapshot.superseded_banks
        == canonical.snapshot.superseded_banks
        && contrast.snapshot.banks.len() == canonical.snapshot.banks.len()
        && canonical
            .snapshot
            .banks
            .iter()
            .zip(&contrast.snapshot.banks)
            .all(|(c, k)| bank_geometry_matches(c, k) && c.seed_roots == k.seed_roots)
        && contrast.executed_vas_by_bank == canonical.executed_vas_by_bank;

    if !structure_matches {
        let bank_diffs = build_structural_diff_entries(canonical, contrast);
        let reason = if contrast.snapshot.superseded_banks != canonical.snapshot.superseded_banks {
            format!(
                "superseded_banks differed ({} vs {})",
                canonical.snapshot.superseded_banks, contrast.snapshot.superseded_banks
            )
        } else if contrast.snapshot.banks.len() != canonical.snapshot.banks.len() {
            format!(
                "captured bank count differed ({} vs {})",
                canonical.snapshot.banks.len(),
                contrast.snapshot.banks.len()
            )
        } else if contrast.executed_vas_by_bank != canonical.executed_vas_by_bank {
            "executed_vas differed across contrast runs".to_owned()
        } else {
            "bank geometry or seed_roots differed across contrast runs".to_owned()
        };
        emit_contrast_diff_diagnostic(&BootCaptureContrastDiffV1 {
            schema: CONTRAST_DIFF_SCHEMA_V1,
            vary_cold_sp: vary.cold_sp,
            vary_save: vary.save,
            vary_modeled_dpc: vary.modeled_dpc,
            vary_modeled_sp_readback: vary.modeled_sp_readback,
            reason: reason.clone(),
            canonical_superseded: canonical.snapshot.superseded_banks,
            contrast_superseded: contrast.snapshot.superseded_banks,
            canonical_bank_count: canonical.snapshot.banks.len(),
            contrast_bank_count: contrast.snapshot.banks.len(),
            bank_diffs,
        });
        return Err(vary.refusal(format!("the contrast run captured different banks ({reason})")));
    }

    let empty_vas = BTreeSet::new();
    let mut bank_diffs_for_diag = Vec::new();
    let mut run_diffs: Vec<(String, BTreeSet<u32>)> = Vec::new();
    let mut refusal_reason: Option<String> = None;

    for (canon_bank, contrast_bank) in canonical
        .snapshot
        .banks
        .iter()
        .zip(&contrast.snapshot.banks)
    {
        if canon_bank.bytes == contrast_bank.bytes {
            continue;
        }
        let mut diff_vas = BTreeSet::new();
        for (word_idx, (c_word, k_word)) in canon_bank
            .bytes
            .chunks_exact(4)
            .zip(contrast_bank.bytes.chunks_exact(4))
            .enumerate()
        {
            if c_word != k_word {
                diff_vas.insert(canon_bank.va_start + (word_idx as u32) * 4);
            }
        }
        let bank_exec = canonical
            .executed_vas_by_bank
            .get(&canon_bank.bank)
            .unwrap_or(&empty_vas);
        let canon_analysis = analyze_captured_bank(canon_bank, bank_exec);
        let contrast_analysis = analyze_captured_bank(contrast_bank, bank_exec);
        let cfg_equal = cfgs_and_indirects_equal(&canon_analysis, &contrast_analysis);

        let mut code_diff_pas = BTreeSet::new();
        let mut data_diff_pas = BTreeSet::new();
        let mut guest_written_data_count = 0usize;
        let mut unwritten_data_count = 0usize;

        for &va in &diff_vas {
            let pa = canon_bank.physical_start + (va - canon_bank.va_start);
            let is_protected = canon_analysis.protected_words.contains(&va)
                || contrast_analysis.protected_words.contains(&va);
            if is_protected {
                code_diff_pas.insert(pa);
            } else {
                data_diff_pas.insert(pa);
                let word_index = (pa >> 2) as usize;
                if canonical.guest_written.get(word_index)
                    && contrast.guest_written.get(word_index)
                {
                    guest_written_data_count += 1;
                } else {
                    unwritten_data_count += 1;
                }
            }
        }

        let bank_ok = cfg_equal && code_diff_pas.is_empty() && unwritten_data_count == 0;
        let kind = if !cfg_equal {
            "cfg_mismatch"
        } else if !code_diff_pas.is_empty() || unwritten_data_count != 0 {
            "word_diff"
        } else {
            "trim_candidate"
        };
        bank_diffs_for_diag.push(ContrastBankDiffV1 {
            bank: canon_bank.bank.clone(),
            kind,
            va_start: canon_bank.va_start,
            va_end: canon_bank.va_end,
            physical_start: canon_bank.physical_start,
            generation: canon_bank.generation,
            contrast_va_start: Some(contrast_bank.va_start),
            contrast_va_end: Some(contrast_bank.va_end),
            contrast_physical_start: Some(contrast_bank.physical_start),
            contrast_generation: Some(contrast_bank.generation),
            diff_word_count: diff_vas.len(),
            code_diff_word_count: code_diff_pas.len(),
            guest_written_data_diff_word_count: guest_written_data_count,
            unwritten_data_diff_word_count: unwritten_data_count,
            code_diff_pa_ranges: format_coalesced_pa_ranges(&code_diff_pas),
            data_diff_pa_ranges: format_coalesced_pa_ranges(&data_diff_pas),
        });

        if !bank_ok {
            if refusal_reason.is_none() {
                refusal_reason = Some(if !cfg_equal {
                    format!(
                        "bank {:?} value-set-closed CFG or indirect resolutions differed across contrast runs",
                        canon_bank.bank
                    )
                } else if !code_diff_pas.is_empty() {
                    format!(
                        "bank {:?} has {} fill-dependent code/jump-table word(s)",
                        canon_bank.bank,
                        code_diff_pas.len()
                    )
                } else {
                    format!(
                        "bank {:?} has {} fill-dependent word(s) not guest-written in both runs",
                        canon_bank.bank, unwritten_data_count
                    )
                });
            }
        } else {
            run_diffs.push((canon_bank.bank.clone(), diff_vas));
        }
    }

    if let Some(reason) = refusal_reason {
        emit_contrast_diff_diagnostic(&BootCaptureContrastDiffV1 {
            schema: CONTRAST_DIFF_SCHEMA_V1,
            vary_cold_sp: vary.cold_sp,
            vary_save: vary.save,
            vary_modeled_dpc: vary.modeled_dpc,
            vary_modeled_sp_readback: vary.modeled_sp_readback,
            reason: reason.clone(),
            canonical_superseded: canonical.snapshot.superseded_banks,
            contrast_superseded: contrast.snapshot.superseded_banks,
            canonical_bank_count: canonical.snapshot.banks.len(),
            contrast_bank_count: contrast.snapshot.banks.len(),
            bank_diffs: bank_diffs_for_diag,
        });
        return Err(vary.refusal(format!("the contrast run captured different banks ({reason})")));
    }

    for (bank_name, diff_vas) in run_diffs {
        first_diff_vary.entry(bank_name.clone()).or_insert(vary);
        accumulated_diffs
            .entry(bank_name)
            .or_default()
            .extend(diff_vas);
    }
    Ok(())
}

/// Trim or split out all accumulated contrast-differing non-code `.bss`/data
/// words from `canonical.snapshot.banks` before publication and `bytes_sha256`
/// sealing. Returns `Ok(true)` if any bank was trimmed/split, `Ok(false)` when
/// `diff_vas_by_bank` is empty (fast path).
pub(super) fn trim_contrast_dependent_data(
    canonical: &mut IsolatedRun,
    diff_vas_by_bank: &BTreeMap<String, BTreeSet<u32>>,
    first_diff_vary: &BTreeMap<String, Unestablished>,
) -> Result<bool, BootCaptureError> {
    if diff_vas_by_bank.is_empty() {
        return Ok(false);
    }

    let empty_vas = BTreeSet::new();
    let mut new_banks: Vec<BootCaptureBankV1> = Vec::with_capacity(canonical.snapshot.banks.len());
    let mut new_executed_vas_by_bank: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
    let mut seen_names: BTreeSet<String> = BTreeSet::new();
    let fallback_vary = first_diff_vary
        .values()
        .next()
        .copied()
        .unwrap_or_default();

    let fail_trim = |canonical: &IsolatedRun,
                     bank: &BootCaptureBankV1,
                     diff_vas: &BTreeSet<u32>,
                     vary: Unestablished,
                     detail: String|
     -> BootCaptureError {
        let data_pas: BTreeSet<u32> = diff_vas
            .iter()
            .map(|&va| bank.physical_start + (va - bank.va_start))
            .collect();
        emit_contrast_diff_diagnostic(&BootCaptureContrastDiffV1 {
            schema: CONTRAST_DIFF_SCHEMA_V1,
            vary_cold_sp: vary.cold_sp,
            vary_save: vary.save,
            vary_modeled_dpc: vary.modeled_dpc,
            vary_modeled_sp_readback: vary.modeled_sp_readback,
            reason: detail.clone(),
            canonical_superseded: canonical.snapshot.superseded_banks,
            contrast_superseded: canonical.snapshot.superseded_banks,
            canonical_bank_count: canonical.snapshot.banks.len(),
            contrast_bank_count: canonical.snapshot.banks.len(),
            bank_diffs: vec![ContrastBankDiffV1 {
                bank: bank.bank.clone(),
                kind: "trim_failed",
                va_start: bank.va_start,
                va_end: bank.va_end,
                physical_start: bank.physical_start,
                generation: bank.generation,
                contrast_va_start: Some(bank.va_start),
                contrast_va_end: Some(bank.va_end),
                contrast_physical_start: Some(bank.physical_start),
                contrast_generation: Some(bank.generation),
                diff_word_count: diff_vas.len(),
                code_diff_word_count: 0,
                guest_written_data_diff_word_count: diff_vas.len(),
                unwritten_data_diff_word_count: 0,
                code_diff_pa_ranges: Vec::new(),
                data_diff_pa_ranges: format_coalesced_pa_ranges(&data_pas),
            }],
        });
        vary.refusal(detail)
    };

    for bank in &canonical.snapshot.banks {
        let Some(diff_vas) = diff_vas_by_bank.get(&bank.bank) else {
            if !seen_names.insert(bank.bank.clone()) {
                return Err(fallback_vary.refusal(format!(
                    "trimmed contrast bank name collision on {:?}",
                    bank.bank
                )));
            }
            if let Some(vas) = canonical.executed_vas_by_bank.get(&bank.bank) {
                new_executed_vas_by_bank.insert(bank.bank.clone(), vas.clone());
            }
            new_banks.push(bank.clone());
            continue;
        };

        let vary = first_diff_vary
            .get(&bank.bank)
            .copied()
            .unwrap_or(fallback_vary);
        let bank_exec = canonical
            .executed_vas_by_bank
            .get(&bank.bank)
            .unwrap_or(&empty_vas);
        let analysis = analyze_captured_bank(bank, bank_exec);
        let intervals = coalesced_va_intervals(diff_vas);
        let segments = subtract_intervals(bank.va_start, bank.va_end, intervals);

        let mut emitted_for_bank: Vec<(BootCaptureBankV1, BTreeSet<u32>)> = Vec::new();
        for (seg_start, seg_end) in segments {
            let has_protected = analysis
                .protected_words
                .range(seg_start..seg_end)
                .next()
                .is_some();
            if !has_protected {
                continue;
            }
            let mut seg_roots_set: BTreeSet<u32> =
                collect_segment_roots(bank, &analysis, seg_start, seg_end)
                    .into_iter()
                    .collect();
            if seg_start != bank.va_start || seg_end != bank.va_end {
                collect_incoming_cfg_entries(&analysis.cfg, seg_start, seg_end, &mut seg_roots_set);
            }
            let seg_roots: Vec<u32> = seg_roots_set.into_iter().collect();
            if seg_roots.is_empty() {
                return Err(fail_trim(
                    canonical,
                    bank,
                    diff_vas,
                    vary,
                    format!(
                        "bank {:?} segment [0x{seg_start:08x}, 0x{seg_end:08x}) holds protected non-code words with no code roots",
                        bank.bank
                    ),
                ));
            }
            let seg_bank_name = if seg_start == bank.va_start {
                bank.bank.clone()
            } else {
                captured_bank_name(seg_start, bank.generation)
            };
            if !seen_names.insert(seg_bank_name.clone()) {
                return Err(fail_trim(
                    canonical,
                    bank,
                    diff_vas,
                    vary,
                    format!(
                        "trimming bank {:?} produced colliding bank name {:?}",
                        bank.bank, seg_bank_name
                    ),
                ));
            }
            let start_off = (seg_start - bank.va_start) as usize;
            let end_off = (seg_end - bank.va_start) as usize;
            let seg_bytes = bank.bytes[start_off..end_off].to_vec();
            let seg_sha256 = sha256_hex(&seg_bytes);
            let seg_phys_start = bank.physical_start + (seg_start - bank.va_start);
            let seg_exec: BTreeSet<u32> = bank_exec.range(seg_start..seg_end).copied().collect();
            emitted_for_bank.push((
                BootCaptureBankV1 {
                    bank: seg_bank_name,
                    va_start: seg_start,
                    va_end: seg_end,
                    physical_start: seg_phys_start,
                    bytes_sha256: seg_sha256,
                    bytes: seg_bytes,
                    seed_roots: seg_roots,
                    generation: bank.generation,
                },
                seg_exec,
            ));
        }

        if emitted_for_bank.is_empty() {
            return Err(fail_trim(
                canonical,
                bank,
                diff_vas,
                vary,
                format!(
                    "trimming fill-dependent data left zero code segments for bank {:?}",
                    bank.bank
                ),
            ));
        }

        // Verify 100% of protected words remain covered by the emitted segments.
        for &protected_va in &analysis.protected_words {
            let covered = emitted_for_bank
                .iter()
                .any(|(seg, _)| protected_va >= seg.va_start && protected_va < seg.va_end);
            if !covered {
                return Err(fail_trim(
                    canonical,
                    bank,
                    diff_vas,
                    vary,
                    format!(
                        "trimming bank {:?} dropped protected word 0x{protected_va:08x}",
                        bank.bank
                    ),
                ));
            }
        }

        // Verify no indirect site was separated from any of its in-bank
        // jump-table / memory-source words.
        for resolution in &analysis.indirect {
            let Some((site_seg, _)) = emitted_for_bank.iter().find(|(seg, _)| {
                resolution.site_pc >= seg.va_start && resolution.site_pc < seg.va_end
            }) else {
                return Err(fail_trim(
                    canonical,
                    bank,
                    diff_vas,
                    vary,
                    format!(
                        "trimming bank {:?} dropped indirect site 0x{:08x}",
                        bank.bank, resolution.site_pc
                    ),
                ));
            };
            for &src in &resolution.memory_sources {
                let aligned = src & !3;
                if aligned >= bank.va_start
                    && aligned < bank.va_end
                    && !(aligned >= site_seg.va_start && aligned < site_seg.va_end)
                {
                    return Err(fail_trim(
                        canonical,
                        bank,
                        diff_vas,
                        vary,
                        format!(
                            "trimming bank {:?} separated indirect site 0x{:08x} from memory source 0x{aligned:08x}",
                            bank.bank, resolution.site_pc
                        ),
                    ));
                }
            }
        }

        // Re-verify value-set-closed CFG and indirect resolutions on each
        // trimmed/split segment.
        let single_segment = emitted_for_bank.len() == 1;
        for (seg, seg_exec) in &emitted_for_bank {
            let seg_analysis = analyze_captured_bank(seg, seg_exec);
            if single_segment && !cfgs_and_indirects_equal(&analysis, &seg_analysis) {
                return Err(fail_trim(
                    canonical,
                    bank,
                    diff_vas,
                    vary,
                    format!(
                        "trimmed bank {:?} [0x{:08x}, 0x{:08x}) did not preserve exact value-set-closed CFG",
                        seg.bank, seg.va_start, seg.va_end
                    ),
                ));
            }
            for &code_va in analysis.code_words.range(seg.va_start..seg.va_end) {
                if !seg_analysis.code_words.contains(&code_va) {
                    return Err(fail_trim(
                        canonical,
                        bank,
                        diff_vas,
                        vary,
                        format!(
                            "trimmed segment {:?} lost code word 0x{code_va:08x}",
                            seg.bank
                        ),
                    ));
                }
            }
            for expected in analysis
                .indirect
                .iter()
                .filter(|res| res.site_pc >= seg.va_start && res.site_pc < seg.va_end)
            {
                if !seg_analysis.indirect.contains(expected) {
                    return Err(fail_trim(
                        canonical,
                        bank,
                        diff_vas,
                        vary,
                        format!(
                            "trimmed segment {:?} altered indirect resolution at 0x{:08x}",
                            seg.bank, expected.site_pc
                        ),
                    ));
                }
            }
        }

        for (seg, seg_exec) in emitted_for_bank {
            if !seg_exec.is_empty() {
                new_executed_vas_by_bank.insert(seg.bank.clone(), seg_exec);
            }
            new_banks.push(seg);
        }
    }

    new_banks.sort_by(|left, right| left.bank.cmp(&right.bank));
    validate_captured_banks(&new_banks).map_err(|error| {
        fallback_vary.refusal(format!("trimmed contrast banks failed validation: {error}"))
    })?;
    validate_superseded_bank_count(canonical.snapshot.superseded_banks, new_banks.len()).map_err(
        |error| {
            fallback_vary.refusal(format!(
                "trimmed contrast banks failed superseded count validation: {error}"
            ))
        },
    )?;

    canonical.snapshot.banks = new_banks;
    canonical.executed_vas_by_bank = new_executed_vas_by_bank;
    Ok(true)
}

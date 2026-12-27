//! Direct-mapped guarded candidate images added strictly after the proven
//! [`OverlayPlan`] is frozen.
//!
//! Candidates prove nothing: they are compiled as guarded native images whose
//! live words are verified by the runtime before every turn. Executed code
//! (reachable from the receipt's executed `seed_roots`) goes first under the
//! static word and image budget so large captures with cold or dead pages do
//! not inflate build time.

use super::{
    ambiguous, block_extent, code_images_of, code_runs_of, exclusion, extent, merged_extents,
    overlaps, pages, words, LostWords, OverlayExclusion, OverlayImage, OverlayPlan,
    MAX_IMAGE_PAGES, MAX_OVERLAY_WORDS, PAGE_BYTES,
};
use crate::commands::gate_rom_recompile::PhysicalBank;
use fn64_cpu_runtime::{decode, CodeOrigin, DirectMappedSpan, GuestPc, Instruction, ObservedPlanV1};
#[cfg(test)]
use fn64_cpu_runtime::{DEFAULT_OBSERVED_IMAGE_LIMIT, DEFAULT_OBSERVED_WORD_LIMIT};
use fn64_cpu_runtime_codegen::emit::branch_target;
use fn64_discover::boot_capture::BootCaptureReceiptV1;
use fn64_discover::NormalizedRom;
use serde::Serialize;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

/// Low memory written by IPL3/OS boot globals (`0x8000_0000..0x8000_0400`).
const BOOT_MEMORY_END_VA: u32 = 0x8000_0400;
const RA: u8 = 31;
const MAX_CLOSURE_FUNCTION_WORDS: usize = 4096;

/// Code a source claims will be live at a validated direct-mapped KSEG0 address.
/// Carrying [`DirectMappedSpan`] prevents TLB-mapped (`KUSEG`/`KSEG2`) or
/// KSEG1 spans from entering the direct-mapped candidate planner.
#[derive(Clone, Debug)]
pub(in super::super) struct CandidateImage {
    pub(super) origin: CodeOrigin,
    /// Name in receipts and in the bank id: `capture_<index>` or `observed_<va>[_v<sha8>]`.
    pub(super) bank: String,
    pub(super) span: DirectMappedSpan,
    pub(super) words: Vec<u32>,
    /// Entries the source saw executed, sorted and deduplicated.
    pub(super) roots: Vec<u32>,
    /// Measured dynamic instructions retired inside this candidate (`0` for unmeasured sources).
    pub(super) hot_instructions: u64,
    /// True for `PlayObserved`: bypasses heuristic `CODE_TRANSFER_SPACING` because
    /// execution is empirically proven.
    pub(super) empirically_executed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(in super::super) struct CandidateRules {
    pub(in super::super) words: usize,
    /// Every transfer into an image searches staged images, so cap image count.
    pub(in super::super) images: usize,
}

impl CandidateRules {
    /// Executed-code-first default budget cap for startup captures, calibrated
    /// before any multi-key sweep so dead pages never trigger build bloat.
    pub(in super::super) const CAPTURE: Self = Self {
        words: 32 * 1024,
        images: 64,
    };

    /// Hotness-ranked default budget cap for `PlayObserved` runtime-observed pages.
    #[cfg(test)]
    pub(in super::super) const OBSERVED: Self = Self {
        words: DEFAULT_OBSERVED_WORD_LIMIT,
        images: DEFAULT_OBSERVED_IMAGE_LIMIT,
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in super::super) enum CandidateExclusion {
    /// KUSEG/KSEG2 (`TlbMappedSpan`), KSEG1, outside RDRAM, or physical != va - 0x8000_0000.
    NotDirectMapped,
    /// Below `0x8000_0400` (exception vectors / IPL3 boot globals).
    BootMemory,
    /// Intersects the resident boot bank's virtual address range.
    OverBootImage,
    /// Referenced raw page blob was missing or failed SHA-256 verification.
    MissingBlob,
    /// No page of the candidate looks like executable code.
    NotCode,
    /// Covered by proven resident code or no native turn finishes inside it.
    NothingLeft,
    /// Overlaps the IPL3 RSP writeback region.
    Ipl3Writeback,
    /// Another kept image agrees with it on every shared byte.
    AmbiguousImage,
    WordLimit,
    ImageLimit,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(in super::super) struct LeftOut {
    pub(in super::super) origin: CodeOrigin,
    pub(super) bank: String,
    pub(super) va_start: u32,
    pub(super) va_end: u32,
    pub(super) reason: CandidateExclusion,
}

impl LeftOut {
    fn new(origin: CodeOrigin, bank: &str, extent: Range<u32>, reason: CandidateExclusion) -> Self {
        Self {
            origin,
            bank: bank.to_owned(),
            va_start: extent.start,
            va_end: extent.end,
            reason,
        }
    }
}

#[derive(Debug, Default)]
pub(in super::super) struct Unproven {
    pub(in super::super) images: Vec<OverlayImage>,
    pub(in super::super) left_out: Vec<LeftOut>,
    pub(in super::super) lost: LostWords,
    /// Words reached from executed roots that landed in pages refused by the
    /// code-page classifier.
    pub(in super::super) closure_in_refused_pages: usize,
    /// Executed roots whose function walk stopped early (undecodable word,
    /// end of bank, or walk bound); the root itself and its valid prefix still
    /// rank as Tier-A executed code.
    pub(in super::super) failed_root_walks: usize,
    /// Words accepted in Tier A (runs containing at least one executed-closure word).
    pub(in super::super) roots_first_words: usize,
}

/// Admit direct-mapped [`CandidateImage`]s from a validated boot-capture receipt.
/// Rules C1–C4 run in order; TLB-mapped (`TlbMappedSpan`) banks are excluded as
/// [`CandidateExclusion::NotDirectMapped`].
pub(in super::super) fn capture_candidates(
    receipt: &BootCaptureReceiptV1,
    boot: &PhysicalBank,
) -> (Vec<CandidateImage>, Vec<LeftOut>) {
    let mut admitted = Vec::new();
    let mut left_out = Vec::new();
    let boot_extent = boot.va_start..boot.va_end;

    for (index, bank) in receipt.banks.iter().enumerate() {
        let name = format!("capture_{index}");
        let byte_len = bank.va_end.saturating_sub(bank.va_start);
        // C1: validated KSEG0 direct-mapped span with physical_start == va_start - 0x8000_0000.
        let Ok(span) = DirectMappedSpan::from_backed(
            GuestPc::new(bank.va_start),
            bank.physical_start,
            byte_len,
        ) else {
            left_out.push(LeftOut::new(
                CodeOrigin::BootCapture,
                &name,
                bank.va_start..bank.va_end,
                CandidateExclusion::NotDirectMapped,
            ));
            continue;
        };
        if bank.bytes.len() != span.byte_len() as usize {
            left_out.push(LeftOut::new(
                CodeOrigin::BootCapture,
                &name,
                span.va_range(),
                CandidateExclusion::NotDirectMapped,
            ));
            continue;
        }
        // C2: never intersect the resident boot image's address range.
        if overlaps(&span.va_range(), &boot_extent) {
            left_out.push(LeftOut::new(
                CodeOrigin::BootCapture,
                &name,
                span.va_range(),
                CandidateExclusion::OverBootImage,
            ));
            continue;
        }
        // C3: clip start up to 0x8000_0400 so boot-global / vector memory is never staged.
        let clipped_start = span.va_start().get().max(BOOT_MEMORY_END_VA);
        if span.va_start().get() < BOOT_MEMORY_END_VA {
            let boot_clip_end = span.va_end().get().min(BOOT_MEMORY_END_VA);
            left_out.push(LeftOut::new(
                CodeOrigin::BootCapture,
                &name,
                span.va_start().get()..boot_clip_end,
                CandidateExclusion::BootMemory,
            ));
            if clipped_start >= span.va_end().get() {
                continue;
            }
        }
        let clip_bytes = (clipped_start - span.va_start().get()) as usize;
        let clipped_span =
            DirectMappedSpan::new(GuestPc::new(clipped_start), span.va_end().get() - clipped_start)
                .expect("clipped subspan of validated DirectMappedSpan remains valid");
        // C4: big-endian words + sorted, deduplicated executed roots within the clipped span.
        let words: Vec<u32> = bank.bytes[clip_bytes..]
            .chunks_exact(4)
            .map(|word| u32::from_be_bytes(word.try_into().unwrap()))
            .collect();
        let mut roots: Vec<u32> = bank
            .seed_roots
            .iter()
            .copied()
            .filter(|&root| {
                root >= clipped_span.va_start().get()
                    && root < clipped_span.va_end().get()
                    && (root - clipped_span.va_start().get()).is_multiple_of(4)
            })
            .collect();
        roots.sort_unstable();
        roots.dedup();

        admitted.push(CandidateImage {
            origin: CodeOrigin::BootCapture,
            bank: name,
            span: clipped_span,
            words,
            roots,
            hot_instructions: 0,
            empirically_executed: false,
        });
    }

    (admitted, left_out)
}

/// Admit direct-mapped [`CandidateImage`]s from a validated hotness-ranked
/// [`ObservedPlanV1`] and its integrity-verified page blobs.
///
/// Anti-Frankenstein rule:
/// - Single-version pages (`!multi_version`) merge contiguously up to
///   [`MAX_IMAGE_PAGES`] (16 pages / 64 KiB) when adjacent 4 KiB pages exist,
///   summing `hot_instructions`.
/// - Multi-version pages (`multi_version`, swappable overlay slots) NEVER merge
///   across adjacent pages: each `(va_start, page_sha256)` becomes its own
///   1-page guarded image.
pub(in super::super) fn observed_candidates(
    plan: &ObservedPlanV1,
    page_bytes: &BTreeMap<String, Vec<u8>>,
) -> (Vec<CandidateImage>, Vec<LeftOut>) {
    struct ValidObservedPage {
        va_start: u32,
        byte_len: u32,
        sha256: String,
        words: Vec<u32>,
        hot_instructions: u64,
        multi_version: bool,
    }

    let mut single_version = Vec::new();
    let mut multi_version = Vec::new();
    let mut left_out = Vec::new();

    for page in &plan.pages {
        let short_sha = &page.page_sha256[..page.page_sha256.len().min(8)];
        let raw_name = if page.multi_version {
            format!("observed_{:08x}_v{short_sha}", page.va_start)
        } else {
            format!("observed_{:08x}", page.va_start)
        };
        let Ok(span) =
            DirectMappedSpan::from_backed(GuestPc::new(page.va_start), page.pa_start, page.byte_len)
        else {
            left_out.push(LeftOut::new(
                CodeOrigin::PlayObserved,
                &raw_name,
                page.va_start..page.va_start.saturating_add(page.byte_len),
                CandidateExclusion::NotDirectMapped,
            ));
            continue;
        };
        let Some(bytes) = page_bytes
            .get(&page.page_sha256)
            .filter(|b| b.len() == page.byte_len as usize)
        else {
            left_out.push(LeftOut::new(
                CodeOrigin::PlayObserved,
                &raw_name,
                span.va_range(),
                CandidateExclusion::MissingBlob,
            ));
            continue;
        };

        // Clip anything below BOOT_MEMORY_END_VA (0x8000_0400).
        let clipped_start = span.va_start().get().max(BOOT_MEMORY_END_VA);
        if span.va_start().get() < BOOT_MEMORY_END_VA {
            let boot_clip_end = span.va_end().get().min(BOOT_MEMORY_END_VA);
            left_out.push(LeftOut::new(
                CodeOrigin::PlayObserved,
                &raw_name,
                span.va_start().get()..boot_clip_end,
                CandidateExclusion::BootMemory,
            ));
            if clipped_start >= span.va_end().get() {
                continue;
            }
        }
        let clip_bytes = (clipped_start - span.va_start().get()) as usize;
        let clipped_len = span.va_end().get() - clipped_start;
        let words: Vec<u32> = bytes[clip_bytes..]
            .chunks_exact(4)
            .map(|word| u32::from_be_bytes(word.try_into().unwrap()))
            .collect();
        let entry = ValidObservedPage {
            va_start: clipped_start,
            byte_len: clipped_len,
            sha256: page.page_sha256.clone(),
            words,
            hot_instructions: page.executed_instructions.max(1),
            multi_version: page.multi_version,
        };
        if entry.multi_version {
            multi_version.push(entry);
        } else {
            single_version.push(entry);
        }
    }

    let mut admitted = Vec::new();

    // Single-version pages: sort by VA and merge adjacent full 4 KiB pages up to MAX_IMAGE_PAGES.
    single_version.sort_by_key(|p| p.va_start);
    let mut current: Option<(u32, u32, Vec<u32>, u64, usize)> = None;
    for page in single_version {
        let can_merge = match &current {
            Some((_start, end, _words, _hot, pages_in_run)) => {
                *end == page.va_start
                    && page.byte_len == PAGE_BYTES
                    && *pages_in_run > 0
                    && *pages_in_run < MAX_IMAGE_PAGES
            }
            None => false,
        };
        if can_merge {
            let (_start, end, words, hot, pages_in_run) = current.as_mut().unwrap();
            *end += page.byte_len;
            words.extend_from_slice(&page.words);
            *hot = hot.saturating_add(page.hot_instructions);
            *pages_in_run += 1;
        } else {
            if let Some((start, end, words, hot, _)) = current.take() {
                let span = DirectMappedSpan::new(GuestPc::new(start), end - start)
                    .expect("merged observed single-version pages form valid DirectMappedSpan");
                admitted.push(CandidateImage {
                    origin: CodeOrigin::PlayObserved,
                    bank: format!("observed_{start:08x}"),
                    span,
                    words,
                    roots: Vec::new(),
                    hot_instructions: hot,
                    empirically_executed: true,
                });
            }
            let pages_in_run = usize::from(page.byte_len == PAGE_BYTES);
            current = Some((
                page.va_start,
                page.va_start + page.byte_len,
                page.words,
                page.hot_instructions,
                pages_in_run,
            ));
        }
    }
    if let Some((start, end, words, hot, _)) = current {
        let span = DirectMappedSpan::new(GuestPc::new(start), end - start)
            .expect("merged observed single-version pages form valid DirectMappedSpan");
        admitted.push(CandidateImage {
            origin: CodeOrigin::PlayObserved,
            bank: format!("observed_{start:08x}"),
            span,
            words,
            roots: Vec::new(),
            hot_instructions: hot,
            empirically_executed: true,
        });
    }

    // Multi-version pages: NEVER merge across adjacent pages.
    multi_version.sort_by(|a, b| {
        (Reverse(a.hot_instructions), a.va_start, &a.sha256).cmp(&(
            Reverse(b.hot_instructions),
            b.va_start,
            &b.sha256,
        ))
    });
    for page in multi_version {
        let short_sha = &page.sha256[..page.sha256.len().min(8)];
        let span = DirectMappedSpan::new(GuestPc::new(page.va_start), page.byte_len)
            .expect("validated multi-version observed page forms valid DirectMappedSpan");
        admitted.push(CandidateImage {
            origin: CodeOrigin::PlayObserved,
            bank: format!("observed_{:08x}_v{short_sha}", page.va_start),
            span,
            words: page.words,
            roots: Vec::new(),
            hot_instructions: page.hot_instructions,
            empirically_executed: true,
        });
    }

    (admitted, left_out)
}

impl OverlayPlan {
    /// Add unproven guarded candidates strictly after the proven plan is frozen.
    /// Proven resident blocks, gaps, called tally, proven images, exclusions,
    /// and proven lost words are never modified.
    pub(in super::super) fn add_candidates(
        &mut self,
        rom: &NormalizedRom,
        candidates: &[CandidateImage],
        initial_left_out: Vec<LeftOut>,
        rules: CandidateRules,
    ) -> Result<(), String> {
        #[cfg(debug_assertions)]
        let frozen_snapshot = (
            self.resident.clone(),
            self.gaps.clone(),
            self.called,
            self.images.clone(),
            self.excluded.clone(),
            self.lost,
        );

        self.unproven.left_out.extend(initial_left_out);
        let resident_code = merged_extents(&self.resident.blocks);
        // Bank 0 holds both proven resident blocks and resident gaps; cut
        // candidates around their union so no candidate ever collides with
        // bank 0 in BlockProgram virtual resolution.
        let mut occupied_resident: Vec<Range<u32>> = self
            .resident
            .blocks
            .iter()
            .map(block_extent)
            .chain(self.gaps.iter().map(|gap| block_extent(&gap.block)))
            .collect();
        occupied_resident.sort_by_key(|range| range.start);
        let mut cut_around: Vec<Range<u32>> = Vec::new();
        for range in occupied_resident {
            match cut_around.last_mut() {
                Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
                _ => cut_around.push(range),
            }
        }

        struct StagedCandidate {
            image: OverlayImage,
            hot_instructions: u64,
            tier_a: bool,
        }

        let mut tier_hot = Vec::new();
        let mut tier_a = Vec::new();
        let mut tier_b = Vec::new();

        for candidate in candidates {
            let start_va = candidate.span.va_start().get();
            let (closure, failed_walks) = if candidate.empirically_executed {
                (Vec::new(), 0)
            } else {
                executed_closure_words(start_va, &candidate.words, &candidate.roots)
            };
            self.unproven.failed_root_walks += failed_walks;
            let runs = if candidate.empirically_executed {
                vec![candidate.span.va_range()]
            } else {
                code_runs_of(start_va, &candidate.words)
            };
            if runs.is_empty() {
                self.unproven.closure_in_refused_pages +=
                    closure.iter().filter(|&&reached| reached).count();
                self.unproven.left_out.push(LeftOut::new(
                    candidate.origin,
                    &candidate.bank,
                    candidate.span.va_range(),
                    CandidateExclusion::NotCode,
                ));
                continue;
            }

            if !candidate.empirically_executed {
                // Track closure words outside admitted code-like pages.
                let mut in_code_runs = vec![false; candidate.words.len()];
                for run in &runs {
                    let from = (run.start - start_va) as usize / 4;
                    let to = (run.end - start_va) as usize / 4;
                    in_code_runs[from..to].fill(true);
                }
                self.unproven.closure_in_refused_pages += closure
                    .iter()
                    .zip(&in_code_runs)
                    .filter(|(&reached, &kept)| reached && !kept)
                    .count();
            }

            // Drop pages overlapping IPL3 RSP writeback page by page, splitting runs around them.
            let mut clean_runs = Vec::new();
            for run in runs {
                let mut current: Option<Range<u32>> = None;
                for page in pages(run) {
                    if exclusion(rom, &page) == Some(OverlayExclusion::Ipl3Writeback) {
                        if let Some(open) = current.take() {
                            clean_runs.push(open);
                        }
                        self.unproven.left_out.push(LeftOut::new(
                            candidate.origin,
                            &candidate.bank,
                            page,
                            CandidateExclusion::Ipl3Writeback,
                        ));
                    } else if let Some(open) = &mut current {
                        open.end = page.end;
                    } else {
                        current = Some(page);
                    }
                }
                if let Some(open) = current {
                    clean_runs.push(open);
                }
            }

            for run in clean_runs {
                let from = (run.start - start_va) as usize / 4;
                let to = (run.end - start_va) as usize / 4;
                let images = code_images_of(
                    rom,
                    &candidate.bank,
                    run.start,
                    &candidate.words[from..to],
                    &resident_code,
                    &cut_around,
                    candidate.origin,
                    &mut self.unproven.lost,
                );
                if images.is_empty() {
                    self.unproven.left_out.push(LeftOut::new(
                        candidate.origin,
                        &candidate.bank,
                        run,
                        CandidateExclusion::NothingLeft,
                    ));
                    continue;
                }
                for image in images {
                    if candidate.hot_instructions > 0 {
                        tier_hot.push(StagedCandidate {
                            image,
                            hot_instructions: candidate.hot_instructions,
                            tier_a: false,
                        });
                    } else {
                        let img_extent = extent(&image.bank);
                        let img_from = (img_extent.start - start_va) as usize / 4;
                        let img_to = (img_extent.end - start_va) as usize / 4;
                        let hits_closure = closure[img_from..img_to].iter().any(|&reached| reached);
                        let staged = StagedCandidate {
                            image,
                            hot_instructions: 0,
                            tier_a: hits_closure,
                        };
                        if hits_closure {
                            tier_a.push(staged);
                        } else {
                            tier_b.push(staged);
                        }
                    }
                }
            }
        }

        // Strict hotness-first order for measured PlayObserved candidates;
        // deterministic address order within unmeasured Tier A / Tier B.
        tier_hot.sort_by_key(|staged| {
            (
                Reverse(staged.hot_instructions),
                extent(&staged.image.bank).start,
                staged.image.bank.bank.clone(),
            )
        });
        let sort_key = |staged: &StagedCandidate| {
            (
                extent(&staged.image.bank).start,
                staged.image.bank.bank.clone(),
            )
        };
        tier_a.sort_by_key(sort_key);
        tier_b.sort_by_key(sort_key);

        let proven_words: usize = self.images.iter().map(|img| words(&img.bank)).sum();
        let mut total_unproven_words: usize =
            self.unproven.images.iter().map(|img| words(&img.bank)).sum();
        let mut batch_words: usize = 0;
        let mut batch_images: usize = 0;

        for staged in tier_hot.into_iter().chain(tier_a).chain(tier_b) {
            let img_words = words(&staged.image.bank);
            let img_extent = extent(&staged.image.bank);
            if self
                .all_images()
                .any(|kept| ambiguous(&kept.bank, &staged.image.bank))
            {
                self.unproven.left_out.push(LeftOut::new(
                    staged.image.origin,
                    &staged.image.bank.bank,
                    img_extent,
                    CandidateExclusion::AmbiguousImage,
                ));
                continue;
            }
            if batch_images >= rules.images {
                self.unproven.left_out.push(LeftOut::new(
                    staged.image.origin,
                    &staged.image.bank.bank,
                    img_extent,
                    CandidateExclusion::ImageLimit,
                ));
                continue;
            }
            if batch_words + img_words > rules.words
                || proven_words + total_unproven_words + img_words > MAX_OVERLAY_WORDS
            {
                self.unproven.left_out.push(LeftOut::new(
                    staged.image.origin,
                    &staged.image.bank.bank,
                    img_extent,
                    CandidateExclusion::WordLimit,
                ));
                continue;
            }
            batch_words += img_words;
            batch_images += 1;
            total_unproven_words += img_words;
            if staged.tier_a {
                self.unproven.roots_first_words += img_words;
            }
            self.unproven.images.push(staged.image);
        }

        #[cfg(debug_assertions)]
        {
            assert_eq!(self.resident, frozen_snapshot.0, "resident bank mutated");
            assert_eq!(self.gaps, frozen_snapshot.1, "resident gaps mutated");
            assert_eq!(self.called, frozen_snapshot.2, "called tally mutated");
            assert_eq!(self.images, frozen_snapshot.3, "proven images mutated");
            assert_eq!(self.excluded, frozen_snapshot.4, "proven exclusions mutated");
            assert_eq!(self.lost, frozen_snapshot.5, "proven lost words mutated");
        }

        Ok(())
    }
}

/// Deterministic function closure starting from `roots` (sorted internally, so
/// independent of input order), following direct calls, jumps, and branches
/// within `start_va..start_va + 4 * words.len()`.
///
/// Every in-range root is ALWAYS marked reached together with whatever valid
/// prefix was walked before any walk failure (e.g. a jump stub followed by
/// data or end of bank), so executed roots can never be demoted behind cold
/// pages under `WordLimit`. Returns `(reached, failed_root_walks)`.
fn executed_closure_words(start_va: u32, words: &[u32], roots: &[u32]) -> (Vec<bool>, usize) {
    let mut reached = vec![false; words.len()];
    if words.is_empty() || roots.is_empty() {
        return (reached, 0);
    }
    let instrs: Vec<Instruction> = words.iter().copied().map(decode).collect();
    let mut pending = BTreeSet::new();
    let mut direct_roots = BTreeSet::new();
    for &root in roots {
        if let Some(off) = root.checked_sub(start_va) {
            if off.is_multiple_of(4) {
                let idx = (off / 4) as usize;
                if idx < words.len() {
                    reached[idx] = true;
                    pending.insert(idx);
                    direct_roots.insert(idx);
                }
            }
        }
    }
    let mut seen = pending.clone();
    let mut failed_root_walks = 0usize;
    while let Some(entry) = pending.pop_first() {
        let (range, completed) = walk_function(&instrs, entry);
        if !completed && direct_roots.contains(&entry) {
            failed_root_walks += 1;
        }
        for at in range {
            reached[at] = true;
            let instr = &instrs[at];
            if matches!(instr, Instruction::J { .. }) || is_direct_call(instr) {
                if let Some(target) = branch_target(instr, start_va + at as u32 * 4) {
                    if let Some(off) = target.checked_sub(start_va) {
                        if off.is_multiple_of(4) {
                            let idx = (off / 4) as usize;
                            if idx < words.len() && seen.insert(idx) {
                                pending.insert(idx);
                            }
                        }
                    }
                }
            }
        }
    }
    (reached, failed_root_walks)
}

fn is_direct_call(instr: &Instruction) -> bool {
    use Instruction::*;
    matches!(
        instr,
        Jal { .. } | Bltzal { .. } | Bgezal { .. } | Bltzall { .. } | Bgezall { .. }
    )
}

/// Walk one function from `entry`. Returns `(walked_range, completed)`.
/// When a walk stops early (undecodable word, end of bank, or bound reached),
/// `completed` is `false` and `walked_range` preserves the valid prefix walked.
fn walk_function(instrs: &[Instruction], entry: usize) -> (Range<usize>, bool) {
    let mut max_target = entry;
    let mut at = entry;
    while at - entry < MAX_CLOSURE_FUNCTION_WORDS {
        let Some(instr) = instrs.get(at) else {
            return (entry..at, false);
        };
        if instr.is_unassigned_encoding() {
            return (entry..at, false);
        }
        if !instr.has_delay_slot() {
            at += 1;
            if matches!(instr, Instruction::Eret) && max_target < at {
                return (entry..at, true);
            }
            continue;
        }
        let Some(slot) = instrs.get(at + 1) else {
            return (entry..at, false);
        };
        if slot.is_unassigned_encoding() {
            return (entry..at, false);
        }
        let next = at + 2;
        let ends = match instr {
            Instruction::Jalr { .. } => false,
            call if is_direct_call(call) => false,
            Instruction::J { .. } => true,
            Instruction::Jr { rs } if *rs == RA => true,
            Instruction::Jr { .. } => {
                max_target = max_target.max(next);
                false
            }
            branch => {
                let Some(target) = branch_target(branch, at as u32 * 4).map(|t| t as usize / 4)
                else {
                    return (entry..at, false);
                };
                if target < instrs.len() {
                    max_target = max_target.max(target);
                }
                matches!(branch, Instruction::Beq { rs, rt, .. } if rs == rt)
            }
        };
        at = next;
        if ends && max_target < at {
            return (entry..at, true);
        }
    }
    (entry..at, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::gate_rom_recompile::overlay_banks::{self, OverlayPlanInput, PAGE_BYTES};
    use crate::commands::gate_rom_recompile::{plan_compile_units_split, render_shard_source, TextExtents};
    use fn64_cpu_runtime::TlbMappedSpan;
    use fn64_discover::block_pack::{MaterializedPackedBank, MaterializedPackedBlock};
    use fn64_discover::boot_capture::{BootCaptureBankV1, RspLaunchPolicyV1, BOOT_CAPTURE_RECEIPT_SCHEMA_V1};
    use sha2::{Digest, Sha256};

    const ENTRY: u32 = 0x8000_0400;
    const ADDIU_V0_1: u32 = 0x2402_0001;
    const ADDIU_V0_2: u32 = 0x2402_0002;
    const JR_RA: u32 = 0x03e0_0008;
    const UNDECODABLE: u32 = 0x4c00_0000;
    const PAGE_WORDS: usize = PAGE_BYTES as usize / 4;

    fn code_page(fill: u32) -> Vec<u32> {
        let mut page = vec![fill; PAGE_WORDS];
        for i in (0..PAGE_WORDS - 2).step_by(32) {
            page[i] = fill;
            page[i + 1] = JR_RA;
            page[i + 2] = 0;
        }
        page[PAGE_WORDS - 2] = JR_RA;
        page[PAGE_WORDS - 1] = 0;
        page
    }

    fn words_to_bytes(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_be_bytes()).collect()
    }

    fn make_rom() -> NormalizedRom {
        let mut bytes = vec![0u8; 0x4000];
        bytes[..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
        bytes[8..12].copy_from_slice(&ENTRY.to_be_bytes());
        for (i, w) in [ADDIU_V0_1, JR_RA, 0].iter().enumerate() {
            let at = 0x1000 + i * 4;
            bytes[at..at + 4].copy_from_slice(&w.to_be_bytes());
        }
        fn64_discover::normalize(&bytes).unwrap()
    }

    fn make_boot() -> PhysicalBank {
        PhysicalBank {
            bank: "boot".to_owned(),
            rom_start: 0x1000,
            rom_end: 0x2000,
            va_start: ENTRY,
            va_end: ENTRY + 0x1000,
        }
    }

    fn make_resident() -> MaterializedPackedBank {
        MaterializedPackedBank {
            bank: "boot".to_owned(),
            bank_id: 1,
            blocks: vec![MaterializedPackedBlock {
                start_va: ENTRY,
                words: vec![ADDIU_V0_1, JR_RA, 0],
            }],
        }
    }

    fn make_receipt(rom: &NormalizedRom, banks: Vec<BootCaptureBankV1>) -> BootCaptureReceiptV1 {
        BootCaptureReceiptV1 {
            schema: BOOT_CAPTURE_RECEIPT_SCHEMA_V1.to_owned(),
            normalized_rom_sha256: rom.sha256.clone(),
            instruction_budget: 20_000_000,
            retired_instructions: 1000,
            rsp_launch_policy: RspLaunchPolicyV1::StopAtFirstLaunch,
            rsp_modeled_tasks: 0,
            input_schedule: fn64_discover::boot_capture::BootInputScheduleV1::Neutral,
            vi_cadence: Default::default(),
            superseded_banks: 0,
            deterministic_runs: 2,
            banks,
        }
    }

    fn capture_bank(
        name: &str,
        va_start: u32,
        physical_start: u32,
        words: &[u32],
        seed_roots: Vec<u32>,
    ) -> BootCaptureBankV1 {
        let bytes = words_to_bytes(words);
        let sha = format!("{:x}", Sha256::digest(&bytes));
        BootCaptureBankV1 {
            bank: name.to_owned(),
            va_start,
            va_end: va_start + bytes.len() as u32,
            physical_start,
            bytes_sha256: sha,
            bytes,
            seed_roots,
            generation: 0,
        }
    }

    #[test]
    fn a_capture_adds_images_and_leaves_the_plan_as_it_was() {
        let rom = make_rom();
        let boot = make_boot();
        let resident = make_resident();
        let input = OverlayPlanInput {
            rom: &rom,
            physical: std::slice::from_ref(&boot),
            resident: &resident,
            materialized: std::slice::from_ref(&resident),
            text: &TextExtents::new(),
        };
        let baseline = overlay_banks::plan(&input).unwrap();
        let mut with_capture = overlay_banks::plan(&input).unwrap();
        let page = code_page(ADDIU_V0_2);
        let receipt = make_receipt(
            &rom,
            vec![capture_bank("cap0", 0x8010_0000, 0x0010_0000, &page, vec![0x8010_0000])],
        );
        let (cands, left) = capture_candidates(&receipt, &boot);
        with_capture
            .add_candidates(&rom, &cands, left, CandidateRules::CAPTURE)
            .unwrap();

        assert_eq!(with_capture.banks()[0], baseline.banks()[0]);
        assert_eq!(with_capture.gaps, baseline.gaps);
        assert_eq!(with_capture.images, baseline.images);
        assert_eq!(with_capture.excluded, baseline.excluded);
        assert_eq!(with_capture.lost, baseline.lost);
        assert_eq!(with_capture.unproven.images.len(), 1);
        assert_eq!(with_capture.unproven.images[0].origin, CodeOrigin::BootCapture);
    }

    #[test]
    fn a_bank_in_kuseg_or_with_another_backing_is_not_direct_mapped() {
        let rom = make_rom();
        let boot = make_boot();
        let page = code_page(ADDIU_V0_2);
        // Confirm KUSEG span is a valid TlbMappedSpan, rejected by direct-mapped capture_candidates.
        assert!(TlbMappedSpan::new(GuestPc::new(0x0040_0000), PAGE_BYTES).is_ok());
        let receipt = make_receipt(
            &rom,
            vec![
                capture_bank("kuseg", 0x0040_0000, 0x0010_0000, &page, vec![0x0040_0000]),
                capture_bank("kseg1", 0xa010_0000, 0x0010_0000, &page, vec![]),
                capture_bank("wrong_pa", 0x8010_0000, 0x0020_0000, &page, vec![]),
            ],
        );
        let (cands, left) = capture_candidates(&receipt, &boot);
        assert!(cands.is_empty());
        assert_eq!(left.len(), 3);
        assert!(left
            .iter()
            .all(|item| item.reason == CandidateExclusion::NotDirectMapped));
    }

    #[test]
    fn a_capture_over_the_boot_image_is_left_out() {
        let rom = make_rom();
        let boot = make_boot();
        let page = code_page(ADDIU_V0_2);
        let receipt = make_receipt(
            &rom,
            vec![capture_bank("over_boot", ENTRY, ENTRY - 0x8000_0000, &page, vec![])],
        );
        let (cands, left) = capture_candidates(&receipt, &boot);
        assert!(cands.is_empty());
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].reason, CandidateExclusion::OverBootImage);
    }

    #[test]
    fn a_capture_is_clipped_above_the_memory_the_boot_stages_write() {
        let rom = make_rom();
        let boot = PhysicalBank {
            bank: "boot".to_owned(),
            rom_start: 0x1000,
            rom_end: 0x2000,
            va_start: 0x8010_0000,
            va_end: 0x8010_1000,
        };
        let mut two_pages = code_page(ADDIU_V0_1);
        two_pages.extend(code_page(ADDIU_V0_2));
        let receipt = make_receipt(
            &rom,
            vec![capture_bank(
                "low",
                0x8000_0000,
                0x0000_0000,
                &two_pages,
                vec![0x8000_0100, 0x8000_0400],
            )],
        );
        let (cands, left) = capture_candidates(&receipt, &boot);
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].reason, CandidateExclusion::BootMemory);
        assert_eq!(left[0].va_start, 0x8000_0000);
        assert_eq!(left[0].va_end, BOOT_MEMORY_END_VA);
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].span.va_start().get(), BOOT_MEMORY_END_VA);
        assert_eq!(cands[0].roots, vec![BOOT_MEMORY_END_VA]);
    }

    #[test]
    fn data_pages_of_a_capture_are_not_compiled() {
        let rom = make_rom();
        let boot = make_boot();
        let mut plan = OverlayPlan::resident_only(&make_resident());
        let mut three_pages = code_page(ADDIU_V0_1);
        three_pages.extend(vec![UNDECODABLE; PAGE_WORDS]);
        three_pages.extend(code_page(ADDIU_V0_2));
        let receipt = make_receipt(
            &rom,
            vec![capture_bank("mixed", 0x8010_0000, 0x0010_0000, &three_pages, vec![])],
        );
        let (cands, left) = capture_candidates(&receipt, &boot);
        plan.add_candidates(&rom, &cands, left, CandidateRules::CAPTURE)
            .unwrap();
        assert_eq!(plan.unproven.images.len(), 2);
        assert_eq!(extent(&plan.unproven.images[0].bank), 0x8010_0000..0x8010_1000);
        assert_eq!(extent(&plan.unproven.images[1].bank), 0x8010_2000..0x8010_3000);
    }

    #[test]
    fn a_capture_ending_in_a_branch_gets_no_turn_for_it() {
        let rom = make_rom();
        let boot = make_boot();
        let mut plan = OverlayPlan::resident_only(&make_resident());
        let mut page = code_page(ADDIU_V0_1);
        // Replace the final two words with straight instruction + branch whose delay slot is past the image.
        page[PAGE_WORDS - 2] = ADDIU_V0_1;
        page[PAGE_WORDS - 1] = JR_RA;
        let receipt = make_receipt(
            &rom,
            vec![capture_bank("branch_end", 0x8010_0000, 0x0010_0000, &page, vec![])],
        );
        let (cands, left) = capture_candidates(&receipt, &boot);
        plan.add_candidates(&rom, &cands, left, CandidateRules::CAPTURE)
            .unwrap();
        assert_eq!(plan.unproven.images.len(), 1);
        let kept_len = plan.unproven.images[0].bank.blocks[0].words.len();
        assert!(kept_len <= PAGE_WORDS - 2, "trailing branch without delay slot must be trimmed");
        assert!(plan.unproven.lost.in_open_tails >= 2);
    }

    #[test]
    fn a_capture_that_repeats_a_proven_image_is_left_out() {
        let rom = make_rom();
        let boot = make_boot();
        let page = code_page(ADDIU_V0_2);
        let mut plan = OverlayPlan::resident_only(&make_resident());
        plan.images.push(OverlayImage {
            bank: MaterializedPackedBank {
                bank: "proven_0".to_owned(),
                bank_id: 99,
                blocks: vec![MaterializedPackedBlock {
                    start_va: 0x8010_0000,
                    words: page.clone(),
                }],
            },
            code_follows: false,
            origin: CodeOrigin::ProvenOverlay,
        });
        let receipt = make_receipt(
            &rom,
            vec![capture_bank("dup", 0x8010_0000, 0x0010_0000, &page, vec![])],
        );
        let (cands, left) = capture_candidates(&receipt, &boot);
        plan.add_candidates(&rom, &cands, left, CandidateRules::CAPTURE)
            .unwrap();
        assert!(plan.unproven.images.is_empty());
        assert_eq!(plan.images.len(), 1);
        assert_eq!(plan.unproven.left_out.len(), 1);
        assert_eq!(
            plan.unproven.left_out[0].reason,
            CandidateExclusion::AmbiguousImage
        );
    }

    #[test]
    fn two_captures_that_differ_at_one_address_are_both_kept() {
        let rom = make_rom();
        let boot = make_boot();
        let mut plan = OverlayPlan::resident_only(&make_resident());
        let page_a = code_page(ADDIU_V0_1);
        let mut page_b = page_a.clone();
        page_b[0] = ADDIU_V0_2;
        let receipt = make_receipt(
            &rom,
            vec![
                capture_bank("a", 0x8010_0000, 0x0010_0000, &page_a, vec![]),
                capture_bank("b", 0x8010_0000, 0x0010_0000, &page_b, vec![]),
            ],
        );
        let (cands, left) = capture_candidates(&receipt, &boot);
        plan.add_candidates(&rom, &cands, left, CandidateRules::CAPTURE)
            .unwrap();
        assert_eq!(plan.unproven.images.len(), 2);
        assert!(plan.unproven.left_out.is_empty());
    }

    #[test]
    fn executed_code_goes_first_and_the_limit_cuts_the_rest() {
        let rom = make_rom();
        let boot = make_boot();
        let mut plan = OverlayPlan::resident_only(&make_resident());
        let page_a = code_page(ADDIU_V0_1);
        let page_b = code_page(ADDIU_V0_2);
        // Bank at lower address has NO executed roots; bank at higher address has an executed root.
        let receipt = make_receipt(
            &rom,
            vec![
                capture_bank("cold", 0x8010_0000, 0x0010_0000, &page_a, vec![]),
                capture_bank("hot", 0x8020_0000, 0x0020_0000, &page_b, vec![0x8020_0000]),
            ],
        );
        let (cands, left) = capture_candidates(&receipt, &boot);
        let cap = CandidateRules {
            words: PAGE_WORDS,
            images: 64,
        };
        plan.add_candidates(&rom, &cands, left, cap).unwrap();
        assert_eq!(plan.unproven.images.len(), 1);
        assert_eq!(extent(&plan.unproven.images[0].bank).start, 0x8020_0000);
        assert_eq!(plan.unproven.roots_first_words, PAGE_WORDS);
        assert_eq!(plan.unproven.left_out.len(), 1);
        assert_eq!(plan.unproven.left_out[0].reason, CandidateExclusion::WordLimit);
        assert_eq!(plan.unproven.left_out[0].va_start, 0x8010_0000);
    }

    /// Regression for B3: an executed root whose function walk fails (e.g. an
    /// indirect jump stub `jr $t9; nop` at the end of the bank with no `jr $ra`)
    /// must still rank in Tier A so a lower-addressed cold page cannot evict it.
    #[test]
    fn executed_root_with_failed_walk_still_ranks_ahead_of_cold_pages() {
        const JR_T9: u32 = 0x0320_0008; // jr $t9
        let rom = make_rom();
        let boot = make_boot();
        let mut plan = OverlayPlan::resident_only(&make_resident());
        let cold_page = code_page(ADDIU_V0_1);
        let mut hot_page = code_page(ADDIU_V0_2);
        // Put `jr $t9; nop` at the very end of the bank (no return follows).
        let stub_va = 0x8020_0000 + 4 * (PAGE_WORDS - 2) as u32;
        hot_page[PAGE_WORDS - 2] = JR_T9;
        hot_page[PAGE_WORDS - 1] = 0;

        let receipt = make_receipt(
            &rom,
            vec![
                capture_bank("cold", 0x8010_0000, 0x0010_0000, &cold_page, vec![]),
                capture_bank("hot", 0x8020_0000, 0x0020_0000, &hot_page, vec![stub_va]),
            ],
        );
        let (cands, left) = capture_candidates(&receipt, &boot);
        let cap = CandidateRules {
            words: PAGE_WORDS,
            images: 64,
        };
        plan.add_candidates(&rom, &cands, left, cap).unwrap();

        assert_eq!(plan.unproven.images.len(), 1);
        assert_eq!(
            extent(&plan.unproven.images[0].bank).start,
            0x8020_0000,
            "hot page with failed-walk executed root must beat cold page under WordLimit"
        );
        assert_eq!(plan.unproven.roots_first_words, PAGE_WORDS);
        assert_eq!(plan.unproven.failed_root_walks, 1);
        assert_eq!(plan.unproven.left_out.len(), 1);
        assert_eq!(plan.unproven.left_out[0].reason, CandidateExclusion::WordLimit);
        assert_eq!(plan.unproven.left_out[0].va_start, 0x8010_0000);
    }

    /// Regression for N4: adding candidates to a plan with a proven overlay,
    /// a resident gap, and a capture overlapping resident code must leave every
    /// proven field and every proven compile unit byte-identical.
    #[test]
    fn a_capture_with_proven_overlays_gaps_and_overlapping_capture_leaves_proven_plan_untouched() {
        let mut rom_bytes = vec![0u8; 0x8000];
        rom_bytes[..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
        rom_bytes[8..12].copy_from_slice(&ENTRY.to_be_bytes());
        // Boot bank has two proven blocks separated by a code-like resident gap.
        let gap_code = code_page(ADDIU_V0_1);
        let overlay_code = code_page(ADDIU_V0_2);
        let write_words = |buf: &mut [u8], off: usize, ws: &[u32]| {
            for (i, w) in ws.iter().enumerate() {
                buf[off + i * 4..off + i * 4 + 4].copy_from_slice(&w.to_be_bytes());
            }
        };
        write_words(&mut rom_bytes, 0x1000, &[ADDIU_V0_1, JR_RA, 0]);
        write_words(&mut rom_bytes, 0x1000 + 0x1000, &gap_code);
        write_words(&mut rom_bytes, 0x1000 + 0x2000, &[ADDIU_V0_2, JR_RA, 0]);
        write_words(&mut rom_bytes, 0x5000, &overlay_code);
        let rom = fn64_discover::normalize(&rom_bytes).unwrap();

        let boot = PhysicalBank {
            bank: "boot".to_owned(),
            rom_start: 0x1000,
            rom_end: 0x4000,
            va_start: ENTRY,
            va_end: ENTRY + 0x3000,
        };
        let overlay_phys = PhysicalBank {
            bank: "ov0".to_owned(),
            rom_start: 0x5000,
            rom_end: 0x6000,
            va_start: 0x8010_0000,
            va_end: 0x8010_1000,
        };
        let resident = MaterializedPackedBank {
            bank: "boot".to_owned(),
            bank_id: 1,
            blocks: vec![
                MaterializedPackedBlock {
                    start_va: ENTRY,
                    words: vec![ADDIU_V0_1, JR_RA, 0],
                },
                MaterializedPackedBlock {
                    start_va: ENTRY + 0x2000,
                    words: vec![ADDIU_V0_2, JR_RA, 0],
                },
            ],
        };
        let overlay_mat = MaterializedPackedBank {
            bank: "ov0".to_owned(),
            bank_id: 2,
            blocks: vec![MaterializedPackedBlock {
                start_va: 0x8010_0000,
                words: overlay_code.clone(),
            }],
        };
        let physical = vec![boot, overlay_phys];
        let materialized = vec![resident.clone(), overlay_mat];
        let input = OverlayPlanInput {
            rom: &rom,
            physical: &physical,
            resident: &resident,
            materialized: &materialized,
            text: &TextExtents::new(),
        };

        let baseline = overlay_banks::plan(&input).unwrap();
        assert!(!baseline.images.is_empty(), "fixture needs a proven overlay");
        assert!(!baseline.gaps.is_empty(), "fixture needs a resident gap");
        let base_shards = baseline.emit().unwrap();
        let base_units = plan_compile_units_split(&base_shards, baseline.first_unproven_bank_index());
        let base_sources: Vec<String> = base_units
            .iter()
            .map(|u| render_shard_source(u, &base_shards))
            .collect();

        let mut with_capture = overlay_banks::plan(&input).unwrap();
        let cap_code = code_page(0x2402_0003);
        let receipt = make_receipt(
            &rom,
            vec![
                // Overlaps boot image -> must be rejected as OverBootImage.
                capture_bank("overlap_boot", ENTRY, ENTRY - 0x8000_0000, &cap_code, vec![]),
                // Disjoint capture -> admitted after proven overlays.
                capture_bank("cap1", 0x8020_0000, 0x0020_0000, &cap_code, vec![0x8020_0000]),
            ],
        );
        let (cands, left) = capture_candidates(&receipt, &physical[0]);
        with_capture
            .add_candidates(&rom, &cands, left, CandidateRules::CAPTURE)
            .unwrap();

        assert_eq!(with_capture.banks()[0], baseline.banks()[0]);
        assert_eq!(with_capture.gaps, baseline.gaps);
        assert_eq!(with_capture.called, baseline.called);
        assert_eq!(with_capture.images, baseline.images);
        assert_eq!(with_capture.excluded, baseline.excluded);
        assert_eq!(with_capture.lost, baseline.lost);
        assert_eq!(with_capture.unproven.images.len(), 1);
        assert!(with_capture
            .unproven
            .left_out
            .iter()
            .any(|item| item.reason == CandidateExclusion::OverBootImage));

        let cap_shards = with_capture.emit().unwrap();
        let cap_units =
            plan_compile_units_split(&cap_shards, with_capture.first_unproven_bank_index());
        let cap_proven_sources: Vec<String> = cap_units[..base_units.len()]
            .iter()
            .map(|u| render_shard_source(u, &cap_shards))
            .collect();
        assert_eq!(cap_proven_sources, base_sources);
    }

    #[test]
    fn the_plan_does_not_depend_on_the_order_of_roots() {
        let rom = make_rom();
        let boot = make_boot();
        let mut words = code_page(ADDIU_V0_1);
        words.extend(vec![UNDECODABLE; PAGE_WORDS]);
        words.extend(code_page(ADDIU_V0_2));
        let run = |roots: Vec<u32>| {
            let mut plan = OverlayPlan::resident_only(&make_resident());
            let receipt = make_receipt(
                &rom,
                vec![capture_bank("cap", 0x8010_0000, 0x0010_0000, &words, roots)],
            );
            let (cands, left) = capture_candidates(&receipt, &boot);
            plan.add_candidates(
                &rom,
                &cands,
                left,
                CandidateRules {
                    words: PAGE_WORDS,
                    images: 64,
                },
            )
            .unwrap();
            (
                plan.unproven.images,
                plan.unproven.left_out,
                plan.unproven.roots_first_words,
            )
        };
        let forward = run(vec![0x8010_0000, 0x8010_2000]);
        let reversed = run(vec![0x8010_2000, 0x8010_0000, 0x8010_0000]);
        assert_eq!(forward, reversed);
    }

    #[test]
    fn the_proven_shards_of_a_capture_build_are_those_of_the_build_without() {
        let rom = make_rom();
        let boot = make_boot();
        let resident = make_resident();
        let input = OverlayPlanInput {
            rom: &rom,
            physical: std::slice::from_ref(&boot),
            resident: &resident,
            materialized: std::slice::from_ref(&resident),
            text: &TextExtents::new(),
        };
        let baseline = overlay_banks::plan(&input).unwrap();
        let base_shards = baseline.emit().unwrap();
        let base_units = plan_compile_units_split(&base_shards, baseline.first_unproven_bank_index());
        let base_sources: Vec<String> = base_units
            .iter()
            .map(|u| render_shard_source(u, &base_shards))
            .collect();

        let mut with_capture = overlay_banks::plan(&input).unwrap();
        let page = code_page(ADDIU_V0_2);
        let receipt = make_receipt(
            &rom,
            vec![capture_bank("cap", 0x8010_0000, 0x0010_0000, &page, vec![0x8010_0000])],
        );
        let (cands, left) = capture_candidates(&receipt, &boot);
        with_capture
            .add_candidates(&rom, &cands, left, CandidateRules::CAPTURE)
            .unwrap();
        let cap_shards = with_capture.emit().unwrap();
        let cap_units =
            plan_compile_units_split(&cap_shards, with_capture.first_unproven_bank_index());
        let cap_proven_sources: Vec<String> = cap_units[..base_units.len()]
            .iter()
            .map(|u| render_shard_source(u, &cap_shards))
            .collect();
        assert_eq!(cap_proven_sources, base_sources);
        assert!(cap_units.len() > base_units.len());
    }

    #[test]
    fn candidate_planner_invariants_hold_across_randomized_inputs() {
        let rom = make_rom();
        let boot = make_boot();
        let resident = make_resident();
        let resident_extents = merged_extents(&resident.blocks);

        // Deterministic PRNG covering varying addresses, overlapping banks, and caps.
        let mut seed = 0x51a7_9921_u64;
        let mut next_u32 = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 32) as u32
        };

        for trial in 0..16 {
            let mut plan = OverlayPlan::resident_only(&resident);
            let frozen_resident = plan.resident.clone();
            let mut banks = Vec::new();
            for b in 0..4 {
                let page_idx = (next_u32() % 32) + 4; // 0x8000_4000..0x8002_4000
                let va = 0x8000_0000 + page_idx * PAGE_BYTES;
                let mut words = code_page(ADDIU_V0_1 + ((trial + b) as u32 & 7));
                if next_u32() % 3 == 0 {
                    words.extend(vec![UNDECODABLE; PAGE_WORDS]);
                    words.extend(code_page(ADDIU_V0_2 + (b as u32 & 3)));
                }
                let roots = if next_u32() % 2 == 0 { vec![va] } else { vec![] };
                banks.push(capture_bank(
                    &format!("r{b}"),
                    va,
                    va - 0x8000_0000,
                    &words,
                    roots,
                ));
            }
            let receipt = make_receipt(&rom, banks);
            let (cands, left) = capture_candidates(&receipt, &boot);
            plan.add_candidates(
                &rom,
                &cands,
                left,
                CandidateRules {
                    words: 4 * PAGE_WORDS,
                    images: 8,
                },
            )
            .unwrap();

            assert_eq!(plan.resident, frozen_resident);
            for (i, img) in plan.unproven.images.iter().enumerate() {
                let ext = extent(&img.bank);
                assert!(
                    resident_extents.iter().all(|r| !overlaps(r, &ext)),
                    "image {i} overlaps resident code"
                );
                for other in &plan.unproven.images[i + 1..] {
                    assert!(
                        !ambiguous(&img.bank, &other.bank),
                        "two kept images are ambiguous"
                    );
                }
            }
            assert!(plan.emit().is_ok());
        }
    }

    fn make_observed_plan(
        rom: &NormalizedRom,
        entries: &[(u32, Vec<u32>, u64, bool)],
    ) -> (ObservedPlanV1, BTreeMap<String, Vec<u8>>) {
        use fn64_cpu_runtime::{
            ObservedPlanPageV1, OBSERVED_PLAN_SCHEMA_V1,
        };
        let mut pages = Vec::new();
        let mut blobs = BTreeMap::new();
        let mut total_dynamic = 0u64;
        for (va_start, words, instrs, multi_version) in entries {
            let bytes = words_to_bytes(words);
            let sha = format!("{:x}", Sha256::digest(&bytes));
            total_dynamic = total_dynamic.saturating_add(*instrs);
            blobs.insert(sha.clone(), bytes);
            pages.push(ObservedPlanPageV1 {
                va_start: *va_start,
                pa_start: *va_start & 0x1fff_ffff,
                byte_len: (words.len() * 4) as u32,
                page_sha256: sha,
                executed_instructions: *instrs,
                executions: instrs / 4 + 1,
                admissions: 1,
                executed_words: 16,
                multi_version: *multi_version,
            });
        }
        let mut plan = ObservedPlanV1 {
            schema: OBSERVED_PLAN_SCHEMA_V1.to_owned(),
            rom_sha256: rom.sha256.clone(),
            word_limit: DEFAULT_OBSERVED_WORD_LIMIT,
            image_limit: DEFAULT_OBSERVED_IMAGE_LIMIT,
            total_dynamic_instructions: total_dynamic,
            plan_sha256: String::new(),
            pages,
        };
        plan.plan_sha256 = plan.compute_plan_sha256();
        (plan, blobs)
    }

    #[test]
    fn play_observed_ranks_by_hotness_preserves_proven_plan_and_prevents_frankenstein_merges() {
        let rom = make_rom();
        let boot = make_boot();
        let resident = make_resident();
        let input = OverlayPlanInput {
            rom: &rom,
            physical: std::slice::from_ref(&boot),
            resident: &resident,
            materialized: std::slice::from_ref(&resident),
            text: &TextExtents::new(),
        };
        let baseline = overlay_banks::plan(&input).unwrap();
        let base_shards = baseline.emit().unwrap();
        let base_units = plan_compile_units_split(&base_shards, baseline.first_unproven_bank_index());
        let base_sources: Vec<String> = base_units
            .iter()
            .map(|u| render_shard_source(u, &base_shards))
            .collect();

        // Single-version adjacent pages at 0x8010_0000 and 0x8010_1000 merge into 1 image.
        // Multi-version overlay slot at 0x8020_0000 (two versions) + adjacent 0x8020_1000
        // MUST NOT merge across versions (Anti-Frankenstein invariant).
        let (obs_plan, blobs) = make_observed_plan(
            &rom,
            &[
                (0x8010_0000, code_page(ADDIU_V0_1), 50_000, false),
                (0x8010_1000, code_page(ADDIU_V0_2), 60_000, false),
                (0x8020_0000, code_page(0x2402_0003), 900_000, true),
                (0x8020_0000, code_page(0x2402_0004), 800_000, true),
                (0x8020_1000, code_page(0x2402_0005), 70_000, false),
            ],
        );
        let (cands, left) = observed_candidates(&obs_plan, &blobs);
        assert!(left.is_empty());
        // 1 merged single-version run (0x8010_0000..0x8010_2000), 1 single-version page
        // (0x8020_1000), and 2 separate 1-page multi-version images at 0x8020_0000.
        assert_eq!(cands.len(), 4);
        assert!(cands
            .iter()
            .any(|c| c.span.va_range() == (0x8010_0000..0x8010_2000)));
        assert_eq!(
            cands
                .iter()
                .filter(|c| c.span.va_range() == (0x8020_0000..0x8020_1000))
                .count(),
            2
        );

        let mut with_obs = overlay_banks::plan(&input).unwrap();
        with_obs
            .add_candidates(&rom, &cands, left, CandidateRules::OBSERVED)
            .unwrap();

        // Proven plan and proven shard sources are untouched.
        assert_eq!(with_obs.banks()[0], baseline.banks()[0]);
        assert_eq!(with_obs.images, baseline.images);
        assert_eq!(with_obs.gaps, baseline.gaps);
        let obs_shards = with_obs.emit().unwrap();
        let obs_units =
            plan_compile_units_split(&obs_shards, with_obs.first_unproven_bank_index());
        let obs_proven_sources: Vec<String> = obs_units[..base_units.len()]
            .iter()
            .map(|u| render_shard_source(u, &obs_shards))
            .collect();
        assert_eq!(obs_proven_sources, base_sources);

        // Strict hotness ordering: 900k -> 800k -> 110k (merged) -> 70k.
        assert_eq!(with_obs.unproven.images.len(), 4);
        assert!(with_obs
            .unproven
            .images
            .iter()
            .all(|img| img.origin == CodeOrigin::PlayObserved));
        assert_eq!(extent(&with_obs.unproven.images[0].bank), 0x8020_0000..0x8020_1000);
        assert_eq!(extent(&with_obs.unproven.images[1].bank), 0x8020_0000..0x8020_1000);
        assert_eq!(extent(&with_obs.unproven.images[2].bank), 0x8010_0000..0x8010_2000);
        assert_eq!(extent(&with_obs.unproven.images[3].bank), 0x8020_1000..0x8020_2000);

        // Under tight word cap (2 pages = 2048 words), only the two hottest 1-page images win.
        let mut tight = overlay_banks::plan(&input).unwrap();
        tight
            .add_candidates(
                &rom,
                &cands,
                Vec::new(),
                CandidateRules {
                    words: 2 * PAGE_WORDS,
                    images: 64,
                },
            )
            .unwrap();
        assert_eq!(tight.unproven.images.len(), 2);
        assert_eq!(extent(&tight.unproven.images[0].bank), 0x8020_0000..0x8020_1000);
        assert_eq!(extent(&tight.unproven.images[1].bank), 0x8020_0000..0x8020_1000);
        assert!(tight
            .unproven
            .left_out
            .iter()
            .any(|item| item.reason == CandidateExclusion::WordLimit));
    }

    #[test]
    fn play_observed_bypasses_transfer_spacing_heuristic_and_cuts_around_resident_code() {
        let rom = make_rom();
        let resident = make_resident();
        // A sparse-jump hot page (only 1 JR_RA at the end of 1,024 words — fails
        // CODE_TRANSFER_SPACING=50 for BootCapture, but is admitted for PlayObserved!).
        let mut sparse_hot = vec![ADDIU_V0_1; PAGE_WORDS];
        sparse_hot[PAGE_WORDS - 2] = JR_RA;
        sparse_hot[PAGE_WORDS - 1] = 0;

        // Place it starting at 0x8000_0400 (overlapping resident [0x8000_0400..0x8000_040c]).
        let page0_words = sparse_hot[..768].to_vec();
        let (obs_plan, blobs) =
            make_observed_plan(&rom, &[(0x8000_0400, page0_words, 100_000, false)]);
        let (cands, left) = observed_candidates(&obs_plan, &blobs);
        assert!(left.is_empty());

        let mut plan = OverlayPlan::resident_only(&resident);
        plan.add_candidates(&rom, &cands, left, CandidateRules::OBSERVED)
            .unwrap();
        assert_eq!(plan.unproven.images.len(), 1);
        assert_eq!(plan.unproven.images[0].origin, CodeOrigin::PlayObserved);
        // Cut cleanly past proven resident [0x8000_0400..0x8000_040c)!
        assert_eq!(extent(&plan.unproven.images[0].bank).start, 0x8000_040c);
        assert_eq!(plan.unproven.lost.under_resident_code, 3);
        assert!(plan.emit().is_ok());
    }
}

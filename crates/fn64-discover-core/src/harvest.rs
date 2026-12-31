//! Phase 3 deterministic candidate harvesting.
//!
//! Providers run concurrently over immutable discovered load images and emit
//! immutable [`Fact::FunctionEntryClaim`] values. The merge is deliberately
//! single-threaded, sorted, and bank-qualified: scheduling cannot affect fact
//! order, serialized output, or proof state. No provider reads an answer key.

use crate::cfg::{classify_control, region_target, ControlOp};
use crate::facts::{
    function_entry_subject, table_entry_subject, BankAddr, CandidateDetector, Fact, FactDb,
    FunctionEntryEvidence, IndirectCallEvidenceKind, IndirectTransferKind, IndirectTransferState,
    MonotonicityViolation, ProloguePattern, ProofState,
};
use crate::resolve::{
    build_cfg_value_set_closed, resolve_linear_jalr_sites, IndirectProofState,
    IndirectResolutionKind,
};
use crate::rom::NormalizedRom;
use crate::sig_scan::{detect_handler_table_candidates, plausible_function_boundary};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ProviderClaim {
    target: BankAddr,
    detector: CandidateDetector,
    evidence: FunctionEntryEvidence,
    proposed_state: ProofState,
}

#[derive(Debug, Clone)]
struct LoadImage {
    bank: String,
    rom_start: u32,
    va_start: u32,
    va_end: u32,
    bytes: Vec<u8>,
}

const HANDLER_TABLE_MIN_RUN: usize = 4;

/// Deterministic coarse interval index for bank images. A target query visits
/// only images intersecting its 4 KiB VA page, then applies exact interval and
/// bank rules. This replaces the prior all-images scan at every raw `jal`.
#[derive(Debug, Clone)]
struct LoadImageIndex {
    by_va_page: BTreeMap<u32, Vec<usize>>,
}

impl LoadImageIndex {
    const PAGE_SHIFT: u32 = 12;

    fn new(images: &[LoadImage]) -> Self {
        let mut by_va_page: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
        for (index, image) in images.iter().enumerate() {
            let byte_end = image.va_start.saturating_add(image.bytes.len() as u32);
            if byte_end <= image.va_start {
                continue;
            }
            let first = image.va_start >> Self::PAGE_SHIFT;
            let last = byte_end.saturating_sub(1) >> Self::PAGE_SHIFT;
            for page in first..=last {
                by_va_page.entry(page).or_default().push(index);
            }
        }
        Self { by_va_page }
    }

    fn containing<'a>(&self, images: &'a [LoadImage], target: u32) -> Vec<&'a LoadImage> {
        self.by_va_page
            .get(&(target >> Self::PAGE_SHIFT))
            .into_iter()
            .flatten()
            .filter_map(|&index| images.get(index))
            .filter(|image| {
                let byte_end = image.va_start.saturating_add(image.bytes.len() as u32);
                target >= image.va_start && target < image.va_end && target < byte_end
            })
            .collect()
    }
}

/// One merged function-entry conclusion returned to callers after facts are
/// committed. Evidence indices point into the same [`FactDb`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarvestedEntry {
    pub target: BankAddr,
    pub state: ProofState,
    pub detectors: BTreeSet<CandidateDetector>,
    pub evidence_indices: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarvestReport {
    pub entries: Vec<HarvestedEntry>,
    pub claim_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HarvestError {
    #[error(
        "Phase 3 mapping for bank {bank:?} is outside normalized ROM: [0x{rom_start:x},0x{rom_end:x}) vs len 0x{rom_len:x}"
    )]
    MappingOutsideRom {
        bank: String,
        rom_start: u32,
        rom_end: u32,
        rom_len: usize,
    },
    #[error(
        "Phase 3 mapping for bank {bank:?} has a VRAM range shorter than its ROM image: 0x{va_len:x} vs 0x{rom_len:x}"
    )]
    MappingLengthMismatch {
        bank: String,
        rom_len: u32,
        va_len: u32,
    },
    #[error("Phase 3 could not materialize bytes for bank {bank:?}: {detail}")]
    MappingBytesUnavailable {
        bank: String,
        detail: String,
    },
    #[error("{0}")]
    Monotonicity(MonotonicityViolation),
}

impl From<MonotonicityViolation> for HarvestError {
    fn from(value: MonotonicityViolation) -> Self {
        Self::Monotonicity(value)
    }
}

/// Run all Phase 3 providers in parallel and deterministically merge their
/// claims into the existing fact/proof-state model.
pub fn harvest_discovered_candidates(
    rom: &NormalizedRom,
    db: &mut FactDb,
) -> Result<HarvestReport, HarvestError> {
    harvest_discovered_candidates_bounded(
        rom,
        db,
        crate::file_table::DEFAULT_MAX_DECODED_VROM_FILE_BYTES,
    )
}

/// [`harvest_discovered_candidates`] with an explicit complete-file VROM
/// decode cap applied before any provider receives image bytes.
pub fn harvest_discovered_candidates_bounded(
    rom: &NormalizedRom,
    db: &mut FactDb,
    max_decoded_vrom_file_bytes: usize,
) -> Result<HarvestReport, HarvestError> {
    let (images, handler_table_claims, overlay_relocation_facts) =
        load_images(rom, db, max_decoded_vrom_file_bytes)?;
    for fact in overlay_relocation_facts {
        db.insert(fact);
    }
    let image_index = LoadImageIndex::new(&images);
    let table_entries: Vec<(BankAddr, u32, BankAddr, ProofState)> = db
        .facts()
        .iter()
        .filter_map(|fact| {
            let Fact::TableEntry {
                table,
                index,
                target,
            } = fact
            else {
                return None;
            };
            let state = db
                .conclusion(&table_entry_subject(table, *index))
                .map_or(ProofState::Open, |conclusion| conclusion.state);
            Some((table.clone(), *index, target.clone(), state))
        })
        .collect();

    let mut prologue_claims = detect_prologues(&images);
    prologue_claims.extend(detect_argument_home_spill_leaves(&images));
    // Only ELF loaders replace the mapping base with an interior entry point.
    let boot_entries: Vec<_> = db
        .facts()
        .iter()
        .filter_map(|fact| match fact {
            Fact::FunctionEntryClaim {
                target,
                detector: CandidateDetector::HardwareEntrypoint,
                evidence: FunctionEntryEvidence::ElfEntrypoint { .. },
                proposed_state: ProofState::Proven,
            } if target.bank == crate::banks::BOOT_BANK
                && db
                    .conclusion(&function_entry_subject(target))
                    .is_some_and(|entry| entry.state == ProofState::Proven) =>
            {
                Some(target.pc)
            }
            _ => None,
        })
        .collect();
    let ((jal_claims, indirect_facts), table_claims) = std::thread::scope(|scope| {
        let jal = scope.spawn(|| {
            detect_reachable_call_targets(
                &images,
                &image_index,
                &prologue_claims,
                &table_entries,
                &boot_entries,
            )
        });
        let table = scope.spawn(|| detect_table_entries(&images, &table_entries));
        (
            jal.join().expect("jal-target candidate provider panicked"),
            table
                .join()
                .expect("table-entry candidate provider panicked"),
        )
    });

    let mut claims = jal_claims;
    claims.extend(prologue_claims);
    claims.extend(table_claims);
    claims.extend(handler_table_claims);
    claims.sort();
    claims.dedup();
    for fact in indirect_facts {
        db.insert(fact);
    }
    merge_claims(db, &claims)
}

fn load_images(
    rom: &NormalizedRom,
    db: &FactDb,
    max_decoded_vrom_file_bytes: usize,
) -> Result<(Vec<LoadImage>, Vec<ProviderClaim>, Vec<Fact>), HarvestError> {
    let mut images = Vec::new();
    let mut handler_table_claims = Vec::new();
    let mut overlay_relocation_facts = Vec::new();
    for mapping in db.proven_rom_mappings() {
        let Fact::RomMapping {
            bank,
            rom_space,
            rom_start,
            rom_end,
            va_start,
            va_end,
        } = mapping
        else {
            unreachable!("proven_rom_mappings returned a non-mapping fact")
        };
        let rom_len = rom_end.saturating_sub(*rom_start);
        let va_len = va_end.saturating_sub(*va_start);
        if va_len < rom_len {
            return Err(HarvestError::MappingLengthMismatch {
                bank: bank.clone(),
                rom_len,
                va_len,
            });
        }
        let bytes = crate::banks::materialize_rom_range_bounded(
            rom,
            db,
            *rom_space,
            *rom_start,
            *rom_end,
            max_decoded_vrom_file_bytes,
        )
        .map_err(|detail| HarvestError::MappingBytesUnavailable {
            bank: bank.clone(),
            detail: detail.to_string(),
        })?
        .bytes;
        if let Some(relocations) = crate::overlay_reloc::parse_zelda_overlay(&bytes) {
            overlay_relocation_facts.extend(relocations.relocations.into_iter().map(
                |relocation| Fact::OverlayRelocation {
                    site: BankAddr::new(
                        bank.clone(),
                        va_start.saturating_add(relocation.file_offset),
                    ),
                    section: relocation.section,
                    kind: relocation.kind,
                    value_evidence: relocation.value_evidence,
                    unrelocated_value: relocation.unrelocated_value,
                },
            ));
        }
        handler_table_claims.extend(detect_handler_table_entries(
            bank, *va_start, *va_end, &bytes,
        ));
        let executable_ranges = db.proven_executable_ranges(bank);
        if executable_ranges.is_empty() {
            images.push(LoadImage {
                bank: bank.clone(),
                rom_start: *rom_start,
                va_start: *va_start,
                va_end: *va_end,
                bytes,
            });
            continue;
        }
        for (code_start, code_end) in executable_ranges {
            let start = code_start.saturating_sub(*va_start) as usize;
            let end = code_end.saturating_sub(*va_start) as usize;
            let code_bytes = bytes.get(start..end).ok_or_else(|| {
                HarvestError::MappingBytesUnavailable {
                    bank: bank.clone(),
                    detail: format!(
                        "proven executable range [0x{code_start:x},0x{code_end:x}) is outside the ROM-backed portion of the load image"
                    ),
                }
            })?;
            images.push(LoadImage {
                bank: bank.clone(),
                rom_start: rom_start.saturating_add(start as u32),
                va_start: code_start,
                va_end: code_end,
                bytes: code_bytes.to_vec(),
            });
        }
    }
    for (index, fact) in db.facts().iter().enumerate() {
        let Fact::EvaluatedImage {
            bank,
            va_start,
            va_end,
            receipt,
        } = fact
        else {
            continue;
        };
        if !matches!(
            receipt.evaluator,
            crate::facts::MaterializationEvaluatorV1::RawLz4CodeV1 { .. }
                | crate::facts::MaterializationEvaluatorV1::RawAplibCodeV1 { .. }
                | crate::facts::MaterializationEvaluatorV1::RawShrinklerCodeV1 { .. }
        ) || !db.proven_bank_conclusion_cites(bank, index)
        {
            continue;
        }
        let image = crate::materialized_image::rederive_materialized_image_v1(
            rom,
            db,
            receipt,
            Default::default(),
        )
        .map_err(|error| HarvestError::MappingBytesUnavailable {
            bank: bank.clone(),
            detail: error.to_string(),
        })?;
        handler_table_claims.extend(detect_handler_table_entries(
            bank,
            *va_start,
            *va_end,
            image.bytes(),
        ));
        images.push(LoadImage {
            bank: bank.clone(),
            rom_start: receipt.source.rom_start,
            va_start: *va_start,
            va_end: *va_end,
            bytes: image.bytes().to_vec(),
        });
    }
    images.sort_by(|a, b| {
        (&a.bank, a.rom_start, a.va_start).cmp(&(&b.bank, b.rom_start, b.va_start))
    });
    Ok((images, handler_table_claims, overlay_relocation_facts))
}

fn detect_reachable_call_targets(
    images: &[LoadImage],
    image_index: &LoadImageIndex,
    prologue_claims: &[ProviderClaim],
    table_entries: &[(BankAddr, u32, BankAddr, ProofState)],
    boot_entries: &[u32],
) -> (Vec<ProviderClaim>, Vec<Fact>) {
    let mut claims = Vec::new();
    let mut indirect_facts = Vec::new();
    for image in images {
        let mut roots: BTreeSet<u32> = prologue_claims
            .iter()
            .filter(|claim| {
                claim.target.bank == image.bank
                    && is_structural_entry_boundary(image, claim.target.pc)
            })
            .map(|claim| claim.target.pc)
            .collect();
        roots.extend(
            table_entries
                .iter()
                .filter(|(_, _, target, state)| {
                    target.bank == image.bank && *state == ProofState::Proven
                })
                .map(|(_, _, target, _)| target.pc),
        );
        if image.bank == crate::banks::BOOT_BANK {
            if boot_entries.is_empty() {
                roots.insert(image.va_start);
            } else {
                roots.extend(
                    boot_entries
                        .iter()
                        .copied()
                        .filter(|pc| (image.va_start..image.va_end).contains(pc)),
                );
            }
        }
        let mut corroborated_raw_roots: BTreeMap<BankAddr, BTreeSet<u32>> = BTreeMap::new();
        for (index, bytes) in image.bytes.chunks_exact(4).enumerate() {
            let word = u32::from_be_bytes(bytes.try_into().unwrap());
            if word >> 26 != 0x03 {
                continue;
            }
            let site_pc = image.va_start.wrapping_add((index * 4) as u32);
            let target = (site_pc.wrapping_add(4) & 0xf000_0000) | ((word & 0x03ff_ffff) << 2);
            for target_image in target_images(images, image_index, image, target) {
                corroborated_raw_roots
                    .entry(BankAddr::new(&target_image.bank, target))
                    .or_default()
                    .insert(site_pc);
            }
        }
        for (target, sites) in &corroborated_raw_roots {
            let target_has_boundary = images.iter().any(|target_image| {
                target_image.bank == target.bank
                    && is_structural_entry_boundary(target_image, target.pc)
            });
            if target.bank == image.bank && (sites.len() >= 2 || target_has_boundary) {
                roots.insert(target.pc);
            }
        }
        if roots.is_empty() {
            continue;
        }

        let closure = build_cfg_value_set_closed(
            &image.bank,
            &image.bytes,
            image.va_start,
            &roots.into_iter().collect::<Vec<_>>(),
        );
        indirect_facts.extend(closure.indirect.iter().map(|resolution| {
            Fact::IndirectTransferAnalysis {
                site: BankAddr::new(&image.bank, resolution.site_pc),
                via_call: resolution.via_call,
                state: match resolution.state {
                    IndirectProofState::Exhaustive => IndirectTransferState::Exhaustive,
                    IndirectProofState::Bounded => IndirectTransferState::Bounded,
                    IndirectProofState::Open => IndirectTransferState::Open,
                },
                kind: resolution.kind.map(|kind| match kind {
                    IndirectResolutionKind::Constant => IndirectTransferKind::Constant,
                    IndirectResolutionKind::MemoryValueSet => IndirectTransferKind::MemoryValueSet,
                    IndirectResolutionKind::JumpTable => IndirectTransferKind::JumpTable,
                }),
                targets: resolution.targets.clone(),
                memory_sources: resolution.memory_sources.clone(),
            }
        }));
        for &(site_pc, target) in &closure.cfg.direct_calls {
            let mut target_images = target_images(images, image_index, image, target);
            if target_images.is_empty() && image.bank != crate::banks::BOOT_BANK {
                target_images = initial_copy_leaf_targets(images, target);
            }
            for target_image in target_images {
                claims.push(ProviderClaim {
                    target: BankAddr::new(&target_image.bank, target),
                    detector: CandidateDetector::JalTarget,
                    evidence: FunctionEntryEvidence::DirectJal {
                        call_site: BankAddr::new(&image.bank, site_pc),
                    },
                    proposed_state: ProofState::Candidate,
                });
            }
        }

        // A raw `jal` word outside the reachable closure is not enough: it
        // may be embedded data. Two distinct call sites independently naming
        // the same bank-qualified target are corroborating evidence and
        // restore frameless/unseeded callees without reopening the one-word
        // data false-positive class.
        let mut raw_calls: BTreeMap<BankAddr, BTreeSet<u32>> = BTreeMap::new();
        for (index, bytes) in image.bytes.chunks_exact(4).enumerate() {
            let word = u32::from_be_bytes(bytes.try_into().unwrap());
            if word >> 26 != 0x03 {
                continue;
            }
            let site_pc = image.va_start.wrapping_add((index * 4) as u32);
            let target = (site_pc.wrapping_add(4) & 0xf000_0000) | ((word & 0x03ff_ffff) << 2);
            for target_image in target_images(images, image_index, image, target) {
                raw_calls
                    .entry(BankAddr::new(&target_image.bank, target))
                    .or_default()
                    .insert(site_pc);
            }
        }
        for (target, sites) in raw_calls {
            let target_has_boundary = images.iter().any(|target_image| {
                target_image.bank == target.bank
                    && is_structural_entry_boundary(target_image, target.pc)
            });
            let boot_is_only_image = image.bank == crate::banks::BOOT_BANK && images.len() == 1;
            if !boot_is_only_image && sites.len() < 2 && !target_has_boundary {
                continue;
            }
            for site_pc in sites {
                claims.push(ProviderClaim {
                    target: target.clone(),
                    detector: CandidateDetector::JalTarget,
                    evidence: FunctionEntryEvidence::DirectJal {
                        call_site: BankAddr::new(&image.bank, site_pc),
                    },
                    proposed_state: ProofState::Candidate,
                });
            }
        }

        for resolution in closure.indirect.iter().filter(|resolution| {
            resolution.via_call && resolution.state == IndirectProofState::Exhaustive
        }) {
            let Some(kind) = resolution.kind.map(|kind| match kind {
                IndirectResolutionKind::Constant => IndirectCallEvidenceKind::Constant,
                IndirectResolutionKind::MemoryValueSet => IndirectCallEvidenceKind::MemoryValueSet,
                IndirectResolutionKind::JumpTable => IndirectCallEvidenceKind::JumpTable,
            }) else {
                continue;
            };
            for &target in &resolution.targets {
                for target_image in target_images(images, image_index, image, target) {
                    claims.push(ProviderClaim {
                        target: BankAddr::new(&target_image.bank, target),
                        detector: CandidateDetector::IndirectCallTarget,
                        evidence: FunctionEntryEvidence::ExhaustiveIndirectCall {
                            call_site: BankAddr::new(&image.bank, resolution.site_pc),
                            kind,
                            memory_sources: resolution
                                .memory_sources
                                .iter()
                                .map(|address| BankAddr::new(&image.bank, *address))
                                .collect(),
                        },
                        proposed_state: ProofState::Candidate,
                    });
                }
            }
        }

        // Retain the original bounded straight-line HI/LO proof for sites
        // outside candidate-root reachability. The multi-block value-set
        // pass subsumes reachable sites; deterministic merge deduplicates
        // the overlap by target + evidence.
        for resolved in resolve_linear_jalr_sites(&image.bytes, image.va_start) {
            for target_image in target_images(images, image_index, image, resolved.target) {
                claims.push(ProviderClaim {
                    target: BankAddr::new(&target_image.bank, resolved.target),
                    detector: CandidateDetector::IndirectCallTarget,
                    evidence: FunctionEntryEvidence::ExhaustiveIndirectCall {
                        call_site: BankAddr::new(&image.bank, resolved.site_pc),
                        kind: IndirectCallEvidenceKind::Constant,
                        memory_sources: Vec::new(),
                    },
                    proposed_state: ProofState::Candidate,
                });
            }
        }
    }
    (claims, indirect_facts)
}

/// Candidate prologues are excellent function-entry evidence but can also be
/// stack adjustments inside a larger function. CFG traversal uses only the
/// subset that begins the image or immediately follows a delay-slot-bearing
/// terminal transfer. The full prologue candidate set is still reported; this
/// filter only prevents an interior adjustment from authorizing arbitrary
/// downstream words as call instructions.
fn is_structural_entry_boundary(image: &LoadImage, pc: u32) -> bool {
    let Some(offset) = pc.checked_sub(image.va_start).map(|offset| offset as usize) else {
        return false;
    };
    if offset == 0 {
        return true;
    }
    let Some(transfer_offset) = offset.checked_sub(8) else {
        return false;
    };
    let Some(bytes) = image.bytes.get(transfer_offset..transfer_offset + 4) else {
        return false;
    };
    let word = u32::from_be_bytes(bytes.try_into().unwrap());
    let opcode = word >> 26;
    opcode == 0x02 || (opcode == 0 && matches!(word & 0x3f, 0x08 | 0x0c | 0x0d))
}

fn initial_copy_leaf_targets(images: &[LoadImage], target: u32) -> Vec<&LoadImage> {
    images
        .iter()
        .filter(|image| image.bank == crate::banks::BOOT_BANK)
        .filter(|image| is_structural_entry_boundary(image, target))
        .filter(|image| {
            let Some(offset) = target
                .checked_sub(image.va_start)
                .map(|offset| offset as usize)
            else {
                return false;
            };
            let words = image
                .bytes
                .get(offset..)
                .unwrap_or_default()
                .chunks_exact(4)
                .take(32);
            for (index, bytes) in words.enumerate() {
                let word = u32::from_be_bytes(bytes.try_into().unwrap());
                if index == 0 && word == 0 {
                    return false;
                }
                if word == 0x03e0_0008 {
                    return true;
                }
                if is_call(word)
                    || is_control_transfer(word)
                    || is_unconditional_transfer_or_trap(word)
                {
                    return false;
                }
            }
            false
        })
        .collect()
}

/// A call whose target lies inside its source load image stays bank-local.
/// Cross-image calls require an independently discovered non-boot mapping.
/// IPL3's one-megabyte initial copy is activation evidence for boot, not proof
/// that every byte remains the owner after later DMA loads; assigning an
/// overlay's call to that physical prefix would fabricate identity when a
/// resident code image occupying the same VA has not yet been discovered.
fn target_images<'a>(
    images: &'a [LoadImage],
    image_index: &LoadImageIndex,
    source: &'a LoadImage,
    target: u32,
) -> Vec<&'a LoadImage> {
    let contains_backed_target = |image: &&LoadImage| {
        let byte_end = image.va_start.wrapping_add(image.bytes.len() as u32);
        target >= image.va_start && target < image.va_end && target < byte_end
    };
    if contains_backed_target(&source) {
        return vec![source];
    }
    image_index
        .containing(images, target)
        .into_iter()
        .filter(|candidate| {
            candidate.bank != crate::banks::BOOT_BANK || candidate.bank == source.bank
        })
        .collect()
}

fn detect_prologues(images: &[LoadImage]) -> Vec<ProviderClaim> {
    let mut claims = Vec::new();
    for image in images {
        let words: Vec<u32> = image
            .bytes
            .chunks_exact(4)
            .map(|bytes| u32::from_be_bytes(bytes.try_into().unwrap()))
            .collect();
        let incoming = direct_control_targets(&words, image.va_start);
        for (index, &word) in words.iter().enumerate() {
            let Some(frame_size) = stack_allocation(word) else {
                continue;
            };
            let entry_index = prologue_entry_index(&words, index, image.va_start, &incoming);
            let entry_pc = image.va_start.wrapping_add((entry_index * 4) as u32);
            let stack_adjust_pc = image.va_start.wrapping_add((index * 4) as u32);

            if let Some(save_index) = find_ra_save(&words, index, frame_size) {
                claims.push(ProviderClaim {
                    target: BankAddr::new(&image.bank, entry_pc),
                    detector: CandidateDetector::ProloguePattern,
                    evidence: FunctionEntryEvidence::Prologue {
                        stack_adjust: BankAddr::new(&image.bank, stack_adjust_pc),
                        frame_size,
                        pattern: ProloguePattern::SavesReturnAddress,
                        corroborating_site: BankAddr::new(
                            &image.bank,
                            image.va_start.wrapping_add((save_index * 4) as u32),
                        ),
                    },
                    proposed_state: ProofState::Candidate,
                });
                continue;
            }

            if let Some(return_index) = find_leaf_return(&words, index, frame_size) {
                claims.push(ProviderClaim {
                    target: BankAddr::new(&image.bank, entry_pc),
                    detector: CandidateDetector::ProloguePattern,
                    evidence: FunctionEntryEvidence::Prologue {
                        stack_adjust: BankAddr::new(&image.bank, stack_adjust_pc),
                        frame_size,
                        pattern: ProloguePattern::LeafWithMatchedRestore,
                        corroborating_site: BankAddr::new(
                            &image.bank,
                            image.va_start.wrapping_add((return_index * 4) as u32),
                        ),
                    },
                    proposed_state: ProofState::Candidate,
                });
            }
        }
    }
    claims
}

const MAX_PROLOGUE_PREFIX_WORDS: usize = 3;

/// Recover a short non-control setup prefix before a recognized stack
/// prologue. This only relocates candidate evidence to an independently
/// structural boundary; it does not make the entry authoritative.
fn prologue_entry_index(
    words: &[u32],
    stack_adjust_index: usize,
    va_start: u32,
    incoming: &BTreeSet<u32>,
) -> usize {
    let max_rewind = stack_adjust_index.min(MAX_PROLOGUE_PREFIX_WORDS);
    for rewind in (1..=max_rewind).rev() {
        let entry_index = stack_adjust_index - rewind;
        if !plausible_function_boundary(words, entry_index) {
            continue;
        }
        let prefix = &words[entry_index..stack_adjust_index];
        if !prefix.iter().all(|&word| {
            word != 0
                && matches!(classify_control(word), ControlOp::Plain)
                && !writes_stack_pointer(word)
        }) {
            continue;
        }
        let has_interior_entry = (entry_index + 1..=stack_adjust_index)
            .any(|index| incoming.contains(&va_start.wrapping_add((index as u32).wrapping_mul(4))));
        if !has_interior_entry {
            return entry_index;
        }
    }
    stack_adjust_index
}

fn writes_stack_pointer(word: u32) -> bool {
    const SP: u32 = 29;
    match word >> 26 {
        0 => ((word >> 11) & 0x1f) == SP,
        3 => false,
        8..=15 | 24..=27 | 32..=39 | 48..=55 => ((word >> 16) & 0x1f) == SP,
        // Coprocessor-to-GPR transfers use this field; treating all
        // coprocessor opcodes alike is conservative for a three-word prefix.
        16..=19 => ((word >> 16) & 0x1f) == SP,
        _ => false,
    }
}

const MAX_ARGUMENT_HOME_SPILL_LEAF_WORDS: usize = 96;
const JR_RA: u32 = 0x03e0_0008;

fn argument_home_slot(word: u32) -> Option<u8> {
    if (word >> 26) != 0x2b || ((word >> 21) & 0x1f) != 29 {
        return None;
    }
    let register = ((word >> 16) & 0x1f) as u8;
    let argument_index = register.checked_sub(4)?;
    if argument_index > 3 || (word & 0xffff) != u32::from(argument_index) * 4 {
        return None;
    }
    Some(argument_index)
}

fn direct_control_targets(words: &[u32], va_start: u32) -> BTreeSet<u32> {
    let mut targets = BTreeSet::new();
    for (index, &word) in words.iter().enumerate() {
        let pc = va_start.wrapping_add((index as u32).wrapping_mul(4));
        let target = match classify_control(word) {
            ControlOp::J { target } | ControlOp::Jal { target } => Some(region_target(pc, target)),
            ControlOp::UnconditionalBranch { target }
            | ControlOp::Branch { target, .. }
            | ControlOp::BranchLikely { target, .. } => Some(
                pc.wrapping_add(4)
                    .wrapping_add((target as i32).wrapping_mul(4) as u32),
            ),
            _ => None,
        };
        if let Some(target) = target {
            targets.insert(target);
        }
    }
    targets
}

fn bounded_argument_home_leaf_return(words: &[u32], entry: usize) -> Option<usize> {
    let end = words
        .len()
        .min(entry.checked_add(MAX_ARGUMENT_HOME_SPILL_LEAF_WORDS)?);
    for index in entry + 1..end {
        let word = words[index];
        if word == JR_RA {
            let delay_index = index.checked_add(1)?;
            if delay_index >= end
                || !matches!(classify_control(words[delay_index]), ControlOp::Plain)
            {
                return None;
            }
            return Some(index);
        }
        if !matches!(classify_control(word), ControlOp::Plain) {
            return None;
        }
    }
    None
}

fn detect_argument_home_spill_leaves(images: &[LoadImage]) -> Vec<ProviderClaim> {
    let mut claims = BTreeSet::new();
    for image in images {
        if !image.va_start.is_multiple_of(4) {
            continue;
        }
        let words: Vec<u32> = image
            .bytes
            .chunks_exact(4)
            .map(|bytes| u32::from_be_bytes(bytes.try_into().expect("four-byte chunk")))
            .collect();
        let incoming = direct_control_targets(&words, image.va_start);
        for index in 2..words.len() {
            let entry_pc = image.va_start.wrapping_add((index as u32).wrapping_mul(4));
            if words[index - 2] != JR_RA
                || !matches!(classify_control(words[index - 1]), ControlOp::Plain)
                || incoming.contains(&entry_pc)
            {
                continue;
            }
            let Some(argument_index) = argument_home_slot(words[index]) else {
                continue;
            };
            let Some(return_index) = bounded_argument_home_leaf_return(&words, index) else {
                continue;
            };
            claims.insert(ProviderClaim {
                target: BankAddr::new(&image.bank, entry_pc),
                detector: CandidateDetector::ArgumentHomeSpillLeaf,
                evidence: FunctionEntryEvidence::ArgumentHomeSpillLeaf {
                    predecessor_return: BankAddr::new(
                        &image.bank,
                        image
                            .va_start
                            .wrapping_add(((index - 2) as u32).wrapping_mul(4)),
                    ),
                    spill_site: BankAddr::new(&image.bank, entry_pc),
                    argument_index,
                    return_site: BankAddr::new(
                        &image.bank,
                        image
                            .va_start
                            .wrapping_add((return_index as u32).wrapping_mul(4)),
                    ),
                },
                proposed_state: ProofState::Candidate,
            });
        }
    }
    claims.into_iter().collect()
}

fn detect_table_entries(
    images: &[LoadImage],
    entries: &[(BankAddr, u32, BankAddr, ProofState)],
) -> Vec<ProviderClaim> {
    entries
        .iter()
        .map(|(table, index, target, state)| {
            let target_is_in_bank = images.iter().any(|image| {
                image.bank == target.bank
                    && target.pc >= image.va_start
                    && target.pc < image.va_end
                    && (target.pc - image.va_start).is_multiple_of(4)
            });
            let proposed_state = if target_is_in_bank {
                *state
            } else if matches!(
                state,
                ProofState::Candidate | ProofState::Supported | ProofState::Proven
            ) {
                ProofState::Rejected
            } else {
                *state
            };
            ProviderClaim {
                target: target.clone(),
                detector: CandidateDetector::TableDerived,
                evidence: FunctionEntryEvidence::TableEntry {
                    table: table.clone(),
                    index: *index,
                },
                proposed_state,
            }
        })
        .collect()
}

/// Candidate-only recognition of dense or fixed-stride arrays whose selected
/// fields all name plausible in-image function boundaries. Pattern evidence
/// is useful for prioritizing callback analysis, but it does not prove that a
/// reachable consumer invokes the table or that its index domain is closed.
fn detect_handler_table_entries(
    bank: &str,
    va_start: u32,
    va_end: u32,
    bytes: &[u8],
) -> Vec<ProviderClaim> {
    let mut claims = Vec::new();
    let words: Vec<u32> = bytes
        .chunks_exact(4)
        .map(|word| u32::from_be_bytes(word.try_into().unwrap()))
        .collect();
    for candidate in
        detect_handler_table_candidates(&words, &words, va_start, va_end, HANDLER_TABLE_MIN_RUN)
    {
        let address_at = |word_index: usize| {
            u32::try_from(word_index)
                .ok()
                .and_then(|index| index.checked_mul(4))
                .and_then(|offset| va_start.checked_add(offset))
        };
        let (Some(table_base), Some(source_slot)) = (
            address_at(candidate.table_base_word_index),
            address_at(candidate.source_slot_word_index),
        ) else {
            continue;
        };
        let (Ok(slot_ordinal), Ok(stride_words), Ok(run_length)) = (
            u32::try_from(candidate.slot_ordinal),
            u8::try_from(candidate.stride_words),
            u32::try_from(candidate.run_length),
        ) else {
            continue;
        };
        claims.push(ProviderClaim {
            target: BankAddr::new(bank, candidate.target_va),
            detector: CandidateDetector::TableDerived,
            evidence: FunctionEntryEvidence::HandlerTablePointer {
                table_base: BankAddr::new(bank, table_base),
                source_slot: BankAddr::new(bank, source_slot),
                slot_ordinal,
                stride_words,
                run_length,
            },
            proposed_state: ProofState::Candidate,
        });
    }
    claims
}

fn stack_allocation(word: u32) -> Option<u32> {
    let opcode = word >> 26;
    let rs = (word >> 21) & 0x1f;
    let rt = (word >> 16) & 0x1f;
    let immediate = (word & 0xffff) as i16;
    if !matches!(opcode, 0x09 | 0x19) || rs != 29 || rt != 29 || immediate >= 0 {
        return None;
    }
    let frame_size = (-(immediate as i32)) as u32;
    (frame_size != 0 && frame_size.is_multiple_of(8)).then_some(frame_size)
}

fn find_ra_save(words: &[u32], prologue_index: usize, frame_size: u32) -> Option<usize> {
    let end = words.len().min(prologue_index.saturating_add(9));
    for (index, &word) in words.iter().enumerate().take(end).skip(prologue_index + 1) {
        if is_sw_ra_in_frame(word, frame_size) {
            return Some(index);
        }
        if is_control_transfer(word) {
            break;
        }
    }
    None
}

fn find_leaf_return(words: &[u32], prologue_index: usize, frame_size: u32) -> Option<usize> {
    let end = words.len().min(prologue_index.saturating_add(97));
    let restore = |word: u32| {
        matches!(word >> 26, 0x09 | 0x19)
            && ((word >> 21) & 0x1f) == 29
            && ((word >> 16) & 0x1f) == 29
            && (word & 0xffff) as i16 as i32 == frame_size as i32
    };

    for index in prologue_index + 1..end {
        let word = words[index];
        if is_call(word) || is_sw_ra_in_frame(word, frame_size) {
            return None;
        }
        if word == 0x03e0_0008 {
            let before_restores = index
                .checked_sub(1)
                .is_some_and(|before| restore(words[before]));
            let delay_restores = words.get(index + 1).is_some_and(|&delay| restore(delay));
            return (before_restores || delay_restores).then_some(index);
        }
        if is_unconditional_transfer_or_trap(word) {
            return None;
        }
    }
    None
}

fn is_sw_ra_in_frame(word: u32, frame_size: u32) -> bool {
    let offset = (word & 0xffff) as i16 as i32;
    (word >> 26) == 0x2b
        && ((word >> 21) & 0x1f) == 29
        && ((word >> 16) & 0x1f) == 31
        && offset >= 0
        && (offset as u32) < frame_size
}

fn is_call(word: u32) -> bool {
    let opcode = word >> 26;
    opcode == 0x03
        || (opcode == 0 && (word & 0x3f) == 0x09)
        || (opcode == 0x01 && matches!((word >> 16) & 0x1f, 0x10..=0x13))
}

fn is_control_transfer(word: u32) -> bool {
    let opcode = word >> 26;
    matches!(opcode, 0x01..=0x07 | 0x14..=0x17)
        || (opcode == 0 && matches!(word & 0x3f, 0x08 | 0x09 | 0x0c | 0x0d))
        || (opcode == 0x11 && ((word >> 21) & 0x1f) == 0x08)
}

fn is_unconditional_transfer_or_trap(word: u32) -> bool {
    let opcode = word >> 26;
    matches!(opcode, 0x02 | 0x03)
        || (opcode == 0 && matches!(word & 0x3f, 0x08 | 0x09 | 0x0c | 0x0d))
}

fn merge_claims(db: &mut FactDb, claims: &[ProviderClaim]) -> Result<HarvestReport, HarvestError> {
    for claim in claims {
        db.insert(Fact::FunctionEntryClaim {
            target: claim.target.clone(),
            detector: claim.detector,
            evidence: claim.evidence.clone(),
            proposed_state: claim.proposed_state,
        });
    }

    let mut grouped: BTreeMap<BankAddr, Vec<(usize, CandidateDetector, ProofState)>> =
        BTreeMap::new();
    for (index, fact) in db.facts().iter().enumerate() {
        let Fact::FunctionEntryClaim {
            target,
            detector,
            proposed_state,
            ..
        } = fact
        else {
            continue;
        };
        grouped
            .entry(target.clone())
            .or_default()
            .push((index, *detector, *proposed_state));
    }

    let mut entries = Vec::with_capacity(grouped.len());
    for (target, evidence) in grouped {
        let state = match db.conclusion(&function_entry_subject(&target)) {
            Some(existing) => merge_existing_state(existing.state, merged_state(&evidence)),
            None => merged_state(&evidence),
        };
        let evidence_indices: Vec<usize> = evidence.iter().map(|(index, _, _)| *index).collect();
        let detectors: BTreeSet<CandidateDetector> =
            evidence.iter().map(|(_, detector, _)| *detector).collect();
        db.conclude(
            function_entry_subject(&target),
            state,
            evidence_indices.clone(),
            "phase3_deterministic_candidate_merge",
        )?;
        entries.push(HarvestedEntry {
            target,
            state,
            detectors,
            evidence_indices,
        });
    }

    Ok(HarvestReport {
        entries,
        claim_count: claims.len(),
    })
}

fn merged_state(evidence: &[(usize, CandidateDetector, ProofState)]) -> ProofState {
    let has_positive = evidence.iter().any(|(_, _, state)| {
        matches!(
            state,
            ProofState::Candidate | ProofState::Supported | ProofState::Proven
        )
    });
    let has_negative = evidence
        .iter()
        .any(|(_, _, state)| *state == ProofState::Rejected);
    if evidence
        .iter()
        .any(|(_, _, state)| *state == ProofState::Conflict)
        || (has_positive && has_negative)
    {
        return ProofState::Conflict;
    }
    if evidence
        .iter()
        .any(|(_, _, state)| *state == ProofState::Proven)
    {
        return ProofState::Proven;
    }
    if has_positive {
        let positive_detectors: BTreeSet<CandidateDetector> = evidence
            .iter()
            .filter(|(_, _, state)| {
                matches!(
                    state,
                    ProofState::Candidate | ProofState::Supported | ProofState::Proven
                )
            })
            .map(|(_, detector, _)| *detector)
            .collect();
        if positive_detectors.len() > 1
            || evidence
                .iter()
                .any(|(_, _, state)| *state == ProofState::Supported)
        {
            return ProofState::Supported;
        }
        return ProofState::Candidate;
    }
    if has_negative {
        return ProofState::Rejected;
    }
    ProofState::Open
}

fn merge_existing_state(existing: ProofState, incoming: ProofState) -> ProofState {
    let positive = |state| {
        matches!(
            state,
            ProofState::Candidate | ProofState::Supported | ProofState::Proven
        )
    };
    if existing == ProofState::Conflict || incoming == ProofState::Conflict {
        return ProofState::Conflict;
    }
    if (existing == ProofState::Rejected && positive(incoming))
        || (incoming == ProofState::Rejected && positive(existing))
    {
        return ProofState::Conflict;
    }
    if existing == ProofState::Proven || incoming == ProofState::Proven {
        return ProofState::Proven;
    }
    if existing == ProofState::Supported || incoming == ProofState::Supported {
        return ProofState::Supported;
    }
    if existing == ProofState::Candidate || incoming == ProofState::Candidate {
        return ProofState::Candidate;
    }
    if existing == ProofState::Rejected || incoming == ProofState::Rejected {
        return ProofState::Rejected;
    }
    ProofState::Open
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facts::{
        Fact, OverlayRelocationKind, OverlayRelocationSection, OverlayRelocationValueEvidence,
    };
    use crate::rom::normalize;

    const NOP: u32 = 0;
    const JR_RA: u32 = 0x03e0_0008;

    fn rom_with_words(words: &[u32]) -> NormalizedRom {
        let mut bytes = vec![0u8; 0x1000 + words.len() * 4];
        bytes[0..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
        bytes[8..12].copy_from_slice(&0x8000_0400u32.to_be_bytes());
        bytes[0x20..0x24].copy_from_slice(b"TEST");
        bytes[0x3b..0x3f].copy_from_slice(b"CTSE");
        for (index, word) in words.iter().enumerate() {
            let offset = 0x1000 + index * 4;
            bytes[offset..offset + 4].copy_from_slice(&word.to_be_bytes());
        }
        normalize(&bytes).unwrap()
    }

    fn mapped_db(rom: &NormalizedRom) -> FactDb {
        let mut db = FactDb::new();
        let mapping = db.insert(Fact::RomMapping {
            bank: "boot".into(),
            rom_space: crate::facts::RomAddressSpace::Physical,
            rom_start: 0x1000,
            rom_end: rom.len() as u32,
            va_start: 0x8000_0400,
            va_end: 0x8000_0400 + (rom.len() as u32 - 0x1000),
        });
        db.conclude("bank:boot", ProofState::Proven, vec![mapping], "test")
            .unwrap();
        db
    }

    fn rom_with_overlay_data_relocation(target: u32) -> NormalizedRom {
        fn push_word(bytes: &mut Vec<u8>, word: u32) {
            bytes.extend_from_slice(&word.to_be_bytes());
        }

        let mut bytes = vec![0u8; 0x1000];
        bytes[0..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
        bytes[8..12].copy_from_slice(&0x8000_0400u32.to_be_bytes());
        bytes[0x20..0x24].copy_from_slice(b"TEST");
        bytes[0x3b..0x3f].copy_from_slice(b"CTSE");
        push_word(&mut bytes, NOP);
        push_word(&mut bytes, NOP);
        push_word(&mut bytes, JR_RA);
        push_word(&mut bytes, NOP);
        push_word(&mut bytes, target);
        let relocation_start = bytes.len();
        push_word(&mut bytes, 16);
        push_word(&mut bytes, 4);
        push_word(&mut bytes, 0);
        push_word(&mut bytes, 0);
        push_word(&mut bytes, 1);
        push_word(&mut bytes, (2 << 30) | (2 << 24));
        push_word(&mut bytes, 0);
        let relocation_size = bytes.len() - relocation_start + 4;
        push_word(&mut bytes, relocation_size as u32);
        normalize(&bytes).unwrap()
    }

    fn synthetic_image(words: &[u32], va_start: u32) -> LoadImage {
        LoadImage {
            bank: "synthetic".into(),
            rom_start: 0,
            va_start,
            va_end: va_start + (words.len() as u32) * 4,
            bytes: words.iter().flat_map(|word| word.to_be_bytes()).collect(),
        }
    }

    fn argument_home_spill(argument_index: u8) -> u32 {
        0xac00_0000
            | (29 << 21)
            | (u32::from(argument_index + 4) << 16)
            | (u32::from(argument_index) * 4)
    }

    #[test]
    fn only_elf_entry_replaces_the_boot_mapping_harvest_root() {
        let jalr_t9 = 0x0320_f809;
        let rom = rom_with_words(&[jalr_t9, NOP, JR_RA, NOP]);
        for evidence in [
            FunctionEntryEvidence::RomHeaderEntrypoint,
            FunctionEntryEvidence::DeterministicBootCaptureEntry {
                physical_address: 0x408,
            },
            FunctionEntryEvidence::ElfEntrypoint { elf_offset: 0x1000 },
        ] {
            let mut db = mapped_db(&rom);
            let target = BankAddr::new(crate::banks::BOOT_BANK, 0x8000_0408);
            let claim = db.insert(Fact::FunctionEntryClaim {
                target: target.clone(),
                detector: CandidateDetector::HardwareEntrypoint,
                evidence: evidence.clone(),
                proposed_state: ProofState::Proven,
            });
            db.conclude(
                function_entry_subject(&target),
                ProofState::Proven,
                vec![claim],
                "test",
            )
            .unwrap();
            harvest_discovered_candidates(&rom, &mut db).unwrap();
            let found = db.facts().iter().any(|fact| {
                matches!(
                    fact,
                    Fact::IndirectTransferAnalysis { site, via_call: true, .. }
                        if site.pc == 0x8000_0400
                )
            });
            assert_eq!(
                found,
                !matches!(evidence, FunctionEntryEvidence::ElfEntrypoint { .. }),
                "{evidence:?}"
            );
        }
    }

    #[test]
    fn jal_and_resolved_jalr_targets_keep_call_site_evidence() {
        let direct_target = 0x8000_0440u32;
        let jal = 0x0c00_0000 | ((direct_target >> 2) & 0x03ff_ffff);
        let lui_t9 = 0x3c19_8000u32;
        let addiu_t9 = 0x2739_0448u32;
        let jalr_t9 = (25u32 << 21) | (31u32 << 11) | 0x09;
        let mut words = vec![jal, NOP, lui_t9, addiu_t9, jalr_t9, NOP];
        words.resize(20, NOP);
        let rom = rom_with_words(&words);
        let mut db = mapped_db(&rom);
        let report = harvest_discovered_candidates(&rom, &mut db).unwrap();

        assert!(report.entries.iter().any(|entry| {
            entry.target == BankAddr::new("boot", direct_target)
                && entry.detectors.contains(&CandidateDetector::JalTarget)
        }));
        assert!(report.entries.iter().any(|entry| {
            entry.target == BankAddr::new("boot", 0x8000_0448)
                && entry
                    .detectors
                    .contains(&CandidateDetector::IndirectCallTarget)
        }));
        assert!(db.facts().iter().any(|fact| matches!(
            fact,
            Fact::FunctionEntryClaim {
                evidence: FunctionEntryEvidence::DirectJal { call_site },
                ..
            } if call_site.pc == 0x8000_0400
        )));
        assert!(db.facts().iter().any(|fact| matches!(
            fact,
            Fact::FunctionEntryClaim {
                evidence: FunctionEntryEvidence::ExhaustiveIndirectCall { call_site, .. },
                ..
            } if call_site.pc == 0x8000_0410
        )));
        assert!(db.facts().iter().any(|fact| matches!(
            fact,
            Fact::IndirectTransferAnalysis {
                site,
                state: IndirectTransferState::Exhaustive,
                via_call: true,
                ..
            } if site.pc == 0x8000_0410
        )));
    }

    #[test]
    fn overlay_data_relocation_enters_fact_db_without_becoming_a_function_root() {
        let target = 0x8123_4560;
        let rom = rom_with_overlay_data_relocation(target);
        let mut db = mapped_db(&rom);
        harvest_discovered_candidates(&rom, &mut db).unwrap();

        assert!(db.facts().iter().any(|fact| matches!(
            fact,
            Fact::OverlayRelocation {
                site,
                section: OverlayRelocationSection::Data,
                kind: OverlayRelocationKind::Mips32,
                value_evidence: OverlayRelocationValueEvidence::StoredWord,
                unrelocated_value: recorded,
            } if site == &BankAddr::new("boot", 0x8000_0410) && *recorded == target
        )));
        assert!(!db.facts().iter().any(|fact| matches!(
            fact,
            Fact::FunctionEntryClaim { target: entry, .. } if entry.pc == target
        )));
    }

    #[test]
    fn classic_and_leaf_prologues_are_distinct_weaker_candidates() {
        let addiu_sp_m20 = 0x27bd_ffe0u32;
        let sw_ra_1c_sp = 0xafbf_001cu32;
        let addiu_sp_p20 = 0x27bd_0020u32;
        let words = [
            addiu_sp_m20,
            sw_ra_1c_sp,
            JR_RA,
            NOP,
            addiu_sp_m20,
            NOP,
            JR_RA,
            addiu_sp_p20,
        ];
        let rom = rom_with_words(&words);
        let mut db = mapped_db(&rom);
        let report = harvest_discovered_candidates(&rom, &mut db).unwrap();

        let prologues: Vec<_> = report
            .entries
            .iter()
            .filter(|entry| {
                entry
                    .detectors
                    .contains(&CandidateDetector::ProloguePattern)
            })
            .collect();
        assert_eq!(prologues.len(), 2);
        assert!(prologues
            .iter()
            .all(|entry| entry.state == ProofState::Candidate));
        assert!(db.facts().iter().any(|fact| matches!(
            fact,
            Fact::FunctionEntryClaim {
                evidence: FunctionEntryEvidence::Prologue {
                    pattern: ProloguePattern::LeafWithMatchedRestore,
                    ..
                },
                ..
            }
        )));
    }

    #[test]
    fn prologue_prefix_rewind_accepts_one_to_three_plain_setup_words() {
        let jr_ra = 0x03e0_0008;
        let lui_t0 = 0x3c08_8000;
        let ori_t0 = 0x3508_1234;
        let lw_t1 = 0x8d09_0000;
        let addiu_sp_m20 = 0x27bd_ffe0;

        for prefix in [
            vec![lui_t0],
            vec![lui_t0, ori_t0],
            vec![lui_t0, ori_t0, lw_t1],
        ] {
            let mut words = vec![jr_ra, NOP];
            let expected = words.len();
            words.extend(prefix);
            let stack_adjust = words.len();
            words.push(addiu_sp_m20);
            let incoming = direct_control_targets(&words, 0x8000_0000);
            assert_eq!(
                prologue_entry_index(&words, stack_adjust, 0x8000_0000, &incoming),
                expected
            );
        }
    }

    #[test]
    fn prologue_prefix_rewind_requires_a_safe_unambiguous_boundary() {
        let addiu_sp_m20 = 0x27bd_ffe0;
        let lui_t0 = 0x3c08_8000;
        let mut incoming = BTreeSet::new();

        let no_boundary = [lui_t0, 0x3508_1234, addiu_sp_m20];
        assert_eq!(
            prologue_entry_index(&no_boundary, 2, 0x8000_0000, &incoming),
            0,
            "the image base is itself a valid boundary"
        );

        let control_prefix = [JR_RA, NOP, 0x1000_0000, addiu_sp_m20];
        assert_eq!(
            prologue_entry_index(&control_prefix, 3, 0x8000_0000, &incoming),
            3
        );

        let zero_prefix = [JR_RA, NOP, NOP, addiu_sp_m20];
        assert_eq!(
            prologue_entry_index(&zero_prefix, 3, 0x8000_0000, &incoming),
            3
        );

        let sp_write_prefix = [JR_RA, NOP, 0x27bd_fff0, addiu_sp_m20];
        assert_eq!(
            prologue_entry_index(&sp_write_prefix, 3, 0x8000_0000, &incoming),
            3
        );

        let targeted_prefix = [JR_RA, NOP, lui_t0, addiu_sp_m20];
        incoming.insert(0x8000_000c);
        assert_eq!(
            prologue_entry_index(&targeted_prefix, 3, 0x8000_0000, &incoming),
            3
        );
    }

    #[test]
    fn prologue_prefix_rewind_is_bounded_to_three_words() {
        let words = [
            JR_RA,
            NOP,
            0x3c08_8000,
            0x3508_1234,
            0x8d09_0000,
            0x2529_0004,
            0x27bd_ffe0,
        ];
        assert_eq!(
            prologue_entry_index(
                &words,
                6,
                0x8000_0000,
                &direct_control_targets(&words, 0x8000_0000)
            ),
            6
        );
    }

    #[test]
    fn argument_home_spill_leaf_accepts_all_canonical_slots_candidate_only() {
        let mut words = vec![JR_RA, NOP];
        for argument in 0..4 {
            words.extend([argument_home_spill(argument), NOP, JR_RA, NOP]);
        }
        let image = synthetic_image(&words, 0x8000_0000);
        let claims = detect_argument_home_spill_leaves(&[image.clone(), image]);
        assert_eq!(claims.len(), 4, "duplicate images must deduplicate");
        assert!(claims.iter().all(|claim| {
            claim.detector == CandidateDetector::ArgumentHomeSpillLeaf
                && claim.proposed_state == ProofState::Candidate
        }));
        assert_eq!(
            claims
                .iter()
                .filter_map(|claim| match &claim.evidence {
                    FunctionEntryEvidence::ArgumentHomeSpillLeaf { argument_index, .. } => {
                        Some(*argument_index)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>(),
            vec![0, 1, 2, 3]
        );
    }

    #[test]
    fn argument_home_spill_leaf_rejects_noncanonical_and_ambiguous_shapes() {
        let jal = 0x0c00_0000;
        let branch_to_entry = 0x1000_0003;
        let invalid = 0x7801_2345;
        let decoys = [
            vec![JR_RA, NOP, 0xafa4_0004, NOP, JR_RA, NOP],
            vec![JR_RA, NOP, 0xaca4_0000, NOP, JR_RA, NOP],
            vec![JR_RA, NOP, argument_home_spill(0), jal, NOP, JR_RA, NOP],
            vec![
                JR_RA,
                NOP,
                argument_home_spill(0),
                0x1000_0001,
                NOP,
                JR_RA,
                NOP,
            ],
            vec![JR_RA, NOP, argument_home_spill(0), 0x0800_0000, NOP],
            vec![JR_RA, NOP, argument_home_spill(0), invalid, JR_RA, NOP],
            vec![JR_RA, NOP, argument_home_spill(0), JR_RA],
            vec![
                branch_to_entry,
                NOP,
                JR_RA,
                NOP,
                argument_home_spill(0),
                NOP,
                JR_RA,
                NOP,
            ],
        ];
        for words in decoys {
            assert!(
                detect_argument_home_spill_leaves(&[synthetic_image(&words, 0x8000_0000)])
                    .is_empty(),
                "decoy unexpectedly admitted: {words:08x?}"
            );
        }
        let true_words = [JR_RA, NOP, argument_home_spill(0), NOP, JR_RA, NOP];
        assert!(
            detect_argument_home_spill_leaves(&[synthetic_image(&true_words, 0x8000_0002,)])
                .is_empty()
        );
    }

    #[test]
    fn argument_home_spill_leaf_bound_includes_return_delay() {
        let mut boundary = vec![JR_RA, NOP, argument_home_spill(0)];
        boundary.extend([NOP; 93]);
        boundary.extend([JR_RA, NOP]);
        assert_eq!(
            detect_argument_home_spill_leaves(&[synthetic_image(&boundary, 0x8000_0000)]).len(),
            1,
            "a 96-word leaf including its return delay slot is within the bound"
        );

        let mut words = vec![JR_RA, NOP, argument_home_spill(0)];
        words.extend([NOP; 94]);
        words.extend([JR_RA, NOP]);
        assert!(
            detect_argument_home_spill_leaves(&[synthetic_image(&words, 0x8000_0000,)]).is_empty()
        );
    }

    #[test]
    fn proven_table_vector_entry_becomes_an_authoritative_candidate_root() {
        let mut words = [NOP; 8];
        words[4] = 0x8000_041c;
        let rom = rom_with_words(&words);
        let mut db = mapped_db(&rom);
        db.record_table_entry(
            BankAddr::new("boot", 0x8000_0410),
            0,
            BankAddr::new("boot", words[4]),
            ProofState::Proven,
            "synthetic_proven_vector",
        )
        .unwrap();
        let report = harvest_discovered_candidates(&rom, &mut db).unwrap();
        let entry = report
            .entries
            .iter()
            .find(|entry| entry.target.pc == 0x8000_041c)
            .unwrap();
        assert_eq!(entry.state, ProofState::Proven);
        assert_eq!(db.proven_function_entries("boot"), vec![0x8000_041c]);
    }

    #[test]
    fn handler_table_pattern_retains_slot_provenance_without_granting_authority() {
        let base = 0x8000_0400u32;
        let words = [
            JR_RA,
            NOP,
            JR_RA,
            NOP,
            JR_RA,
            NOP,
            JR_RA,
            NOP,
            base,
            base + 0x08,
            base + 0x10,
            base + 0x18,
        ];
        let rom = rom_with_words(&words);
        let mut db = mapped_db(&rom);
        let report = harvest_discovered_candidates(&rom, &mut db).unwrap();

        let table_entries: Vec<_> = report
            .entries
            .iter()
            .filter(|entry| entry.detectors.contains(&CandidateDetector::TableDerived))
            .collect();
        assert_eq!(table_entries.len(), 4);
        assert!(table_entries
            .iter()
            .all(|entry| entry.state == ProofState::Candidate));
        assert!(db.proven_function_entries("boot").is_empty());
        assert!(!db
            .facts()
            .iter()
            .any(|fact| matches!(fact, Fact::TableEntry { .. })));

        let evidence: Vec<_> = db
            .facts()
            .iter()
            .filter_map(|fact| match fact {
                Fact::FunctionEntryClaim {
                    evidence:
                        FunctionEntryEvidence::HandlerTablePointer {
                            table_base,
                            source_slot,
                            slot_ordinal,
                            stride_words,
                            run_length,
                        },
                    detector: CandidateDetector::TableDerived,
                    proposed_state: ProofState::Candidate,
                    ..
                } => Some((
                    table_base.pc,
                    source_slot.pc,
                    *slot_ordinal,
                    *stride_words,
                    *run_length,
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            evidence,
            [
                (base + 0x20, base + 0x20, 0, 1, 4),
                (base + 0x20, base + 0x24, 1, 1, 4),
                (base + 0x20, base + 0x28, 2, 1, 4),
                (base + 0x20, base + 0x2c, 3, 1, 4),
            ]
        );
    }

    #[test]
    fn incompatible_provider_states_merge_to_conflict() {
        let target = BankAddr::new("boot", 0x8000_0400);
        let evidence = vec![
            (0, CandidateDetector::JalTarget, ProofState::Candidate),
            (1, CandidateDetector::TableDerived, ProofState::Rejected),
        ];
        assert_eq!(merged_state(&evidence), ProofState::Conflict);

        let positive = vec![
            (0, CandidateDetector::JalTarget, ProofState::Candidate),
            (1, CandidateDetector::ProloguePattern, ProofState::Candidate),
        ];
        assert_eq!(merged_state(&positive), ProofState::Supported);
        assert_eq!(function_entry_subject(&target), "fn:boot:0x80000400");
        assert_eq!(
            merge_existing_state(ProofState::Proven, ProofState::Candidate),
            ProofState::Proven
        );
        assert_eq!(
            merge_existing_state(ProofState::Proven, ProofState::Rejected),
            ProofState::Conflict
        );
    }

    #[test]
    fn parallel_provider_merge_is_byte_identical_across_runs() {
        let target = 0x8000_0420u32;
        let jal = 0x0c00_0000 | ((target >> 2) & 0x03ff_ffff);
        let words = [jal, NOP, 0x27bd_ffe0, 0xafbf_001c, JR_RA, NOP, NOP, NOP];
        let rom = rom_with_words(&words);
        let mut outputs = BTreeSet::new();
        for _ in 0..10 {
            let mut db = mapped_db(&rom);
            harvest_discovered_candidates(&rom, &mut db).unwrap();
            outputs.insert(serde_json::to_string(&db).unwrap());
        }
        assert_eq!(outputs.len(), 1);
    }
}

//! Plan the overlay images a field driver compiles beside its resident bank.
//!
//! Discovery proves where each overlay's bytes live in the ROM and where they
//! load. This turns those proofs into contiguous native images the runtime
//! selects by the SHA-256 of live memory. An image left out here, or replaced
//! at run time, executes in the dynamic-mapped runtime.
//!
//! The resident bank is the one a `--overlays dynamic` build has. No image
//! holds an address of proven resident code: whatever is loaded there, that
//! address takes the same path as in the dynamic build.

use super::{BankShard, ExecutionImage, PhysicalBank, TextExtents};
use fn64_cpu_runtime::{BankId, Instruction, MAX_DYNAMIC_BLOCK_INSTRUCTIONS};
use fn64_cpu_runtime_codegen::{TurnBank, TurnBlock};
use fn64_discover::NormalizedRom;
use fn64_discover::block_pack::{MaterializedPackedBank, MaterializedPackedBlock};
use fn64_discover::dense_aot_pack::dense_aot_artifact_bank_id;
use serde::Serialize;
use std::ops::Range;

/// Bounds generated code on a ROM whose overlays exceed any seen so far.
/// Words, across all overlay images: 2 MiB of guest text.
const MAX_OVERLAY_WORDS: usize = 512 * 1024;
const RDRAM_BYTES: u32 = 8 * 1024 * 1024;

/// Shards grow until the first safe cut past this many words. LLVM time rises
/// faster than linearly in the arms of one function.
const SHARD_TARGET_WORDS: usize = 128;
/// The most pages one digest covers. A store into any of them sends all of them
/// to the dynamic lane, but every transfer searches the images one by one.
const MAX_IMAGE_PAGES: usize = 16;
/// Resident code can cut an image into pieces. Each one is another entry in
/// that search and another digest, so a piece that cannot hold even one longest
/// dynamic block is left out.
const MIN_PIECE_WORDS: usize = MAX_DYNAMIC_BLOCK_INSTRUCTIONS;
/// Code holds at least one control transfer in this many words.
const CODE_TRANSFER_SPACING: usize = 50;
/// Too few words to judge by their control transfers.
const SHORT_GAP_WORDS: usize = 256;
const PAGE_BYTES: u32 = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum OverlayExclusion {
    /// Mapped through the TLB, or outside RDRAM.
    NotDirectMapped,
    /// No page of it looks like code: a recovered load can be compressed data.
    NotCode,
    /// IPL3 writes RSP output over the image after the cartridge copy.
    Ipl3Writeback,
    /// Another kept image agrees with it on every byte they share, so live
    /// memory could match both.
    AmbiguousImage,
    WordBudget,
}

/// Words in the code pages of the overlays that no image holds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub(super) struct LostWords {
    /// Proven resident code lies at the same address.
    pub(super) under_resident_code: usize,
    /// In a piece shorter than [`MIN_PIECE_WORDS`].
    pub(super) in_short_pieces: usize,
    /// Behind the last turn that ends inside its image.
    pub(super) in_open_tails: usize,
}

#[derive(Debug)]
pub(super) struct OverlayPlan {
    pub(super) resident: MaterializedPackedBank,
    /// Resident words between proven blocks. Discovery did not prove them, but
    /// they are compiled into the resident bank: each turn is checked against
    /// live memory before it runs, so data among them is inert.
    pub(super) gaps: Vec<ResidentGap>,
    /// Overlay code, one contiguous block each. An overlay yields several.
    pub(super) images: Vec<OverlayImage>,
    pub(super) excluded: Vec<OverlayExclusion>,
    pub(super) lost: LostWords,
}

impl OverlayPlan {
    pub(super) fn resident_only(resident: &MaterializedPackedBank) -> Self {
        Self {
            resident: resident.clone(),
            gaps: Vec::new(),
            images: Vec::new(),
            excluded: Vec::new(),
            lost: LostWords::default(),
        }
    }

    /// Every bank in driver order.
    pub(super) fn banks(&self) -> Vec<MaterializedPackedBank> {
        let mut resident = self.resident.clone();
        resident
            .blocks
            .extend(self.gaps.iter().map(|gap| gap.block.clone()));
        resident.blocks.sort_by_key(|block| block.start_va);
        std::iter::once(resident)
            .chain(self.images.iter().map(|image| image.bank.clone()))
            .collect()
    }

    pub(super) fn emit(&self) -> Result<Vec<BankShard>, String> {
        let mut shards = super::emit_bank_shards(
            &self.resident,
            0,
            super::MAX_SHARD_WORDS,
            ExecutionImage::Live,
        )?;
        for gap in &self.gaps {
            let first_shard = shards.len();
            shards.extend(emit_turns(&self.resident, 0, first_shard, &gap.turns())?);
        }
        for (index, image) in self.images.iter().enumerate() {
            shards.extend(emit_turns(&image.bank, 1 + index, 0, &image.block())?);
        }
        Ok(shards)
    }

    pub(super) fn gap_words(&self) -> StagedWords {
        self.gaps.iter().map(|gap| gap.turns()).collect()
    }

    pub(super) fn image_words(&self) -> StagedWords {
        self.images.iter().map(OverlayImage::block).collect()
    }
}

/// How much of the code that a build stages it also runs natively. A word whose
/// blocks were all declined is staged only.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct StagedWords {
    pub(super) staged: usize,
    pub(super) native: usize,
}

impl<'a> FromIterator<TurnBlock<'a>> for StagedWords {
    fn from_iter<T: IntoIterator<Item = TurnBlock<'a>>>(blocks: T) -> Self {
        blocks.into_iter().fold(Self::default(), |sum, block| Self {
            staged: sum.staged + block.words.len(),
            native: sum.native + block.layout().native_words(SHARD_TARGET_WORDS),
        })
    }
}

#[derive(Debug)]
pub(super) struct ResidentGap {
    pub(super) block: MaterializedPackedBlock,
    next_word: u32,
    /// A proven block starts behind it, rather than a page left out.
    code_follows: bool,
}

#[derive(Debug)]
pub(super) struct OverlayImage {
    /// Holds one block.
    pub(super) bank: MaterializedPackedBank,
    /// Resident code starts behind it.
    code_follows: bool,
}

impl ResidentGap {
    fn turns(&self) -> TurnBlock<'_> {
        TurnBlock {
            start_va: self.block.start_va,
            words: &self.block.words,
            next_word: Some(self.next_word),
            code_follows: self.code_follows,
        }
    }
}

impl OverlayImage {
    fn block(&self) -> TurnBlock<'_> {
        let block = &self.bank.blocks[0];
        TurnBlock {
            start_va: block.start_va,
            words: &block.words,
            // If only the word behind the image changed, its digest would still
            // match and the runtime would select the refusing image again.
            next_word: None,
            code_follows: self.code_follows,
        }
    }
}

fn emit_turns(
    bank: &MaterializedPackedBank,
    bank_index: usize,
    first_shard: usize,
    block: &TurnBlock<'_>,
) -> Result<Vec<BankShard>, String> {
    let turn_bank = TurnBank {
        bank: BankId::new(bank.bank_id),
        extent: extent(bank),
        calls: ExecutionImage::Live.link_calls(),
    };
    let shards = block
        .emit(&turn_bank, SHARD_TARGET_WORDS, |shard| {
            format!("run_rom_bank_{bank_index}_shard_{}", first_shard + shard)
        })
        .map_err(|error| format!("bank {} at {:#010X}: {error:?}", bank.bank, block.start_va))?;
    Ok(shards
        .into_iter()
        .enumerate()
        .map(|(index, shard)| BankShard {
            bank_index,
            shard_index: first_shard + index,
            start_va: block.start_va + shard.words.start as u32 * 4,
            end_va: block.start_va + shard.words.end as u32 * 4,
            source: shard.source,
        })
        .collect())
}

pub(super) struct OverlayPlanInput<'a> {
    pub(super) rom: &'a NormalizedRom,
    pub(super) physical: &'a [PhysicalBank],
    pub(super) resident: &'a MaterializedPackedBank,
    pub(super) materialized: &'a [MaterializedPackedBank],
    pub(super) text: &'a TextExtents,
}

pub(super) fn plan(input: &OverlayPlanInput<'_>) -> Result<OverlayPlan, String> {
    let mut plan = OverlayPlan::resident_only(input.resident);
    let resident_code = merged_extents(&input.resident.blocks);
    let mut candidates = Vec::new();
    let mut slots = Vec::new();
    for bank in input.materialized {
        if bank.bank == input.resident.bank {
            continue;
        }
        let mapping = mapping(input.physical, &bank.bank)?;
        let extent = image_extent(bank, mapping, input.text);
        match exclusion(input.rom, &extent) {
            Some(reason) => plan.excluded.push(reason),
            None => {
                let runs = code_runs(input.rom, mapping, &extent)?;
                let mut images = Vec::new();
                for run in &runs {
                    let lost = &mut plan.lost;
                    images.extend(code_images(input.rom, mapping, run, &resident_code, lost)?);
                }
                slots.extend(runs);
                if images.is_empty() {
                    plan.excluded.push(OverlayExclusion::NotCode);
                }
                candidates.extend(images);
            }
        }
    }
    // Largest first: the larger of two ambiguous images covers more PCs.
    candidates.sort_by_key(|image| {
        (
            std::cmp::Reverse(words(&image.bank)),
            extent(&image.bank).start,
            image.bank.bank.clone(),
        )
    });
    let mut staged_words = 0;
    for image in candidates {
        if (plan.images.iter()).any(|kept| ambiguous(&kept.bank, &image.bank)) {
            plan.excluded.push(OverlayExclusion::AmbiguousImage);
        } else if staged_words + words(&image.bank) > MAX_OVERLAY_WORDS {
            plan.excluded.push(OverlayExclusion::WordBudget);
        } else {
            staged_words += words(&image.bank);
            plan.images.push(image);
        }
    }
    plan.images
        .sort_by_key(|image| (image.bank.bank.clone(), extent(&image.bank).start));
    let boot = mapping(input.physical, &input.resident.bank)?;
    plan.gaps = resident_gaps(input.rom, boot, input.resident, &slots)?;
    Ok(plan)
}

/// Extents of sorted blocks, merged where they touch.
fn merged_extents(blocks: &[MaterializedPackedBlock]) -> Vec<Range<u32>> {
    let mut merged: Vec<Range<u32>> = Vec::new();
    for block in blocks.iter().map(block_extent) {
        match merged.last_mut() {
            Some(last) if block.start <= last.end => last.end = last.end.max(block.end),
            _ => merged.push(block),
        }
    }
    merged
}

/// The unproven words between proven resident blocks, a page at a time, where
/// they look like code and no overlay loads over them.
///
/// A resident block under an overlay bounds no gap. The boot image runs on past
/// the resident program, so what lies before such a block is mostly bytes that
/// only become code once an overlay has loaded them elsewhere.
fn resident_gaps(
    rom: &NormalizedRom,
    boot: &PhysicalBank,
    resident: &MaterializedPackedBank,
    slots: &[Range<u32>],
) -> Result<Vec<ResidentGap>, String> {
    let (under_slots, clear): (Vec<_>, Vec<_>) = (resident.blocks.iter()).partition(|block| {
        slots
            .iter()
            .any(|slot| overlaps(slot, &block_extent(block)))
    });
    let taken: Vec<_> = (slots.iter().cloned())
        .chain(under_slots.into_iter().map(block_extent))
        .collect();
    let mut gaps = Vec::new();
    for pair in clear.windows(2) {
        let gap = block_extent(pair[0]).end..pair[1].start_va;
        if gap.start >= gap.end {
            continue;
        }
        // One word more, for a control transfer in the last word of the gap.
        let words = rom_words(rom, boot, &(gap.start..gap.end + 4))?;
        let len = words.len() - 1;
        for run in page_runs(gap.start, len, |page| {
            let va = gap.start + page.start as u32 * 4..gap.start + page.end as u32 * 4;
            let page = &words[page];
            let code = looks_like_code(page) || (len < SHORT_GAP_WORDS && undecodable(page) == 0);
            code && !taken.iter().any(|taken| overlaps(taken, &va))
        }) {
            gaps.push(ResidentGap {
                next_word: words[run.end],
                code_follows: run.end == len,
                block: MaterializedPackedBlock {
                    start_va: gap.start + run.start as u32 * 4,
                    words: words[run].to_vec(),
                },
            });
        }
    }
    Ok(gaps)
}

/// Runs of the pages that `keep` admits among `len` words from `start_va`, as
/// word indices.
fn page_runs(
    start_va: u32,
    len: usize,
    mut keep: impl FnMut(Range<usize>) -> bool,
) -> Vec<Range<usize>> {
    let mut runs: Vec<Range<usize>> = Vec::new();
    let mut run_pages = 0;
    let mut start = 0;
    while start < len {
        let va = start_va + start as u32 * 4;
        let end = len.min(start + ((PAGE_BYTES - va % PAGE_BYTES) / 4) as usize);
        let page = start..end;
        start = end;
        if !keep(page.clone()) {
            continue;
        }
        match runs.last_mut() {
            Some(run) if run.end == page.start && run_pages < MAX_IMAGE_PAGES => {
                run.end = page.end;
                run_pages += 1;
            }
            _ => {
                runs.push(page);
                run_pages = 1;
            }
        }
    }
    runs
}

fn undecodable(words: &[u32]) -> usize {
    words
        .iter()
        .filter(|&&word| matches!(fn64_cpu_runtime::decode(word), Instruction::Unknown { .. }))
        .count()
}

/// One stray word is enough to refuse a page: it is where text meets data.
fn looks_like_code(words: &[u32]) -> bool {
    let transfers = words
        .iter()
        .filter(|&&word| fn64_cpu_runtime::decode(word).has_delay_slot())
        .count();
    undecodable(words) == 0 && transfers * CODE_TRANSFER_SPACING >= words.len()
}

fn mapping<'a>(physical: &'a [PhysicalBank], bank: &str) -> Result<&'a PhysicalBank, String> {
    physical
        .iter()
        .find(|candidate| candidate.bank == bank)
        .ok_or_else(|| format!("bank {bank} has no proven ROM mapping"))
}

/// The whole text section where the overlay's own descriptor declares one.
/// Otherwise only the hull of its proven blocks: the rest of a load image may
/// be data the guest writes, and no digest over that survives execution.
fn image_extent(
    bank: &MaterializedPackedBank,
    mapping: &PhysicalBank,
    text: &TextExtents,
) -> Range<u32> {
    let hull = extent(bank);
    let declared = text.get(&bank.bank).filter(|text| {
        mapping.va_start <= text.start && text.end <= mapping.va_end && text.contains(&hull.start)
    });
    match declared {
        Some(text) => text.start.min(hull.start)..text.end.max(hull.end),
        None => hull,
    }
}

fn exclusion(rom: &NormalizedRom, extent: &Range<u32>) -> Option<OverlayExclusion> {
    let physical = extent.start & 0x1fff_ffff..extent.end & 0x1fff_ffff;
    if !(0x8000_0000..0xa000_0000).contains(&extent.start) || physical.end > RDRAM_BYTES {
        return Some(OverlayExclusion::NotDirectMapped);
    }
    fn64_discover::boot_capture::ipl3_rsp_writeback_overlaps(&rom.bytes, physical)
        .then_some(OverlayExclusion::Ipl3Writeback)
}

fn rom_words(
    rom: &NormalizedRom,
    mapping: &PhysicalBank,
    extent: &Range<u32>,
) -> Result<Vec<u32>, String> {
    let start = mapping.rom_start as usize + (extent.start - mapping.va_start) as usize;
    let bytes = rom
        .bytes
        .get(start..start + (extent.end - extent.start) as usize)
        .ok_or_else(|| format!("bank {} image is outside the ROM", mapping.bank))?;
    Ok(bytes
        .chunks_exact(4)
        .map(|word| u32::from_be_bytes(word.try_into().unwrap()))
        .collect())
}

/// The runs of code pages in one overlay image.
///
/// A load image usually carries data the guest writes, and one changed byte
/// fails the digest of everything it covers. Pages that look like data are left
/// to the dynamic lane, which ends a block at a page boundary anyway.
fn code_runs(
    rom: &NormalizedRom,
    mapping: &PhysicalBank,
    extent: &Range<u32>,
) -> Result<Vec<Range<u32>>, String> {
    let words = rom_words(rom, mapping, extent)?;
    let runs = page_runs(extent.start, words.len(), |page| {
        looks_like_code(&words[page])
    });
    Ok(runs
        .into_iter()
        .map(|run| extent.start + run.start as u32 * 4..extent.start + run.end as u32 * 4)
        .collect())
}

/// The images of one run of code pages, cut around resident code.
fn code_images(
    rom: &NormalizedRom,
    mapping: &PhysicalBank,
    run: &Range<u32>,
    resident_code: &[Range<u32>],
    lost: &mut LostWords,
) -> Result<Vec<OverlayImage>, String> {
    let mut images = Vec::new();
    let pieces = without(run, resident_code);
    let kept: usize = pieces.iter().map(ExactSizeIterator::len).sum();
    lost.under_resident_code += (run.len() - kept) / 4;
    for piece in &pieces {
        let mut words = rom_words(rom, mapping, piece)?;
        if piece != run && words.len() < MIN_PIECE_WORDS {
            lost.in_short_pieces += words.len();
            continue;
        }
        let code_follows = resident_code.iter().any(|code| code.start == piece.end);
        let covered = TurnBlock {
            start_va: piece.start,
            words: &words,
            next_word: None,
            code_follows,
        }
        .layout()
        .covered_words();
        let open = words.len() - covered;
        lost.in_open_tails += open;
        if covered == 0 {
            continue;
        }
        words.truncate(covered);
        images.push(OverlayImage {
            code_follows: code_follows && open == 0,
            bank: MaterializedPackedBank {
                bank: mapping.bank.clone(),
                bank_id: dense_aot_artifact_bank_id(
                    &rom.sha256,
                    &mapping.bank,
                    piece.start,
                    &words,
                ),
                blocks: vec![MaterializedPackedBlock {
                    start_va: piece.start,
                    words,
                }],
            },
        });
    }
    Ok(images)
}

/// What is left of `run` without the sorted, disjoint `holes`.
fn without(run: &Range<u32>, holes: &[Range<u32>]) -> Vec<Range<u32>> {
    let mut left = Vec::new();
    let mut start = run.start;
    for hole in holes.iter().filter(|hole| overlaps(hole, run)) {
        if start < hole.start {
            left.push(start..hole.start);
        }
        start = hole.end;
    }
    if start < run.end {
        left.push(start..run.end);
    }
    left
}

fn words(bank: &MaterializedPackedBank) -> usize {
    bank.blocks.iter().map(|block| block.words.len()).sum()
}

pub(super) fn block_extent(block: &MaterializedPackedBlock) -> Range<u32> {
    block.start_va..block.start_va + block.words.len() as u32 * 4
}

fn extent(bank: &MaterializedPackedBank) -> Range<u32> {
    let blocks = &bank.blocks;
    blocks.first().map_or(0, |block| block.start_va)
        ..blocks.last().map_or(0, |block| block_extent(block).end)
}

fn overlaps(left: &Range<u32>, right: &Range<u32>) -> bool {
    left.start < right.end && right.start < left.end
}

/// Whether live memory could match two contiguous images at once.
fn ambiguous(left: &MaterializedPackedBank, right: &MaterializedPackedBank) -> bool {
    let (a, b) = (extent(left), extent(right));
    let shared = a.start.max(b.start)..a.end.min(b.end);
    if shared.start >= shared.end {
        return false;
    }
    let slice = |bank: &MaterializedPackedBank| {
        let from = (shared.start - bank.blocks[0].start_va) as usize / 4;
        bank.blocks[0].words[from..from + (shared.end - shared.start) as usize / 4].to_vec()
    };
    slice(left) == slice(right)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENTRY: u32 = 0x8000_0400;
    const SLOT: u32 = 0x8000_0500;
    const ADDIU: u32 = 0x2402_0001;
    const JR_RA: u32 = 0x03e0_0008;
    const BOOT_ROM: u32 = 0x1000;
    const OVERLAY_A_ROM: u32 = 0x2000;
    const OVERLAY_B_ROM: u32 = 0x3000;

    fn rom(writes: &[(u32, &[u32])]) -> NormalizedRom {
        let mut bytes = vec![0; 0x4000];
        bytes[..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
        bytes[8..12].copy_from_slice(&ENTRY.to_be_bytes());
        for &(start, words) in writes {
            for (index, word) in words.iter().enumerate() {
                let at = start as usize + index * 4;
                bytes[at..at + 4].copy_from_slice(&word.to_be_bytes());
            }
        }
        fn64_discover::normalize(&bytes).unwrap()
    }

    fn physical(bank: &str, rom_start: u32, va_start: u32) -> PhysicalBank {
        PhysicalBank {
            bank: bank.to_owned(),
            rom_start,
            rom_end: rom_start + 0x1000,
            va_start,
            va_end: va_start + 0x1000,
        }
    }

    fn bank(name: &str, blocks: &[(u32, &[u32])]) -> MaterializedPackedBank {
        MaterializedPackedBank {
            bank: name.to_owned(),
            bank_id: 1,
            blocks: blocks
                .iter()
                .map(|&(start_va, words)| MaterializedPackedBlock {
                    start_va,
                    words: words.to_vec(),
                })
                .collect(),
        }
    }

    struct Fixture {
        rom: NormalizedRom,
        physical: Vec<PhysicalBank>,
        materialized: Vec<MaterializedPackedBank>,
        text: TextExtents,
    }

    impl Fixture {
        fn plan(&self) -> OverlayPlan {
            plan(&OverlayPlanInput {
                rom: &self.rom,
                physical: &self.physical,
                resident: &self.materialized[0],
                materialized: &self.materialized,
                text: &self.text,
            })
            .unwrap()
        }
    }

    /// Two overlays sharing one slot that holds no resident code.
    fn shared_slot(overlay_b: &[u32]) -> Fixture {
        let entry: &[u32] = &[ADDIU, JR_RA, 0];
        let overlay_a: &[u32] = &[0x2402_000a, ADDIU, ADDIU, ADDIU, JR_RA, 0];
        Fixture {
            rom: rom(&[
                (BOOT_ROM, entry),
                (OVERLAY_A_ROM, overlay_a),
                (OVERLAY_B_ROM, overlay_b),
            ]),
            physical: vec![
                physical("boot", BOOT_ROM, ENTRY),
                physical("a", OVERLAY_A_ROM, SLOT),
                physical("b", OVERLAY_B_ROM, SLOT),
            ],
            materialized: vec![
                bank("boot", &[(ENTRY, entry)]),
                bank(
                    "a",
                    &[(SLOT, &overlay_a[..1]), (SLOT + 16, &overlay_a[4..])],
                ),
                bank("b", &[(SLOT, overlay_b)]),
            ],
            text: TextExtents::new(),
        }
    }

    fn blocks(bank: &MaterializedPackedBank) -> Vec<(u32, &[u32])> {
        (bank.blocks.iter())
            .map(|block| (block.start_va, &*block.words))
            .collect()
    }

    fn image_extents(plan: &OverlayPlan) -> Vec<(&str, Range<u32>)> {
        plan.images
            .iter()
            .map(|image| (&*image.bank.bank, extent(&image.bank)))
            .collect()
    }

    #[test]
    fn overlays_sharing_a_slot_are_both_native() {
        let plan = shared_slot(&[0x2402_000b, JR_RA, 0]).plan();
        assert!(plan.excluded.is_empty());
        // The hull of `a` includes the words discovery left open.
        assert_eq!(
            image_extents(&plan),
            [("a", SLOT..SLOT + 24), ("b", SLOT..SLOT + 12)]
        );
        let ids: std::collections::BTreeSet<_> =
            plan.banks().iter().map(|bank| bank.bank_id).collect();
        assert_eq!(ids.len(), 3);
        assert!(
            plan.emit()
                .unwrap()
                .iter()
                .all(|shard| shard.bank_index < 3)
        );
    }

    #[test]
    fn no_two_claimed_images_can_match_the_same_memory() {
        // `a` without its first word: live memory holding `a` would match both.
        let mut fixture = shared_slot(&[ADDIU, ADDIU, ADDIU, JR_RA, 0]);
        fixture.physical[2] = physical("b", OVERLAY_B_ROM, SLOT + 4);
        fixture.materialized[2].blocks[0].start_va = SLOT + 4;
        let plan = fixture.plan();
        assert_eq!(plan.excluded, [OverlayExclusion::AmbiguousImage]);
        assert_eq!(plan.images.len(), 1);
    }

    #[test]
    fn overlays_the_runtime_cannot_back_are_excluded() {
        let data = shared_slot(&[0x4c00_0000, JR_RA, 0]);
        assert_eq!(data.plan().excluded, [OverlayExclusion::NotCode]);

        let mut fixture = shared_slot(&[0x2402_000b, JR_RA, 0]);
        fixture.physical[2] = physical("b", OVERLAY_B_ROM, 0x0040_0000);
        fixture.materialized[2].blocks[0].start_va = 0x0040_0000;
        assert_eq!(fixture.plan().excluded, [OverlayExclusion::NotDirectMapped]);
    }

    /// An overlay of whole functions over `resident` blocks, given as word
    /// ranges of the slot. `words` replaces some of the overlay's code.
    fn over_resident(resident: &[Range<usize>], words: &[(usize, u32)]) -> (Fixture, Vec<u32>) {
        const LEN: usize = 240;
        let mut overlay = vec![ADDIU; LEN];
        for at in (6..LEN - 1).step_by(8) {
            (overlay[at], overlay[at + 1]) = (JR_RA, 0);
        }
        for &(at, word) in words {
            overlay[at] = word;
        }
        let entry: &[u32] = &[ADDIU, JR_RA, 0];
        let mut boot = vec![0; 0x100 / 4 + LEN];
        boot[..3].copy_from_slice(entry);
        for block in resident {
            let at = 0x100 / 4 + block.start;
            boot[at..at + block.len()].fill(0x2403_0003);
            (boot[at + block.len() - 2], boot[at + block.len() - 1]) = (JR_RA, 0);
        }
        let mut blocks: Vec<(u32, &[u32])> = vec![(ENTRY, entry)];
        blocks.extend(resident.iter().map(|block| {
            let at = 0x100 / 4 + block.start;
            (SLOT + block.start as u32 * 4, &boot[at..at + block.len()])
        }));
        let fixture = Fixture {
            rom: rom(&[(BOOT_ROM, &boot), (OVERLAY_A_ROM, &overlay)]),
            physical: vec![
                physical("boot", BOOT_ROM, ENTRY),
                physical("a", OVERLAY_A_ROM, SLOT),
            ],
            materialized: vec![bank("boot", &blocks), bank("a", &[(SLOT, &overlay)])],
            text: TextExtents::new(),
        };
        (fixture, overlay)
    }

    /// The word ranges of the slot that images hold.
    fn pieces(plan: &OverlayPlan) -> Vec<Range<usize>> {
        image_extents(plan)
            .into_iter()
            .map(|(_, image)| (image.start - SLOT) as usize / 4..(image.end - SLOT) as usize / 4)
            .collect()
    }

    /// Where the turn entered at slot word `at` ends, in the image holding it.
    fn turn_end(plan: &OverlayPlan, at: usize) -> usize {
        let va = SLOT + at as u32 * 4;
        let image = (plan.images.iter())
            .find(|image| extent(&image.bank).contains(&va))
            .unwrap();
        let entry = (va - extent(&image.bank).start) as usize / 4;
        at + usize::from(image.block().layout().turns()[entry])
    }

    #[test]
    fn images_are_cut_around_resident_code_at_the_start_middle_and_end() {
        let dynamic_build = |fixture: &Fixture| {
            OverlayPlan::resident_only(&fixture.materialized[0])
                .emit()
                .unwrap()
                .iter()
                .map(|shard| (shard.start_va, shard.source.clone()))
                .collect::<Vec<_>>()
        };
        for (resident, expected) in [
            (0..4, vec![4..240]),
            (100..104, vec![0..100, 104..240]),
            (236..240, vec![0..236]),
        ] {
            let (fixture, overlay) = over_resident(std::slice::from_ref(&resident), &[]);
            let plan = fixture.plan();
            assert_eq!(pieces(&plan), expected, "{resident:?}");
            assert_eq!(
                plan.lost,
                LostWords {
                    under_resident_code: 4,
                    ..LostWords::default()
                }
            );
            for (image, piece) in plan.images.iter().zip(&expected) {
                assert_eq!(image.bank.blocks[0].words, overlay[piece.clone()]);
            }
            // The proven code compiles exactly as in a dynamic build.
            assert_eq!(blocks(&plan.resident), blocks(&fixture.materialized[0]));
            let native = plan.emit().unwrap();
            for (start_va, source) in dynamic_build(&fixture) {
                assert!(
                    (native.iter())
                        .any(|shard| (shard.start_va, &shard.source) == (start_va, &source))
                );
            }
        }
    }

    #[test]
    fn a_cut_never_severs_a_pair_or_a_load_from_its_use() {
        const LW_T0: u32 = 0x8fa8_0000;
        const ADDU_T1: u32 = 0x0108_4821;
        // A branch right before the cut: the dynamic lane reads its delay slot
        // at the resident address, so the run up to it is not native.
        let (fixture, _) = over_resident(&[100..104], &[(98, ADDIU), (99, JR_RA)]);
        let plan = fixture.plan();
        assert_eq!(pieces(&plan), [0..96, 104..240]);
        assert_eq!(plan.lost.in_open_tails, 4);
        assert_eq!(turn_end(&plan, 90), 96);

        // A delay slot right before the cut, and one right behind it.
        let (fixture, _) = over_resident(&[100..104], &[(98, JR_RA), (99, LW_T0)]);
        let plan = fixture.plan();
        assert_eq!(pieces(&plan), [0..100, 104..240]);
        assert_eq!((turn_end(&plan, 98), turn_end(&plan, 99)), (100, 100));
        let (fixture, _) = over_resident(&[96..99], &[(98, JR_RA), (99, LW_T0)]);
        let plan = fixture.plan();
        assert_eq!(pieces(&plan), [0..96, 99..240]);
        assert_eq!(turn_end(&plan, 99), 104);

        // A load whose use is the first resident word. The dynamic lane ends a
        // block before resident code too, so the turn may end there.
        let (fixture, _) = over_resident(&[100..104], &[(99, LW_T0), (100, ADDU_T1)]);
        let plan = fixture.plan();
        assert_eq!(pieces(&plan), [0..100, 104..240]);
        assert_eq!(turn_end(&plan, 96), 100);
        assert!(plan.images[0].code_follows && !plan.images[1].code_follows);

        // A load whose use is the first word behind the resident code.
        let (fixture, _) = over_resident(&[100..104], &[(103, LW_T0), (104, ADDU_T1)]);
        assert_eq!(turn_end(&fixture.plan(), 104), 112);
        fixture.plan().emit().unwrap();
    }

    #[test]
    fn a_piece_shorter_than_a_dynamic_block_is_dropped() {
        let (fixture, _) = over_resident(&[64..68, 131..135], &[]);
        let plan = fixture.plan();
        // 64 words, 63 words and 105 words.
        assert_eq!(pieces(&plan), [0..64, 135..240]);
        assert_eq!(
            plan.lost,
            LostWords {
                under_resident_code: 8,
                in_short_pieces: 63,
                in_open_tails: 0,
            }
        );
        // The rule is about cuts: a short overlay is compiled.
        assert_eq!(shared_slot(&[0x2402_000b, JR_RA, 0]).plan().images.len(), 2);
    }

    #[test]
    fn an_image_overlapping_the_entry_block_leaves_the_entry_resident() {
        let mut fixture = shared_slot(&[0x2402_000b, JR_RA, 0]);
        for start in [ENTRY, ENTRY + 4] {
            fixture.physical[2] = physical("b", OVERLAY_B_ROM, start);
            fixture.materialized[2].blocks[0].start_va = start;
            let plan = fixture.plan();
            assert_eq!(blocks(&plan.resident), blocks(&fixture.materialized[0]));
            assert_eq!(image_extents(&plan), [("a", SLOT..SLOT + 24)]);
            plan.emit().unwrap();
        }
    }

    #[test]
    fn a_resident_branch_keeps_the_delay_slot_it_borrows() {
        let entry: &[u32] = &[ADDIU, JR_RA, 0];
        let first: &[u32] = &[ADDIU, JR_RA];
        let second: &[u32] = &[0x2403_0001, JR_RA, 0];
        let overlay: &[u32] = &[0x2402_000b, JR_RA, 0];
        let fixture = Fixture {
            rom: rom(&[
                (BOOT_ROM, entry),
                (BOOT_ROM + 0xf8, first),
                (BOOT_ROM + 0x100, second),
                (OVERLAY_A_ROM, overlay),
            ]),
            physical: vec![
                physical("boot", BOOT_ROM, ENTRY),
                physical("a", OVERLAY_A_ROM, SLOT),
            ],
            materialized: vec![
                bank("boot", &[(ENTRY, entry), (SLOT - 8, first), (SLOT, second)]),
                bank("a", &[(SLOT, overlay)]),
            ],
            text: TextExtents::new(),
        };
        fixture.plan().emit().unwrap();
    }

    #[test]
    fn a_data_page_splits_an_overlay_instead_of_spoiling_its_digest() {
        const UNDECODABLE: u32 = 0x4c00_0000;
        // A partial page and a page of code, then a page with data in it.
        let first = 0x300 / 4;
        let mut words = vec![ADDIU; first + 3 * 1024];
        for at in (10..words.len()).step_by(40) {
            words[at] = JR_RA;
        }
        words[first + 1024 + 500] = UNDECODABLE;
        // A branch in the last word of the code before the data page.
        words[first + 1023] = JR_RA;
        let rom = rom(&[(OVERLAY_A_ROM, &words[..0x2000 / 4])]);
        let mapping = PhysicalBank {
            rom_end: 0x4000,
            va_end: 0x8010_0d00 + 0x2000,
            ..physical("a", OVERLAY_A_ROM, 0x8010_0d00)
        };
        let mut lost = LostWords::default();
        let runs = code_runs(&rom, &mapping, &(0x8010_0d00..0x8010_2d00)).unwrap();
        assert_eq!(
            runs,
            [0x8010_0d00..0x8010_2000],
            "a data page is not compiled"
        );
        let images = code_images(&rom, &mapping, &runs[0], &[], &mut lost).unwrap();
        // The branch's delay slot is the first word of the page left out, so
        // the image ends after the last whole branch pair instead.
        let pair = (10..first + 1022).step_by(40).last().unwrap();
        let end = 0x8010_0d00 + (pair as u32 + 2) * 4;
        assert_eq!(extent(&images[0].bank), 0x8010_0d00..end);
        assert_eq!(lost.in_open_tails, first + 1024 - pair - 2);
    }

    #[test]
    fn no_image_owns_a_transfer_whose_delay_slot_it_does_not_cover() {
        // One page more than an image may hold, all code, with a branch in the
        // last word of every page.
        let page = PAGE_BYTES as usize / 4;
        let mut words = vec![ADDIU; (MAX_IMAGE_PAGES + 1) * page + 1];
        for at in (10..words.len() - 1).step_by(40) {
            words[at] = JR_RA;
        }
        for at in (page - 1..words.len()).step_by(page) {
            words[at] = JR_RA;
        }
        let mut bytes = vec![0; 0x2000 + words.len() * 4];
        bytes[..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
        for (index, word) in words.iter().enumerate() {
            let at = OVERLAY_A_ROM as usize + index * 4;
            bytes[at..at + 4].copy_from_slice(&word.to_be_bytes());
        }
        let rom = fn64_discover::normalize(&bytes).unwrap();
        let end = 0x8010_0000 + words.len() as u32 * 4;
        let mapping = PhysicalBank {
            rom_end: OVERLAY_A_ROM + words.len() as u32 * 4,
            va_end: end,
            ..physical("a", OVERLAY_A_ROM, 0x8010_0000)
        };
        let mut lost = LostWords::default();
        let images: Vec<_> = code_runs(&rom, &mapping, &(0x8010_0000..end))
            .unwrap()
            .iter()
            .flat_map(|run| code_images(&rom, &mapping, run, &[], &mut lost).unwrap())
            .collect();
        assert_eq!(images.len(), 2);
        assert!(extent(&images[0].bank).end < extent(&images[1].bank).start);
        for image in &images {
            emit_turns(&image.bank, 1, 0, &image.block()).unwrap();
            let last = *image.bank.blocks[0].words.last().unwrap();
            assert!(!fn64_cpu_runtime::decode(last).has_delay_slot());
        }
    }

    #[test]
    fn unproven_resident_words_between_blocks_are_native_unless_they_are_data() {
        let entry: &[u32] = &[ADDIU, JR_RA, 0];
        let gap = [ADDIU; 5];
        let tail: &[u32] = &[ADDIU, JR_RA, 0];
        let resident = [entry, &gap, tail].concat();
        let after = ENTRY + 8 * 4;
        let mut fixture = Fixture {
            rom: rom(&[(BOOT_ROM, &resident)]),
            physical: vec![physical("boot", BOOT_ROM, ENTRY)],
            materialized: vec![bank("boot", &[(ENTRY, entry), (after, tail)])],
            text: TextExtents::new(),
        };
        let plan = fixture.plan();
        assert_eq!(block_extent(&plan.gaps[0].block), ENTRY + 12..after);
        assert!(plan.gaps[0].code_follows);
        let banks = plan.banks();
        assert_eq!(banks.len(), 1);
        assert_eq!(banks[0].blocks.len(), 3);
        assert_eq!(plan.emit().unwrap().len(), 3);

        let mut data = resident;
        data[4] = 0x4c00_0000;
        fixture.rom = rom(&[(BOOT_ROM, &data)]);
        assert!(fixture.plan().gaps.is_empty());
    }

    #[test]
    fn a_resident_block_under_an_overlay_bounds_no_gap() {
        // The words between the entry block and the slot look like code, and
        // so do those behind the slot's own resident block.
        let (mut fixture, _) = over_resident(&[100..104], &[]);
        assert!(fixture.plan().gaps.is_empty());
        // Without the overlay the same block bounds one.
        fixture.materialized.truncate(1);
        let plan = fixture.plan();
        let gap = ENTRY + 12..SLOT + 400;
        assert_eq!(block_extent(&plan.gaps[0].block), gap);
    }

    #[test]
    fn declared_text_widens_an_image_past_its_proven_blocks() {
        let mut fixture = shared_slot(&[0x2402_000b, JR_RA, 0, ADDIU, JR_RA, 0]);
        fixture.materialized[2].blocks[0].words.truncate(3);
        assert_eq!(image_extents(&fixture.plan())[1].1, SLOT..SLOT + 12);
        fixture.text.insert("b".into(), SLOT..SLOT + 24);
        assert_eq!(image_extents(&fixture.plan())[1].1, SLOT..SLOT + 24);
        // A descriptor that does not cover the proven code is not about it.
        fixture.text.insert("b".into(), SLOT + 0x100..SLOT + 0x120);
        assert_eq!(image_extents(&fixture.plan())[1].1, SLOT..SLOT + 12);
    }
}

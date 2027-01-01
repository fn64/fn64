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

pub(super) mod candidates;

use crate::commands::build_aot_probe::ResolvedShardBackend;
use super::called_functions::{CallTally, CalledFunctions, follow_calls};
use super::{BankShard, ExecutionImage, MAX_SHARD_WORDS, PhysicalBank, TextExtents};
use fn64_cpu_runtime::{
    BankId, CodeOrigin, DirectMappedSpan, GuestPc, MAX_DYNAMIC_BLOCK_INSTRUCTIONS,
};
use fn64_cpu_runtime_codegen::{TurnBank, TurnBlock};
use fn64_discover::NormalizedRom;
use fn64_discover::block_pack::{MaterializedPackedBank, MaterializedPackedBlock};
use fn64_discover::dense_aot_pack::dense_aot_artifact_bank_id;
use serde::Serialize;
use std::ops::Range;

/// Bounds generated code on a ROM whose overlays exceed any seen so far.
/// Words, across all overlay images: 2 MiB of guest text.
pub(super) const MAX_OVERLAY_WORDS: usize = 512 * 1024;
/// Bounds generated code on a boot image whose calls lead further than any seen
/// so far: 256 KiB of guest text, a quarter of what IPL3 copies.
const MAX_CALLED_WORDS: usize = 64 * 1024;

/// Shards grow until the first safe cut past this many words. LLVM time rises
/// faster than linearly in the arms of one function; 64 words matches
/// [`MAX_DYNAMIC_BLOCK_INSTRUCTIONS`] while shrinking per-function LLVM CFG
/// work without losing native coverage.
const SHARD_TARGET_WORDS: usize = 64;
/// The most pages one digest covers. A store into any of them sends all of them
/// to the dynamic lane, but every transfer searches the images one by one.
pub(super) const MAX_IMAGE_PAGES: usize = 16;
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
    /// Unproven words of the boot image: pages between proven blocks that look
    /// like code, and functions that compiled code calls. They are compiled into
    /// the resident bank: each turn is checked against live memory before it
    /// runs, so data among them is inert.
    pub(super) gaps: Vec<ResidentGap>,
    pub(super) called: CallTally,
    /// Proven overlay code, one contiguous block each. An overlay yields several.
    pub(super) images: Vec<OverlayImage>,
    pub(super) excluded: Vec<OverlayExclusion>,
    pub(super) lost: LostWords,
    /// Unproven guarded images (e.g. startup captures) added strictly after the
    /// proven plan is frozen.
    pub(super) unproven: candidates::Unproven,
}

impl OverlayPlan {
    pub(super) fn resident_only(resident: &MaterializedPackedBank) -> Self {
        Self {
            resident: resident.clone(),
            gaps: Vec::new(),
            called: CallTally::default(),
            images: Vec::new(),
            excluded: Vec::new(),
            lost: LostWords::default(),
            unproven: candidates::Unproven::default(),
        }
    }

    pub(super) fn all_images(&self) -> impl Iterator<Item = &OverlayImage> {
        self.images.iter().chain(self.unproven.images.iter())
    }

    /// Driver bank index of the first unproven image (used to start a fresh
    /// compile unit so every proven unit stays a shard-cache hit).
    pub(super) fn first_unproven_bank_index(&self) -> usize {
        1 + self.images.len()
    }

    /// Every bank in driver order: resident, proven overlays, then unproven images.
    pub(super) fn banks(&self) -> Vec<MaterializedPackedBank> {
        let mut resident = self.resident.clone();
        resident
            .blocks
            .extend(self.gaps.iter().map(|gap| gap.block.clone()));
        resident.blocks.sort_by_key(|block| block.start_va);
        std::iter::once(resident)
            .chain(self.all_images().map(|image| image.bank.clone()))
            .collect()
    }

    /// The extent of each bank (resident, proven overlays, and unproven images)
    /// in driver order. A gap beyond the proven resident code lies outside.
    pub(super) fn bank_extents(&self) -> Vec<Range<u32>> {
        std::iter::once(&self.resident)
            .chain(self.all_images().map(|image| &image.bank))
            .map(extent)
            .collect()
    }

    #[cfg(test)]
    pub(super) fn emit(&self) -> Result<Vec<BankShard>, String> {
        self.emit_with_backend(ResolvedShardBackend::Rust)
    }

    pub(super) fn emit_with_backend(
        &self,
        backend: ResolvedShardBackend,
    ) -> Result<Vec<BankShard>, String> {
        let mut shards = Vec::new();
        let proven = extent(&self.resident);
        // A pack cut can separate a load from its consumer. Only a hole in
        // the compiled words prevents planning the entire dynamic block.
        let runs = self
            .resident
            .blocks
            .chunk_by(|a, b| block_extent(a).end == b.start_va);
        for run in runs {
            let words: Vec<_> = run
                .iter()
                .flat_map(|block| block.words.iter().copied())
                .collect();
            let turns = TurnBlock {
                start_va: run[0].start_va,
                words: &words,
                next_word: None,
                code_follows: false,
            };
            shards.extend(emit_turns(
                &self.resident,
                proven.clone(),
                0,
                shards.len(),
                &turns,
                backend,
            )?);
        }
        for gap in &self.gaps {
            let own = block_extent(&gap.block);
            // Proven code is compiled for the extent it always had. A gap beyond
            // it leaves through the resolver, like every transfer into it does.
            let within = if overlaps(&proven, &own) {
                proven.clone()
            } else {
                own
            };
            let first_shard = shards.len();
            let turns = gap.turns();
            shards.extend(emit_turns(
                &self.resident,
                within,
                0,
                first_shard,
                &turns,
                backend,
            )?);
        }
        for (index, image) in self.all_images().enumerate() {
            let within = extent(&image.bank);
            shards.extend(emit_turns(
                &image.bank,
                within,
                1 + index,
                0,
                &image.block(),
                backend,
            )?);
        }
        Ok(shards)
    }

    pub(super) fn gap_words(&self) -> StagedWords {
        self.gaps.iter().map(|gap| gap.turns()).collect()
    }

    /// Proven overlay image words only (unproven images are reported separately
    /// via [`Self::unproven_image_words_by_origin`]).
    pub(super) fn image_words(&self) -> StagedWords {
        self.images.iter().map(OverlayImage::block).collect()
    }

    pub(super) fn unproven_image_words_by_origin(&self, origin: CodeOrigin) -> StagedWords {
        self.unproven
            .images
            .iter()
            .filter(|image| image.origin == origin)
            .map(OverlayImage::block)
            .collect()
    }

    pub(super) fn unproven_image_count_by_origin(&self, origin: CodeOrigin) -> usize {
        self.unproven
            .images
            .iter()
            .filter(|image| image.origin == origin)
            .count()
    }

    pub(super) fn image_origins(&self) -> Vec<CodeOrigin> {
        self.all_images().map(|image| image.origin).collect()
    }

    pub(super) fn staged_words_by_origin(&self) -> [u64; CodeOrigin::COUNT] {
        let mut counts = [0u64; CodeOrigin::COUNT];
        counts[CodeOrigin::ProvenResident.index()] = words(&self.resident) as u64;
        counts[CodeOrigin::ResidentGap.index()] = self.gap_words().staged as u64;
        for image in self.all_images() {
            counts[image.origin.index()] += words(&image.bank) as u64;
        }
        counts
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ResidentGap {
    pub(super) block: MaterializedPackedBlock,
    next_word: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OverlayImage {
    /// Holds one block.
    pub(super) bank: MaterializedPackedBank,
    pub(super) origin: CodeOrigin,
}

impl ResidentGap {
    pub(super) fn next_word(&self) -> u32 {
        self.next_word
    }

    fn turns(&self) -> TurnBlock<'_> {
        TurnBlock {
            start_va: self.block.start_va,
            words: &self.block.words,
            next_word: Some(self.next_word),
            code_follows: false,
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
            code_follows: false,
        }
    }
}

/// `within` is the extent whose transfers stay in the bank.
fn emit_turns(
    bank: &MaterializedPackedBank,
    within: Range<u32>,
    bank_index: usize,
    first_shard: usize,
    block: &TurnBlock<'_>,
    backend: ResolvedShardBackend,
) -> Result<Vec<BankShard>, String> {
    let turn_bank = TurnBank {
        bank: BankId::new(bank.bank_id),
        extent: within,
        calls: ExecutionImage::Live.link_calls(),
    };
    let name = |shard: usize| format!("run_rom_bank_{bank_index}_shard_{}", first_shard + shard);
    let make = |index, words: Range<usize>, source, c_wrapper| BankShard {
        bank_index,
        shard_index: first_shard + index,
        start_va: block.start_va + words.start as u32 * 4,
        end_va: block.start_va + words.end as u32 * 4,
        source,
        c_wrapper,
    };
    match backend {
        ResolvedShardBackend::Rust => Ok(block
            .emit(&turn_bank, SHARD_TARGET_WORDS, name)
            .map_err(|error| format!("bank {} at {:#010X}: {error:?}", bank.bank, block.start_va))?
            .into_iter()
            .enumerate()
            .map(|(i, s)| make(i, s.words, s.source, None))
            .collect()),
        ResolvedShardBackend::C => Ok(block
            .emit_c(&turn_bank, SHARD_TARGET_WORDS, name)?
            .into_iter()
            .enumerate()
            .map(|(i, s)| make(i, s.words, s.source, Some(s.descriptor)))
            .collect()),
    }
}

pub(super) struct OverlayPlanInput<'a> {
    pub(super) rom: &'a NormalizedRom,
    pub(super) physical: &'a [PhysicalBank],
    pub(super) resident: &'a MaterializedPackedBank,
    pub(super) materialized: &'a [MaterializedPackedBank],
    pub(super) text: &'a TextExtents,
}

pub(super) fn plan(input: &OverlayPlanInput<'_>) -> Result<OverlayPlan, String> {
    plan_within(input, MAX_CALLED_WORDS)
}

/// ELF loads are simultaneously resident. Keep their separate backing
/// proofs through materialization, then link their spans into one sparse
/// runner. Gap and call scans must never cross a segment boundary.
pub(super) fn plan_elf(
    rom: &NormalizedRom,
    physical: &[PhysicalBank],
    banks: &[MaterializedPackedBank],
    compile_gaps: bool,
) -> Result<OverlayPlan, String> {
    let boot = banks
        .iter()
        .find(|bank| bank.bank == fn64_discover::banks::BOOT_BANK)
        .ok_or("missing ELF entry bank")?;
    let mut output = OverlayPlan::resident_only(boot);
    for bank in banks {
        if bank.bank != boot.bank {
            output.resident.blocks.extend_from_slice(&bank.blocks);
        }
        if compile_gaps {
            let segment = plan_within(
                &OverlayPlanInput {
                    rom,
                    physical,
                    resident: bank,
                    materialized: std::slice::from_ref(bank),
                    text: &TextExtents::new(),
                },
                MAX_CALLED_WORDS - output.called.words,
            )?;
            output.gaps.extend(segment.gaps);
            output.called.functions += segment.called.functions;
            output.called.words += segment.called.words;
            output.called.refused += segment.called.refused;
            output.called.over_limit += segment.called.over_limit;
        }
    }
    output.resident.blocks.sort_by_key(|block| block.start_va);
    output.gaps.sort_by_key(|gap| gap.block.start_va);
    Ok(output)
}

fn plan_within(input: &OverlayPlanInput<'_>, called_words: usize) -> Result<OverlayPlan, String> {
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
    let mut resident = ResidentBlocks::split(input.resident, &slots);
    resident.taken.extend(ipl3_written_pages(input.rom, boot));
    if let Some(bytes) = boot.bytes(input.rom) {
        resident
            .taken
            .extend(fn64_discover::boot_capture::vector_save_slots(
                bytes,
                boot.va_start,
            ));
    }
    plan.gaps = resident_gaps(input.rom, boot, &resident)?;
    let (called, tally) = called_gaps(input.rom, boot, &resident, &plan.gaps, called_words);
    if tally.over_limit != 0 {
        eprintln!(
            "[fn64-discover] {} called boot functions stay dynamic: the limit is {called_words} words",
            tally.over_limit
        );
    }
    plan.called = tally;
    plan.gaps.extend(called);
    plan.gaps.sort_by_key(|gap| gap.block.start_va);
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

/// The proven resident blocks, by whether an overlay loads over them.
struct ResidentBlocks<'a> {
    clear: Vec<&'a MaterializedPackedBlock>,
    /// Where nothing may be staged: the slots, any proven block under one, and
    /// what IPL3 writes over.
    taken: Vec<Range<u32>>,
}

impl<'a> ResidentBlocks<'a> {
    fn split(resident: &'a MaterializedPackedBank, slots: &[Range<u32>]) -> Self {
        let (under_slots, clear): (Vec<_>, Vec<_>) = (resident.blocks.iter()).partition(|block| {
            slots
                .iter()
                .any(|slot| overlaps(slot, &block_extent(block)))
        });
        let taken = (slots.iter().cloned())
            .chain(under_slots.into_iter().map(block_extent))
            .collect();
        Self { clear, taken }
    }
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
    resident: &ResidentBlocks<'_>,
) -> Result<Vec<ResidentGap>, String> {
    let ResidentBlocks { clear, taken } = resident;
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
                block: MaterializedPackedBlock {
                    start_va: gap.start + run.start as u32 * 4,
                    words: words[run].to_vec(),
                },
            });
        }
    }
    Ok(gaps)
}

/// The boot functions that the clear blocks and `gaps` call, directly or through
/// one another, and that neither of them holds.
fn called_gaps(
    rom: &NormalizedRom,
    boot: &PhysicalBank,
    resident: &ResidentBlocks<'_>,
    gaps: &[ResidentGap],
    word_limit: usize,
) -> (Vec<ResidentGap>, CallTally) {
    let words: Vec<u32> = boot
        .bytes(rom)
        .unwrap_or_default()
        .chunks_exact(4)
        .map(|word| u32::from_be_bytes(word.try_into().unwrap()))
        .collect();
    let index_of = |va: u32| (va.saturating_sub(boot.va_start) as usize / 4).min(words.len());
    let indices = |range: &Range<u32>| index_of(range.start)..index_of(range.end);
    let compiled: Vec<_> = (resident.clear.iter().copied())
        .chain(gaps.iter().map(|gap| &gap.block))
        .map(|block| indices(&block_extent(block)))
        .collect();
    let closed: Vec<_> = resident.taken.iter().map(indices).collect();
    let CalledFunctions { runs, tally } =
        follow_calls(boot.va_start, &words, &compiled, &closed, word_limit);
    let pieces = runs
        .into_iter()
        .flat_map(|run| runner_sized(boot.va_start, run));
    let gaps = pieces.map(|run| {
        let va = |index: usize| boot.va_start + index as u32 * 4;
        ResidentGap {
            next_word: words[run.end],
            block: MaterializedPackedBlock {
                start_va: va(run.start),
                words: words[run].to_vec(),
            },
        }
    });
    (gaps.collect(), tally)
}

/// Pieces of `run`, word indices of the image at `start_va`, that one runner may
/// hold. The cuts are at page boundaries, where every dynamic block ends too, so
/// no turn crosses one. A piece doesn't see the branches of the others: an entry
/// that only they lead to may get no native turn, and then runs dynamic. A
/// branch before a cut still finds its delay slot behind it.
fn runner_sized(start_va: u32, run: Range<usize>) -> Vec<Range<usize>> {
    const PAGE_WORDS: usize = PAGE_BYTES as usize / 4;
    const { assert!(MAX_SHARD_WORDS >= PAGE_WORDS) };
    let mut pieces = Vec::new();
    let mut start = run.start;
    while run.end - start > MAX_SHARD_WORDS {
        let end = start + MAX_SHARD_WORDS;
        let end = end - (start_va as usize / 4 + end) % PAGE_WORDS;
        pieces.push(start..end);
        start = end;
    }
    pieces.push(start..run.end);
    pieces
}

/// The boot pages that do not hold what the cartridge copy put there when the
/// program starts. The runtime refuses to boot with a staged word that differs.
fn ipl3_written_pages(rom: &NormalizedRom, boot: &PhysicalBank) -> Vec<Range<u32>> {
    pages(boot.va_start..boot.va_end)
        .filter(|page| exclusion(rom, page) == Some(OverlayExclusion::Ipl3Writeback))
        .collect()
}

/// The pages of `extent`, without what lies outside it.
fn pages(extent: Range<u32>) -> impl Iterator<Item = Range<u32>> {
    let mut start = extent.start;
    std::iter::from_fn(move || {
        let page = start..extent.end.min((start | (PAGE_BYTES - 1)).saturating_add(1));
        start = page.end;
        (!page.is_empty()).then_some(page)
    })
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
        .filter(|&&word| fn64_cpu_runtime::decode(word).is_unassigned_encoding())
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
    let Some(byte_len) = extent.end.checked_sub(extent.start) else {
        return Some(OverlayExclusion::NotDirectMapped);
    };
    let Ok(span) = DirectMappedSpan::new(GuestPc::new(extent.start), byte_len) else {
        return Some(OverlayExclusion::NotDirectMapped);
    };
    fn64_discover::boot_capture::ipl3_rsp_writeback_overlaps(&rom.bytes, span.physical_range())
        .then_some(OverlayExclusion::Ipl3Writeback)
}

fn rom_words(
    rom: &NormalizedRom,
    mapping: &PhysicalBank,
    extent: &Range<u32>,
) -> Result<Vec<u32>, String> {
    let start = (extent.start - mapping.va_start) as usize;
    let bytes = mapping
        .bytes(rom)
        .and_then(|image| image.get(start..start + (extent.end - extent.start) as usize))
        .ok_or_else(|| format!("bank {} range is outside the loaded image", mapping.bank))?;
    Ok(bytes
        .chunks_exact(4)
        .map(|word| u32::from_be_bytes(word.try_into().unwrap()))
        .collect())
}

/// The runs of code pages in an arbitrary direct-mapped word slice at `start_va`.
fn code_runs_of(start_va: u32, words: &[u32]) -> Vec<Range<u32>> {
    page_runs(start_va, words.len(), |page| looks_like_code(&words[page]))
        .into_iter()
        .map(|run| start_va + run.start as u32 * 4..start_va + run.end as u32 * 4)
        .collect()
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
    Ok(code_runs_of(extent.start, &words))
}

/// The images of one contiguous run of code words at `run_start`, cut around
/// `cut_around` (proven resident code plus any resident gaps in bank 0) and
/// tagged with `origin`.
fn code_images_of(
    rom: &NormalizedRom,
    bank_name: &str,
    run_start: u32,
    run_words: &[u32],
    cut_around: &[Range<u32>],
    origin: CodeOrigin,
    lost: &mut LostWords,
) -> Vec<OverlayImage> {
    let run = run_start..run_start + run_words.len() as u32 * 4;
    let mut images = Vec::new();
    let pieces = without(&run, cut_around);
    let kept: usize = pieces.iter().map(ExactSizeIterator::len).sum();
    lost.under_resident_code += (run.len() - kept) / 4;
    for piece in &pieces {
        let from = (piece.start - run_start) as usize / 4;
        let len = (piece.end - piece.start) as usize / 4;
        let mut words = run_words[from..from + len].to_vec();
        if piece != &run && words.len() < MIN_PIECE_WORDS {
            lost.in_short_pieces += words.len();
            continue;
        }
        let covered = TurnBlock {
            start_va: piece.start,
            words: &words,
            next_word: None,
            code_follows: false,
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
            origin,
            bank: MaterializedPackedBank {
                bank: bank_name.to_owned(),
                bank_id: dense_aot_artifact_bank_id(&rom.sha256, bank_name, piece.start, &words),
                blocks: vec![MaterializedPackedBlock {
                    start_va: piece.start,
                    words,
                }],
            },
        });
    }
    images
}

/// The images of one run of code pages, cut around resident code.
fn code_images(
    rom: &NormalizedRom,
    mapping: &PhysicalBank,
    run: &Range<u32>,
    resident_code: &[Range<u32>],
    lost: &mut LostWords,
) -> Result<Vec<OverlayImage>, String> {
    let words = rom_words(rom, mapping, run)?;
    Ok(code_images_of(
        rom,
        &mapping.bank,
        run.start,
        &words,
        resident_code,
        CodeOrigin::ProvenOverlay,
        lost,
    ))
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
pub(super) mod tests {
    use super::*;

    const ENTRY: u32 = 0x8000_0400;
    const SLOT: u32 = 0x8000_0500;
    const ADDIU: u32 = 0x2402_0001;
    const JR_RA: u32 = 0x03e0_0008;
    const LW_T0: u32 = 0x8fa8_0000;
    const BOOT_ROM: u32 = 0x1000;
    const OVERLAY_A_ROM: u32 = 0x2000;
    const OVERLAY_B_ROM: u32 = 0x3000;

    fn rom(writes: &[(u32, &[u32])]) -> NormalizedRom {
        let end = |&(start, words): &(u32, &[u32])| start as usize + words.len() * 4;
        let mut bytes = vec![0; writes.iter().map(end).max().unwrap_or(0).max(0x4000)];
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
            decoded: None,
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
            self.plan_within(MAX_CALLED_WORDS)
        }

        fn plan_within(&self, called_words: usize) -> OverlayPlan {
            let input = OverlayPlanInput {
                rom: &self.rom,
                physical: &self.physical,
                resident: &self.materialized[0],
                materialized: &self.materialized,
                text: &self.text,
            };
            plan_within(&input, called_words).unwrap()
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

    pub(in super::super) fn plan_with_two_images() -> OverlayPlan {
        shared_slot(&[0x2402_000b, JR_RA, 0]).plan()
    }

    #[test]
    fn resident_turns_ignore_pack_cuts_but_stop_at_dynamic_boundaries() {
        // The store and load share an interlock even across a pack cut.
        // The Status write ends the turn before a second load.
        let words = [0xafa0_0004, LW_T0, 0x4080_6000, LW_T0, JR_RA, 0];
        let whole = bank("boot", &[(ENTRY, &words)]);
        let expected = TurnBlock {
            start_va: ENTRY,
            words: &words,
            next_word: None,
            code_follows: false,
        };
        assert_eq!(expected.layout().turns(), [3, 2, 1, 3, 2, 0]);
        for backend in [ResolvedShardBackend::Rust, ResolvedShardBackend::C] {
            let reference = emit_turns(&whole, extent(&whole), 0, 0, &expected, backend).unwrap();
            for cut in 1..words.len() {
                let split = bank(
                    "boot",
                    &[
                        (ENTRY, &words[..cut]),
                        (ENTRY + cut as u32 * 4, &words[cut..]),
                    ],
                );
                let plan = OverlayPlan::resident_only(&split);
                let shards = plan.emit_with_backend(backend).unwrap();
                assert_eq!(shards.len(), 1, "pack cut at {cut}");
                assert_eq!(shards[0].source, reference[0].source, "pack cut at {cut}");
                assert_eq!(shards[0].c_wrapper, reference[0].c_wrapper);
            }
        }
    }

    #[test]
    fn c_units_preserve_the_rust_resident_and_fixed_turn_ranges() {
        let plan = plan_with_two_images();
        let rust = plan.emit().unwrap();
        let mixed = plan.emit_with_backend(ResolvedShardBackend::C).unwrap();
        assert_eq!(rust.len(), mixed.len());
        let range = |s: &BankShard| (s.bank_index, s.shard_index, s.start_va, s.end_va);
        for (a, b) in rust.iter().zip(&mixed) {
            assert_eq!(range(a), range(b));
            assert!(a.c_wrapper.is_none());
            assert!(b.c_wrapper.as_ref().unwrap().contains(&b.fn_name()));
        }
        let units = super::super::plan_compile_units(&mixed);
        assert_eq!(units.len(), 1);
        for unit in units {
            let is_c = mixed[unit.shard_indices[0]].c_wrapper.is_some();
            assert!(unit
                .shard_indices
                .iter()
                .all(|&i| mixed[i].c_wrapper.is_some() == is_c));
            let source = super::super::render_shard_source(&unit, &mixed);
            assert_eq!(source.contains("#include <stdint.h>"), is_c);
            assert_eq!(source.contains("use fn64_cpu_runtime"), !is_c);
        }
    }

    #[test]
    fn overlays_sharing_a_slot_are_both_native() {
        let plan = plan_with_two_images();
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
        for (resident, expected, in_open_tails) in [
            (0..4, vec![4..240], 0),
            (100..104, vec![0..96, 104..240], 4),
            (236..240, vec![0..232], 4),
        ] {
            let (fixture, overlay) = over_resident(std::slice::from_ref(&resident), &[]);
            let plan = fixture.plan();
            assert_eq!(pieces(&plan), expected, "{resident:?}");
            assert_eq!(
                plan.lost,
                LostWords {
                    under_resident_code: 4,
                    in_open_tails,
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
        assert_eq!((turn_end(&plan, 98), turn_end(&plan, 99)), (100, 99));
        let (fixture, _) = over_resident(&[96..99], &[(98, JR_RA), (99, LW_T0)]);
        let plan = fixture.plan();
        assert_eq!(pieces(&plan), [0..96, 99..240]);
        assert_eq!(turn_end(&plan, 99), 104);

        // The load and its first resident consumer must run together dynamically.
        let (fixture, _) = over_resident(&[100..104], &[(99, LW_T0), (100, ADDU_T1)]);
        let plan = fixture.plan();
        assert_eq!(pieces(&plan), [0..96, 104..240]);
        assert_eq!(plan.lost.in_open_tails, 4);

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
            emit_turns(
                &image.bank,
                extent(&image.bank),
                1,
                0,
                &image.block(),
                ResolvedShardBackend::Rust,
            )
            .unwrap();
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
        let gap = plan.gaps[0].turns().layout();
        assert_eq!(gap.native_words(SHARD_TARGET_WORDS), 0);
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

    const UNDECODABLE: u32 = 0x4c00_0000;

    fn jal(index: usize) -> u32 {
        0x0c00_0000 | ((ENTRY as usize / 4 + index) & 0x03ff_ffff) as u32
    }

    /// A boot image of at least three pages with two proven blocks and a staged gap
    /// between them, which calls `targets`. No other word of the image decodes,
    /// except for `functions`.
    fn calling(targets: &[usize], functions: &[(usize, &[u32])]) -> Fixture {
        let entry: &[u32] = &[ADDIU, JR_RA, 0];
        let end = functions.iter().map(|(at, words)| at + words.len() + 1);
        let mut image = vec![UNDECODABLE; end.max().unwrap_or(0).max(0x3000 / 4)];
        let calls: Vec<u32> = targets.iter().flat_map(|&at| [jal(at), 0]).collect();
        let gap = [&calls[..], &[JR_RA, 0]].concat();
        for (at, words) in [(0, entry), (3, &gap), (3 + gap.len(), entry)]
            .into_iter()
            .chain(functions.iter().copied())
        {
            image[at..at + words.len()].copy_from_slice(words);
        }
        let after = ENTRY + 4 * (3 + gap.len() as u32);
        Fixture {
            rom: rom(&[(BOOT_ROM, &image)]),
            physical: vec![PhysicalBank {
                rom_end: BOOT_ROM + 4 * image.len() as u32,
                va_end: ENTRY + 4 * image.len() as u32,
                ..physical("boot", BOOT_ROM, ENTRY)
            }],
            materialized: vec![bank("boot", &[(ENTRY, entry), (after, entry)])],
            text: TextExtents::new(),
        }
    }

    /// The word ranges of the gaps, counted from the entry point.
    fn gap_words(plan: &OverlayPlan) -> Vec<Range<usize>> {
        let index = |va: u32| (va - ENTRY) as usize / 4;
        (plan.gaps.iter())
            .map(|gap| block_extent(&gap.block))
            .map(|gap| index(gap.start)..index(gap.end))
            .collect()
    }

    #[test]
    fn a_called_function_is_native_wherever_the_page_rule_missed_it() {
        // Behind the last proven block and beside a word that does not decode.
        // It branches forward over its first return and calls another function,
        // which only that call leads to.
        let first: &[u32] = &[0x1000_0003, 0, JR_RA, 0, jal(0x500), 0, JR_RA, 0];
        let second: &[u32] = &[ADDIU, JR_RA, 0];
        let uncalled: &[u32] = &[ADDIU, JR_RA, 0];
        let plan = calling(
            &[0x100],
            &[(0x100, first), (0x500, second), (0x120, uncalled)],
        )
        .plan();
        assert_eq!(gap_words(&plan), [3..7, 0x100..0x108, 0x500..0x503]);
        assert_eq!(
            plan.called,
            CallTally {
                functions: 2,
                words: 11,
                ..CallTally::default()
            }
        );
        assert_eq!(plan.banks()[0].blocks.len(), 5);
    }

    #[test]
    fn called_functions_leave_the_proven_code_as_a_dynamic_build_has_it() {
        let function: &[u32] = &[ADDIU, JR_RA, 0];
        let fixture = calling(&[0x100], &[(0x100, function)]);
        let plan = fixture.plan();
        assert_eq!(blocks(&plan.resident), blocks(&fixture.materialized[0]));
        let native = plan.emit().unwrap();
        let dynamic = OverlayPlan::resident_only(&fixture.materialized[0]);
        for shard in dynamic.emit().unwrap() {
            assert!(
                (native.iter())
                    .any(|other| (other.start_va, &other.source) == (shard.start_va, &shard.source))
            );
        }
    }

    #[test]
    fn a_called_function_stays_dynamic_if_it_cannot_run_as_the_cartridge_has_it() {
        // One holds a word that does not decode, one branches past its return
        // into such words, and one calls out of the image, which leads nowhere.
        let broken: &[u32] = &[ADDIU, UNDECODABLE, JR_RA, 0];
        let passes: &[u32] = &[0x1440_0008, 0, JR_RA, 0];
        let leaves: &[u32] = &[0x0fff_ffff, 0, JR_RA, 0];
        let plan = calling(
            &[0x100, 0x200, 0x300],
            &[(0x100, broken), (0x200, passes), (0x300, leaves)],
        )
        .plan();
        assert_eq!(gap_words(&plan), [3..11, 0x300..0x304]);
        assert_eq!((plan.called.functions, plan.called.refused), (1, 2));

        // An overlay loads over the end of this one.
        let function: &[u32] = &[ADDIU, ADDIU, JR_RA, 0];
        let mut fixture = calling(&[0x100], &[(0x100, function)]);
        assert_eq!(fixture.plan().called.functions, 1);
        let overlay: &[u32] = &[0x2402_000b, JR_RA, 0];
        fixture.rom = {
            let mut bytes = fixture.rom.bytes.clone();
            bytes.resize(0x5000, 0);
            for (index, word) in overlay.iter().enumerate() {
                bytes[0x4000 + index * 4..][..4].copy_from_slice(&word.to_be_bytes());
            }
            fn64_discover::normalize(&bytes).unwrap()
        };
        let slot = ENTRY + 4 * 0x103;
        fixture.physical.push(physical("a", 0x4000, slot));
        fixture.materialized.push(bank("a", &[(slot, overlay)]));
        let plan = fixture.plan();
        assert_eq!(plan.images.len(), 1);
        assert_eq!((plan.called.functions, plan.called.refused), (0, 1));
    }

    /// Compiled code leaves through the resolver there, and the turn check has to
    /// know that (#1122).
    #[test]
    fn a_gap_beyond_the_proven_code_lies_outside_the_proven_extent() {
        let plan = calling(&[0x2fd], &[(0x2fd, &[ADDIU, JR_RA, 0])]).plan();
        let proven = plan.bank_extents();
        assert_eq!(proven, [extent(&plan.resident)]);
        let gap = block_extent(&plan.gaps.last().unwrap().block);
        assert!(!overlaps(&proven[0], &gap));
        assert!(overlaps(&extent(&plan.banks()[0]), &gap));
    }

    #[test]
    fn a_called_function_ends_its_turns_where_every_gap_does() {
        // Its last words are the last of a page, and it goes on behind it: the
        // image's page boundaries are at 0x300, 0x700 and 0xb00.
        let turns_of = |function: &[u32], at: usize| {
            let plan = calling(&[at], &[(at, function)]).plan();
            let gap = plan.gaps.last().unwrap();
            assert_eq!(gap_words(&plan).last(), Some(&(at..at + function.len())));
            plan.emit().unwrap();
            gap.turns().layout().turns().to_vec()
        };
        // Straight code stops at the boundary.
        assert_eq!(
            turns_of(&[ADDIU, ADDIU, ADDIU, JR_RA, 0], 0x2fe)[..3],
            [2, 1, 3]
        );
        // A branch takes its delay slot along from the next page.
        assert_eq!(turns_of(&[ADDIU, JR_RA, 0], 0x2fe), [3, 2, 0]);
        // A function that ends with the page.
        assert_eq!(turns_of(&[ADDIU, JR_RA, 0], 0x2fd), [3, 2, 1]);
    }

    #[test]
    fn a_function_that_runs_into_compiled_code_adds_only_its_own_words() {
        // It lies between two gaps, and a proven block starts behind it.
        let proven: &[u32] = &[ADDIU, JR_RA, 0];
        let plan_of = |function: &[u32], at: usize| {
            let behind = at + function.len();
            let mut fixture = calling(
                &[at],
                &[
                    (at, function),
                    (behind, proven),
                    (behind + 3, &[JR_RA, 0]),
                    (behind + 5, proven),
                ],
            );
            for start in [behind, behind + 5] {
                fixture.materialized[0]
                    .blocks
                    .push(MaterializedPackedBlock {
                        start_va: ENTRY + 4 * start as u32,
                        words: proven.to_vec(),
                    });
            }
            let plan = fixture.plan();
            assert_eq!(gap_words(&plan), [3..7, at..behind, behind + 3..behind + 5]);
            assert_eq!(plan.called.words, function.len());
            plan.emit().unwrap();
            plan
        };
        // A straight turn that needs the next block stays dynamic.
        let plan = plan_of(&[ADDIU, ADDIU], 0x100);
        assert_eq!(plan.gaps[1].turns().layout().turns(), [0, 0]);
        // A branch takes its delay slot from there, here on the next page.
        let plan = plan_of(&[ADDIU, JR_RA], 0x2fe);
        assert_eq!(plan.gaps[1].next_word, ADDIU);
        assert_eq!(plan.gaps[1].turns().layout().turns(), [3, 2]);
    }

    /// A plan that has room for six words of its three called functions, which
    /// hold three, four and three.
    pub(in super::super) fn plan_at_the_word_limit() -> OverlayPlan {
        let short: &[u32] = &[ADDIU, JR_RA, 0];
        let long: &[u32] = &[ADDIU, ADDIU, JR_RA, 0];
        let fixture = calling(
            &[0x100, 0x120, 0x140],
            &[(0x100, short), (0x120, long), (0x140, short)],
        );
        let all = fixture.plan().called;
        assert_eq!((all.words, all.over_limit), (10, 0));
        fixture.plan_within(6)
    }

    #[test]
    fn at_the_word_limit_the_rest_stays_dynamic_and_the_build_goes_on() {
        let plan = plan_at_the_word_limit();
        assert_eq!(
            plan.called,
            CallTally {
                functions: 2,
                words: 6,
                refused: 0,
                over_limit: 1,
            }
        );
        // The one left out is in no bank, so the runtime finds nothing native there.
        assert_eq!(gap_words(&plan), [3..11, 0x100..0x103, 0x140..0x143]);
        assert_eq!(plan.banks()[0].blocks.len(), 5);
        plan.emit().unwrap();
    }

    #[test]
    fn called_functions_that_touch_fill_no_runner_past_its_limit() {
        // Two functions in which every jump leads to its own delay slot. No turn
        // ends between two pairs, and every page boundary splits one.
        const LEN: usize = 4096;
        let first = (0x8001_0004 - ENTRY) as usize / 4;
        let function = |at: usize| -> Vec<u32> {
            let mut words: Vec<u32> = (0..LEN / 2)
                .flat_map(|pair| [jal(at + 2 * pair + 1), 0])
                .collect();
            words[LEN - 2] = 0x0800_0000 | words[LEN - 2] & 0x03ff_ffff;
            words
        };
        let both = [function(first), function(first + LEN)].concat();
        let plan = calling(&[first, first + LEN], &[(first, &both)]).plan();
        assert_eq!((plan.called.functions, plan.called.words), (2, 2 * LEN));
        let shards = plan.emit().unwrap();
        let words = |shard: &BankShard| (shard.end_va - shard.start_va) as usize / 4;
        assert!(shards.iter().all(|shard| words(shard) <= MAX_SHARD_WORDS));
        for unit in super::super::plan_compile_units(&shards) {
            let held = unit
                .shard_indices
                .iter()
                .map(|&index| words(&shards[index]));
            assert!(held.sum::<usize>() <= super::super::MAX_COMPILE_UNIT_WORDS);
        }
        // The pieces hold every word, and the turns that the whole run lays out.
        let pieces: Vec<_> = plan.gaps[1..].iter().map(ResidentGap::turns).collect();
        assert!(pieces.len() > 1);
        let whole = TurnBlock {
            start_va: pieces[0].start_va,
            words: &both,
            next_word: Some(UNDECODABLE),
            code_follows: false,
        };
        let turns: Vec<u8> = (pieces.iter())
            .flat_map(|piece| piece.layout().turns().to_vec())
            .collect();
        assert_eq!(turns, whole.layout().turns());
    }

    #[test]
    fn a_boot_copy_may_end_in_the_last_page_of_the_address_space() {
        assert_eq!(
            pages(0x8000_0400..0x8000_1c00).collect::<Vec<_>>(),
            [0x8000_0400..0x8000_1000, 0x8000_1000..0x8000_1c00]
        );
        let mut fixture = calling(&[], &[]);
        fixture.physical[0].va_start = 0xffef_f400;
        fixture.physical[0].va_end = 0xffff_f400;
        fixture.physical[0].rom_end = BOOT_ROM + 0x10_0000;
        let entry = fixture.materialized[0].blocks[0].words.clone();
        fixture.materialized[0].blocks = vec![MaterializedPackedBlock {
            start_va: 0xffef_f400,
            words: entry,
        }];
        let last = pages(0xffef_f400..0xffff_f400).last();
        assert_eq!(last, Some(0xffff_f000..0xffff_f400));
        assert_eq!(pages(0xffff_f400..0xffff_ffff).count(), 1);
        assert!(fixture.plan().gaps.is_empty());
    }

    #[test]
    fn neither_rule_stages_code_where_ipl3_wrote_over_the_copy() {
        // Only a real 6105 image has such pages, so the page is named by hand.
        let function: &[u32] = &[ADDIU, JR_RA, 0];
        let fixture = calling(&[0x100], &[(0x100, function)]);
        let boot = &fixture.physical[0];
        assert!(ipl3_written_pages(&fixture.rom, boot).is_empty());
        let mut resident = ResidentBlocks::split(&fixture.materialized[0], &[]);
        let gaps = resident_gaps(&fixture.rom, boot, &resident).unwrap();
        let (called, _) = called_gaps(&fixture.rom, boot, &resident, &gaps, MAX_CALLED_WORDS);
        assert_eq!((gaps.len(), called.len()), (1, 1));
        resident.taken.push(0x8000_0000..0x8000_1000);
        let (called, tally) = called_gaps(&fixture.rom, boot, &resident, &gaps, MAX_CALLED_WORDS);
        assert_eq!((called.len(), tally.refused), (0, 1));
        assert!(
            resident_gaps(&fixture.rom, boot, &resident)
                .unwrap()
                .is_empty()
        );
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

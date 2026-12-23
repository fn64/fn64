//! Plan the overlay images a field driver compiles beside its resident bank.
//!
//! Discovery proves where each overlay's bytes live in the ROM and where they
//! load. This turns those proofs into contiguous native images the runtime
//! selects by the SHA-256 of live memory. An image left out here, or replaced
//! at run time, executes in the dynamic-mapped runtime.

use super::{BankShard, ExecutionImage, PhysicalBank, TextExtents};
use fn64_cpu_runtime::{BankId, Instruction};
use fn64_cpu_runtime_codegen::{
    branch_target, emit_dense_bank_shard_runner_function_with_turn_limit, DenseBankShardInput,
};
use fn64_discover::block_pack::{MaterializedPackedBank, MaterializedPackedBlock};
use fn64_discover::dense_aot_pack::dense_aot_artifact_bank_id;
use fn64_discover::NormalizedRom;
use serde::Serialize;
use std::collections::BTreeSet;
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
/// Code holds at least one control transfer in this many words.
const CODE_TRANSFER_SPACING: usize = 50;
/// Too few words to judge by their control transfers.
const SHORT_GAP_WORDS: usize = 256;
const PAGE_BYTES: u32 = 4096;
/// The dynamic lane's longest basic block.
const DYNAMIC_BLOCK_INSTRUCTIONS: u32 = fn64_cpu_runtime::MAX_DYNAMIC_BLOCK_INSTRUCTIONS as u32;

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
    /// Would replace the bank execution starts in.
    ContainsEntry,
    WordBudget,
}

#[derive(Debug)]
pub(super) struct OverlayPlan {
    /// The resident bank without the blocks that lie in an overlay slot.
    pub(super) resident: MaterializedPackedBank,
    /// Resident words between proven blocks. Discovery did not prove them, but
    /// they are compiled into the resident bank: each word is checked against
    /// live memory before it runs, so data among them is inert.
    pub(super) gaps: Vec<ResidentGap>,
    /// What IPL3 leaves in the overlay slots, so the bootstrap can attribute
    /// it. The resident blocks inside stay native until something loads over
    /// them, and any other PC is refused.
    pub(super) boot_pieces: Vec<BootPiece>,
    /// Overlay code, one contiguous block each. An overlay yields several.
    pub(super) images: Vec<MaterializedPackedBank>,
    /// Extents of the resident blocks taken out of `resident`. Every word was
    /// a static entry, where the dynamic lane ends a block.
    pub(super) resident_entries: Vec<Range<u32>>,
    pub(super) excluded: Vec<OverlayExclusion>,
}

impl OverlayPlan {
    pub(super) fn resident_only(resident: &MaterializedPackedBank) -> Self {
        Self {
            resident: resident.clone(),
            gaps: Vec::new(),
            boot_pieces: Vec::new(),
            images: Vec::new(),
            resident_entries: Vec::new(),
            excluded: Vec::new(),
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
            .chain(self.boot_pieces.iter().map(|piece| piece.bank.clone()))
            .chain(self.images.iter().cloned())
            .collect()
    }

    pub(super) fn emit(&self) -> Result<Vec<BankShard>, String> {
        let resident_shards = |bank: &MaterializedPackedBank, index| {
            super::emit_bank_shards(bank, index, super::MAX_SHARD_WORDS, ExecutionImage::Live)
        };
        let mut shards = resident_shards(&self.resident, 0)?;
        for (index, piece) in self.boot_pieces.iter().enumerate() {
            if !piece.native.blocks.is_empty() {
                shards.extend(resident_shards(&piece.native, 1 + index)?);
            }
        }
        let mut first_shard = shards.iter().filter(|shard| shard.bank_index == 0).count();
        for gap in &self.gaps {
            let emitted = DenseBlock {
                bank: &self.resident,
                bank_index: 0,
                first_shard,
                block: &gap.block,
                next_word: gap.next_word,
            }
            .emit(&[])?;
            first_shard += emitted.len();
            shards.extend(emitted);
        }
        for (index, image) in self.images.iter().enumerate() {
            shards.extend(
                DenseBlock {
                    bank: image,
                    bank_index: 1 + self.boot_pieces.len() + index,
                    first_shard: 0,
                    block: &image.blocks[0],
                    next_word: None,
                }
                .emit(&self.resident_entries)?,
            );
        }
        Ok(shards)
    }

    pub(super) fn gap_words(&self) -> usize {
        self.gaps.iter().map(|gap| gap.block.words.len()).sum()
    }

    pub(super) fn image_words(&self) -> usize {
        self.images.iter().map(words).sum()
    }
}

#[derive(Debug)]
pub(super) struct ResidentGap {
    pub(super) block: MaterializedPackedBlock,
    next_word: Option<u32>,
}

/// One digest's worth of the boot image.
#[derive(Debug)]
pub(super) struct BootPiece {
    /// All of its words, as one block.
    bank: MaterializedPackedBank,
    /// The proven resident blocks among them, under the same bank ID.
    native: MaterializedPackedBank,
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
    let mut candidates = Vec::new();
    for bank in input.materialized {
        if bank.bank == input.resident.bank {
            continue;
        }
        let mapping = mapping(input.physical, &bank.bank)?;
        let extent = image_extent(bank, mapping, input.text);
        match exclusion(input.rom, &extent) {
            Some(reason) => plan.excluded.push(reason),
            None => {
                let images = code_images(input.rom, mapping, extent)?;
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
            std::cmp::Reverse(words(image)),
            extent(image).start,
            image.bank.clone(),
        )
    });
    for bank in candidates {
        if plan.images.iter().any(|kept| ambiguous(kept, &bank)) {
            plan.excluded.push(OverlayExclusion::AmbiguousImage);
        } else if plan.image_words() + words(&bank) > MAX_OVERLAY_WORDS {
            plan.excluded.push(OverlayExclusion::WordBudget);
        } else {
            plan.images.push(bank);
        }
    }

    let entry = input.rom.header.entry_point;
    drop_images(&mut plan, OverlayExclusion::ContainsEntry, |image| {
        extent(image).contains(&entry)
    });
    let boot = mapping(input.physical, &input.resident.bank)?;
    partition_boot_image(input, boot, &mut plan)?;
    // Dropping an image only shrinks the slots, so this ends.
    while plan.boot_is_ambiguous() {
        let pieces = std::mem::take(&mut plan.boot_pieces);
        drop_images(&mut plan, OverlayExclusion::AmbiguousImage, |image| {
            pieces.iter().any(|piece| ambiguous(&piece.bank, image))
        });
        partition_boot_image(input, boot, &mut plan)?;
    }
    plan.images
        .sort_by_key(|image| (image.bank.clone(), extent(image).start));
    plan.gaps = resident_gaps(input.rom, boot, &plan)?;
    Ok(plan)
}

/// The unproven words between proven resident blocks, a page at a time, where
/// they look like code and no overlay loads over them.
fn resident_gaps(
    rom: &NormalizedRom,
    boot: &PhysicalBank,
    plan: &OverlayPlan,
) -> Result<Vec<ResidentGap>, String> {
    let slots: Vec<_> = plan.images.iter().map(extent).collect();
    let mut gaps = Vec::new();
    for pair in plan.resident.blocks.windows(2) {
        let gap = block_extent(&pair[0]).end..pair[1].start_va;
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
            code && !slots.iter().any(|slot| overlaps(slot, &va))
        }) {
            gaps.push(ResidentGap {
                next_word: Some(words[run.end]),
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

impl OverlayPlan {
    fn boot_is_ambiguous(&self) -> bool {
        self.boot_pieces.iter().any(|piece| {
            self.images
                .iter()
                .any(|image| ambiguous(&piece.bank, image))
        })
    }
}

/// Split the boot image between the resident bank and the overlay slots.
fn partition_boot_image(
    input: &OverlayPlanInput<'_>,
    boot: &PhysicalBank,
    plan: &mut OverlayPlan,
) -> Result<(), String> {
    let slots = boot_slots(boot, &plan.images);
    let (displaced, kept) = input
        .resident
        .blocks
        .iter()
        .cloned()
        .partition::<Vec<_>, _>(|block| {
            slots
                .iter()
                .any(|slot| overlaps(&block_extent(block), slot))
        });
    plan.resident.blocks = kept;
    plan.resident_entries = displaced.iter().map(block_extent).collect();
    plan.boot_pieces.clear();
    for slot in slots {
        for extent in boot_piece_extents(&slot, &displaced) {
            let words = rom_words(input.rom, boot, &extent)?;
            let bank = |blocks| MaterializedPackedBank {
                bank: "boot_piece".to_owned(),
                bank_id: dense_aot_artifact_bank_id(
                    &input.rom.sha256,
                    "boot_piece",
                    extent.start,
                    &words,
                ),
                blocks,
            };
            plan.boot_pieces.push(BootPiece {
                native: bank(
                    displaced
                        .iter()
                        .filter(|block| overlaps(&block_extent(block), &extent))
                        .cloned()
                        .collect(),
                ),
                bank: bank(vec![MaterializedPackedBlock {
                    start_va: extent.start,
                    words: words.clone(),
                }]),
            });
        }
    }
    Ok(())
}

/// Cover `slot` with pieces of about a page, so that one store does not send
/// every resident block to the dynamic lane. No cut separates touching blocks:
/// one may hold the delay slot of the other. Pages without a block need no
/// piece of their own.
fn boot_piece_extents(slot: &Range<u32>, displaced: &[MaterializedPackedBlock]) -> Vec<Range<u32>> {
    let blocks: Vec<_> = displaced
        .iter()
        .map(block_extent)
        .filter(|block| overlaps(block, slot))
        .collect();
    let mut merged: Vec<Range<u32>> = Vec::new();
    for block in blocks {
        match merged.last_mut() {
            Some(last) if block.start <= last.end => last.end = block.end,
            _ => merged.push(block),
        }
    }
    let end = merged
        .last()
        .map_or(slot.end, |last| last.end.max(slot.end));
    let mut start = merged
        .first()
        .map_or(slot.start, |first| first.start.min(slot.start));
    let mut pieces = Vec::new();
    let mut cut = (start / PAGE_BYTES + 1) * PAGE_BYTES;
    let holds_block = |piece: &Range<u32>| merged.iter().any(|block| overlaps(block, piece));
    while cut < end {
        let splits = merged
            .iter()
            .any(|block| block.start < cut && cut < block.end);
        let next = cut..(cut + PAGE_BYTES).min(end);
        if !splits && (holds_block(&(start..cut)) || holds_block(&next)) {
            pieces.push(start..cut);
            start = cut;
        }
        cut += PAGE_BYTES;
    }
    pieces.push(start..end);
    pieces
}

/// Overlay slots within the IPL3 cartridge copy, merged where they touch.
fn boot_slots(boot: &PhysicalBank, images: &[MaterializedPackedBank]) -> Vec<Range<u32>> {
    let mut slots: Vec<_> = images
        .iter()
        .map(extent)
        .map(|slot| slot.start.max(boot.va_start)..slot.end.min(boot.va_end))
        .filter(|slot| slot.start < slot.end)
        .collect();
    slots.sort_by_key(|slot| slot.start);
    let mut merged: Vec<Range<u32>> = Vec::new();
    for slot in slots {
        match merged.last_mut() {
            Some(last) if slot.start <= last.end => last.end = last.end.max(slot.end),
            _ => merged.push(slot),
        }
    }
    merged
}

/// One contiguous block to emit with every turn ending where the dynamic lane
/// ends a basic block. Stalls are booked per turn, so guest time is the same
/// whether the block runs natively or not.
struct DenseBlock<'a> {
    bank: &'a MaterializedPackedBank,
    bank_index: usize,
    first_shard: usize,
    block: &'a MaterializedPackedBlock,
    /// The delay slot of a control transfer in the last word of the block. Only
    /// the resident bank may own one whose delay slot it does not cover: if that
    /// word changes, an overlay's digest still matches, and the runtime would
    /// select the same rejecting image again.
    next_word: Option<u32>,
}

impl DenseBlock<'_> {
    fn emit(&self, static_entries: &[Range<u32>]) -> Result<Vec<BankShard>, String> {
        let artifact = extent(self.bank);
        let words = &self.block.words;
        let base = self.block.start_va;
        let mut shards = Vec::new();
        let mut start = 0;
        for end in shard_ends(base, words, static_entries) {
            let shard_index = self.first_shard + shards.len();
            let start_va = base + start as u32 * 4;
            let source = emit_dense_bank_shard_runner_function_with_turn_limit(
                &DenseBankShardInput {
                    name: &format!("run_rom_bank_{}_shard_{shard_index}", self.bank_index),
                    bank: BankId::new(self.bank.bank_id),
                    image_vram_start: artifact.start,
                    image_vram_end: artifact.end,
                    artifact_vram_start: artifact.start,
                    artifact_vram_end: artifact.end,
                    shard_vram_start: start_va,
                    words: &words[start..end],
                    delay_lookahead: words.get(end).copied().or(self.next_word),
                    verify_live_words: true,
                },
                start > 0 && fn64_cpu_runtime::decode(words[start - 1]).has_delay_slot(),
                ExecutionImage::Live.link_calls(),
                DYNAMIC_BLOCK_INSTRUCTIONS,
            )
            .map_err(|error| format!("bank {} at {start_va:#010X}: {error:?}", self.bank.bank))?;
            shards.push(BankShard {
                bank_index: self.bank_index,
                shard_index,
                start_va,
                end_va: base + end as u32 * 4,
                source,
            });
            start = end;
        }
        Ok(shards)
    }
}

/// Exclusive word indices at which to end each shard.
///
/// Leaving a shard ends the turn. The dynamic lane also ends one at a page
/// boundary, before a static entry and after a system instruction, so those
/// cuts are required. Optional cuts keep functions small, and go only where no
/// straight-line run can cross: after a delay slot nothing jumps into.
fn shard_ends(start_va: u32, words: &[u32], static_entries: &[Range<u32>]) -> Vec<usize> {
    let blocks = BlockEnds::new(start_va, words);
    let mut ends = Vec::new();
    let mut start = 0;
    for end in 1..=words.len() {
        let pc = start_va + end as u32 * 4;
        let required = end == words.len()
            || static_entries.iter().any(|entries| entries.contains(&pc))
            || blocks.required(end);
        let optional = end - start >= SHARD_TARGET_WORDS && blocks.after_delay_slot(end);
        if required || optional {
            ends.push(end);
            start = end;
        }
    }
    ends
}

/// Where the dynamic lane's straight-line runs end within a block of words.
struct BlockEnds {
    start_va: u32,
    instrs: Vec<Instruction>,
    targets: BTreeSet<u32>,
}

impl BlockEnds {
    fn new(start_va: u32, words: &[u32]) -> Self {
        let instrs: Vec<_> = words
            .iter()
            .copied()
            .map(fn64_cpu_runtime::decode)
            .collect();
        let targets = instrs
            .iter()
            .enumerate()
            .filter_map(|(index, instr)| branch_target(instr, start_va + index as u32 * 4))
            .collect();
        Self {
            start_va,
            instrs,
            targets,
        }
    }

    fn va(&self, index: usize) -> u32 {
        self.start_va + index as u32 * 4
    }

    /// The dynamic lane ends every block that reaches word `end`.
    fn required(&self, end: usize) -> bool {
        let last = &self.instrs[end - 1];
        self.va(end).is_multiple_of(PAGE_BYTES)
            || (!last.has_delay_slot() && last.terminates_dynamic_basic_block())
    }

    /// Word `end` follows a delay slot nothing here jumps into.
    fn after_delay_slot(&self, end: usize) -> bool {
        end >= 2
            && self.instrs[end - 2].has_delay_slot()
            && !self.instrs[end - 1].has_delay_slot()
            && !self.targets.contains(&self.va(end - 1))
    }

    /// The most words that hold the delay slot of every control transfer among
    /// them. The whole straight-line run before a severed one is given up: a
    /// cut inside it would end a turn where the dynamic lane does not.
    fn owned_words(&self) -> usize {
        let len = self.instrs.len();
        let severed = |end: usize| self.instrs[end - 1].has_delay_slot();
        if len == 0 || !severed(len) {
            return len;
        }
        (1..len)
            .rev()
            .find(|&end| !severed(end) && (self.required(end) || self.after_delay_slot(end)))
            .unwrap_or(0)
    }
}

fn drop_images(
    plan: &mut OverlayPlan,
    reason: OverlayExclusion,
    mut unwanted: impl FnMut(&MaterializedPackedBank) -> bool,
) {
    let OverlayPlan {
        images, excluded, ..
    } = plan;
    images.retain(|image| {
        let drop = unwanted(image);
        if drop {
            excluded.push(reason);
        }
        !drop
    });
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
fn code_images(
    rom: &NormalizedRom,
    mapping: &PhysicalBank,
    extent: Range<u32>,
) -> Result<Vec<MaterializedPackedBank>, String> {
    let words = rom_words(rom, mapping, &extent)?;
    let runs = page_runs(extent.start, words.len(), |page| {
        looks_like_code(&words[page])
    });
    let mut images = Vec::new();
    for run in runs {
        let start_va = extent.start + run.start as u32 * 4;
        let owned = BlockEnds::new(start_va, &words[run.clone()]).owned_words();
        if owned == 0 {
            continue;
        }
        let block = MaterializedPackedBlock {
            start_va,
            words: words[run.start..run.start + owned].to_vec(),
        };
        images.push(MaterializedPackedBank {
            bank: mapping.bank.clone(),
            bank_id: dense_aot_artifact_bank_id(&rom.sha256, &mapping.bank, start_va, &block.words),
            blocks: vec![block],
        });
    }
    Ok(images)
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
    const MTC0_COMPARE: u32 = 0x4080_5800;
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

    /// Two overlays sharing one slot, with resident code under the slot.
    fn shared_slot(overlay_b: &[u32]) -> Fixture {
        let entry: &[u32] = &[ADDIU, JR_RA, 0];
        let under: &[u32] = &[0x2402_0055, JR_RA, 0];
        let overlay_a: &[u32] = &[0x2402_000a, ADDIU, ADDIU, ADDIU, JR_RA, 0];
        Fixture {
            rom: rom(&[
                (BOOT_ROM, entry),
                (BOOT_ROM + 0x104, under),
                (OVERLAY_A_ROM, overlay_a),
                (OVERLAY_B_ROM, overlay_b),
            ]),
            physical: vec![
                physical("boot", BOOT_ROM, ENTRY),
                physical("a", OVERLAY_A_ROM, SLOT),
                physical("b", OVERLAY_B_ROM, SLOT),
            ],
            materialized: vec![
                bank("boot", &[(ENTRY, entry), (SLOT + 4, under)]),
                bank(
                    "a",
                    &[(SLOT, &overlay_a[..1]), (SLOT + 16, &overlay_a[4..])],
                ),
                bank("b", &[(SLOT, overlay_b)]),
            ],
            text: TextExtents::new(),
        }
    }

    #[test]
    fn overlays_sharing_a_slot_are_both_native_and_the_boot_image_is_claimed() {
        let plan = shared_slot(&[0x2402_000b, JR_RA, 0]).plan();
        assert!(plan.excluded.is_empty());
        let images: Vec<_> = plan.images.iter().map(|b| (&*b.bank, extent(b))).collect();
        // The hull of `a` includes the words discovery left open.
        assert_eq!(images, [("a", SLOT..SLOT + 24), ("b", SLOT..SLOT + 12)]);
        assert_eq!(plan.resident.blocks.len(), 1);
        assert_eq!(plan.resident_entries, [SLOT + 4..SLOT + 16]);
        assert_eq!(plan.boot_pieces.len(), 1);
        assert_eq!(extent(&plan.boot_pieces[0].bank), SLOT..SLOT + 24);
        assert_eq!(extent(&plan.boot_pieces[0].native), SLOT + 4..SLOT + 16);
        let ids: BTreeSet<_> = plan.banks().iter().map(|bank| bank.bank_id).collect();
        assert_eq!(ids.len(), plan.banks().len());
        assert!(plan
            .emit()
            .unwrap()
            .iter()
            .all(|shard| shard.bank_index < 4));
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

        // `b` is what the cartridge copy already left in the slot.
        let mut fixture = shared_slot(&[0, 0x2402_0055, JR_RA, 0]);
        fixture.materialized.remove(1);
        let plan = fixture.plan();
        assert_eq!(plan.excluded, [OverlayExclusion::AmbiguousImage]);
        assert!(plan.images.is_empty() && plan.boot_pieces.is_empty());
        assert_eq!(plan.resident.blocks.len(), 2);
    }

    #[test]
    fn overlays_the_runtime_cannot_back_or_attribute_are_excluded() {
        let data = shared_slot(&[0x4c00_0000, JR_RA, 0]);
        assert_eq!(data.plan().excluded, [OverlayExclusion::NotCode]);

        let mut fixture = shared_slot(&[0x2402_000b, JR_RA, 0]);
        fixture.physical[2] = physical("b", OVERLAY_B_ROM, 0x0040_0000);
        fixture.materialized[2].blocks[0].start_va = 0x0040_0000;
        assert_eq!(fixture.plan().excluded, [OverlayExclusion::NotDirectMapped]);

        fixture.physical[2] = physical("b", OVERLAY_B_ROM, ENTRY);
        fixture.materialized[2].blocks[0].start_va = ENTRY;
        assert_eq!(fixture.plan().excluded, [OverlayExclusion::ContainsEntry]);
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
        let images = code_images(&rom, &mapping, 0x8010_0d00..0x8010_2d00).unwrap();
        assert_eq!(images.len(), 1, "a data page is not compiled");
        // The branch's delay slot is the first word of the page left out, so
        // the image ends after the last whole branch pair instead.
        let pair = (10..first + 1022).step_by(40).last().unwrap();
        let end = 0x8010_0d00 + (pair as u32 + 2) * 4;
        assert_eq!(extent(&images[0]), 0x8010_0d00..end);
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
        let images = code_images(&rom, &mapping, 0x8010_0000..end).unwrap();
        assert_eq!(images.len(), 2);
        assert!(extent(&images[0]).end < extent(&images[1]).start);
        for image in &images {
            // The emitter has no lookahead, so it refuses a severed transfer.
            let block = |block| DenseBlock {
                bank: image,
                bank_index: 1,
                first_shard: 0,
                block,
                next_word: None,
            };
            assert!(block(&image.blocks[0]).emit(&[]).is_ok());
            let mut severed = image.blocks[0].clone();
            severed.words.push(JR_RA);
            assert!(block(&severed).emit(&[]).is_err());
        }
    }

    #[test]
    fn a_severed_transfer_gives_up_its_whole_straight_line_run() {
        let owned = |words: &[u32]| BlockEnds::new(0x8010_0100, words).owned_words();
        assert_eq!(owned(&[ADDIU, JR_RA, 0, ADDIU]), 4);
        assert_eq!(owned(&[ADDIU, JR_RA, 0, ADDIU, ADDIU, JR_RA]), 3);
        assert_eq!(owned(&[ADDIU, MTC0_COMPARE, ADDIU, JR_RA]), 2);
        assert_eq!(owned(&[ADDIU, ADDIU, JR_RA]), 0);
        // `beq zero, zero` into the delay slot: a run can cross the cut there.
        assert_eq!(owned(&[JR_RA, 0, 0x1000_0001, 0, 0x1000_fffe, JR_RA]), 2);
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
    fn boot_pieces_follow_pages_without_splitting_touching_blocks() {
        let block = |start_va, words| MaterializedPackedBlock {
            start_va,
            words: vec![0; words],
        };
        let slot = 0x8000_0800..0x8000_5000;
        // Two touching blocks across a page boundary, and one alone.
        let blocks = [
            block(0x8000_0ff0, 3),
            block(0x8000_0ffc, 4),
            block(0x8000_2004, 1),
        ];
        assert_eq!(
            boot_piece_extents(&slot, &blocks),
            [
                0x8000_0800..0x8000_2000,
                0x8000_2000..0x8000_3000,
                0x8000_3000..0x8000_5000,
            ]
        );
        assert_eq!(boot_piece_extents(&slot, &[]), [slot]);
    }

    #[test]
    fn declared_text_widens_an_image_past_its_proven_blocks() {
        let mut fixture = shared_slot(&[0x2402_000b, JR_RA, 0]);
        fixture.text.insert("b".into(), SLOT..SLOT + 0x20);
        assert_eq!(extent(&fixture.plan().images[1]), SLOT..SLOT + 0x20);
        // A descriptor that does not cover the proven code is not about it.
        fixture.text.insert("b".into(), SLOT + 0x100..SLOT + 0x120);
        assert_eq!(extent(&fixture.plan().images[1]), SLOT..SLOT + 12);
    }

    #[test]
    fn shards_end_where_the_dynamic_lane_ends_a_block() {
        let mut words = vec![ADDIU; 1100];
        words[9] = MTC0_COMPARE;
        // After MTC0, before a static entry and at a page boundary.
        let start = 0x8000_0800;
        let entry = start + 40 * 4;
        assert_eq!(
            shard_ends(start, &words, &[entry..entry + 4]),
            [10, 40, 512, 1100]
        );
    }

    #[test]
    fn optional_cuts_follow_a_delay_slot_nothing_jumps_into() {
        let mut words = vec![ADDIU; 400];
        words[149] = JR_RA;
        words[199] = JR_RA;
        assert_eq!(shard_ends(0x8000_0000, &words, &[]), [151, 400]);
        // `b` from word 0 into the first delay slot, at word 150.
        words[0] = 0x1000_0000 | 149;
        assert_eq!(shard_ends(0x8000_0000, &words, &[]), [201, 400]);
    }
}

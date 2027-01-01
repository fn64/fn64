//! Load-only overlay mappings: what a descriptor proves when it carries no
//! section extents.
//!
//! [`crate::overlay_recipe::OverlayLoadRecipeV1`] promotes a table only when
//! every record supplies the full nine-role layout and all range equations
//! agree. Several ROM families never supply that layout. Batman of the Future
//! records a constant destination slot plus an allocation triple unrelated to
//! the loaded image; Bottom of the 9th records a name pointer where a
//! destination would sit, and resolves the address by name at run time. In
//! both, the text/data/bss extents are *absent from the ROM*, not encoded
//! differently.
//!
//! Refusing those tables outright loses a real fact: the ROM interval and, when
//! the descriptor carries one, the load address. This module recovers exactly
//! that fact and nothing more.
//!
//! What it deliberately does NOT do is convert into
//! [`crate::dense_aot_pack::DenseAotGenerationInput`]. That type requires all
//! six section fields and re-validates them, so feeding it a load-only mapping
//! would mean inventing extents and marking them proven -- the degradation
//! `overlay_recipe` exists to refuse. A load-only mapping is evidence for
//! bank composition and reporting; it is not a recompilation input, and the
//! absence of a `From` impl is the mechanism that keeps it out.

use crate::hardware_address::direct_mapped_physical_span;
use crate::overlay_regions::admitted_layout::{
    reconcile_admitted_layouts, AdmittedLayoutRefusal, OverlayExtent, OverlayLayout,
};
use crate::overlay_regions::{
    normalize_record_source_end, records_chain, CandidateTable, DestinationFieldSemantics,
    OverlayRecovery, TableAdmission,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub const OVERLAY_LOAD_MAPPING_SCHEMA_V1: &str = "fn64.overlay-load-mapping.v1";

/// One overlay's proven ROM interval, with its destination when the descriptor
/// supplies one.
///
/// `load_start` is `None` when the table's destination field cannot be a load
/// address -- Bottom of the 9th points it at the overlay's name string, and
/// those pointers pass every per-record plausibility check. A `None` here is a
/// measurement, not a missing value: the ROM interval is still proven, and no
/// consumer may default the address to zero, to the ROM offset, or to anything
/// else.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverlayLoadMappingV1 {
    pub schema: String,
    pub descriptor_rom_offset: u32,
    pub rom_start: u32,
    pub rom_end: u32,
    pub load_start: Option<u32>,
    /// The high-water mark of RDRAM this overlay is known to touch, when the
    /// descriptor proves one beyond the loaded image.
    ///
    /// A recipe gets this from `bss_end`. A load-only descriptor has no bss,
    /// but it may still carry an allocation extent -- Batman of the Future's
    /// records hold a `[w0, w0, w2]` triple, and in 3 of its 6 records `w2`
    /// reaches past the loaded image (rec1 to `0x8028e2a0`, against an image
    /// ending at `0x80230020`).
    ///
    /// `None` means the descriptor proves no reach beyond the image. It does
    /// NOT mean the overlay touches nothing further -- see
    /// [`Self::proven_reach_end`], which is why this is not an invalidation
    /// bound on its own.
    pub allocation_end: Option<u32>,
    pub loaded_sha256: String,
}

impl OverlayLoadMappingV1 {
    pub fn loaded_byte_len(&self) -> u32 {
        self.rom_end - self.rom_start
    }

    /// The destination interval, when the descriptor proved a load address.
    pub fn loaded_range(&self) -> Option<std::ops::Range<u32>> {
        let start = self.load_start?;
        Some(start..start.checked_add(self.loaded_byte_len())?)
    }

    /// The furthest RDRAM address this descriptor proves the overlay reaches:
    /// the loaded image, widened by any allocation extent it also declares.
    ///
    /// This is a *lower bound* on one overlay's true footprint. A recipe's
    /// `bss_end` is an upper bound, because the nine-role layout enumerates
    /// every section; a load-only descriptor enumerates nothing, so an
    /// unrecorded bss beyond this point cannot be ruled out.
    ///
    /// Per-overlay, that gap makes this unusable as an invalidation bound. Use
    /// [`shared_slot_invalidation_range`], which is sound for the swapping
    /// shape these tables actually have.
    pub fn proven_reach_end(&self) -> Option<u32> {
        let image_end = self.loaded_range()?.end;
        Some(match self.allocation_end {
            Some(allocation_end) => image_end.max(allocation_end),
            None => image_end,
        })
    }
}

/// The one invalidation range that is sound for a set of load-only overlays
/// sharing a single destination slot.
///
/// Per-overlay reach is only a lower bound (see [`OverlayLoadMappingV1::
/// proven_reach_end`]), so invalidating just one overlay's own extent could
/// leave stale bytes behind when a larger sibling is swapped out. The union
/// over every mapping avoids that entirely: all of them load to the same
/// address, so the union is exactly the region any activation can occupy, and
/// invalidating it is conservative for each one individually.
///
/// Measured on Batman of the Future: the four admitted overlays share the slot
/// `0x8022f2c0` and union to `[0x8022f2c0,0x80233380)` (0x40c0 bytes). Two of
/// those four reach past their own loaded image via the allocation extent
/// (rec1 to `0x80231d50` against an image ending `0x802304b0`), which is
/// precisely why a per-overlay extent is not safe to invalidate on.
///
/// The union is over the ADMITTED records, which is what the lane composes.
/// Batman's raw array holds six records; discovery locks onto a phase two
/// records in and admits four. A union over records the lane never
/// materializes would describe memory no activation here can occupy.
///
/// Returns `None` unless every mapping proved a load address AND they all
/// share one: distinct destinations mean the overlays are not contending for a
/// single slot, so a union over them would invalidate unrelated memory and no
/// longer describes what a swap actually replaces.
pub fn shared_slot_invalidation_range(
    mappings: &[OverlayLoadMappingV1],
) -> Option<std::ops::Range<u32>> {
    let ranges = per_slot_invalidation_ranges(mappings)?;
    let [range] = ranges.as_slice() else {
        return None;
    };
    Some(range.clone())
}

/// One invalidation range per destination slot.
///
/// [`shared_slot_invalidation_range`] requires the whole table to contend for
/// a single slot, which is stricter than the soundness argument needs. A table
/// may hold several independent slots -- Cruis'n USA has two overlays sharing
/// `0x80025c80` and a third alone at `0x80000480`; Flying Dragon has two fully
/// disjoint destinations. Those are resident overlays, not one swapping
/// engine, and refusing them lost information that was there to be had.
///
/// Grouping by slot preserves the argument exactly: within a group the union
/// covers every byte any activation can occupy, and swapping one member
/// clears whatever a larger sibling wrote. Between groups nothing is shared,
/// so no group's range may cover another's -- a group whose union reached into
/// a neighbour's slot would over-invalidate live memory belonging to an
/// overlay that was never swapped, so overlapping groups return `None`.
///
/// Ranges come back sorted by slot, and every mapping must have proved a
/// destination: a table with even one name-pointer record cannot be reasoned
/// about this way.
pub fn per_slot_invalidation_ranges(
    mappings: &[OverlayLoadMappingV1],
) -> Option<Vec<std::ops::Range<u32>>> {
    if mappings.is_empty() {
        return None;
    }
    let mut ends: BTreeMap<u32, u32> = BTreeMap::new();
    for mapping in mappings {
        let slot = mapping.load_start?;
        let end = mapping.proven_reach_end()?;
        ends.entry(slot)
            .and_modify(|current| *current = (*current).max(end))
            .or_insert(end);
    }
    let ranges: Vec<std::ops::Range<u32>> =
        ends.into_iter().map(|(slot, end)| slot..end).collect();
    if ranges
        .windows(2)
        .any(|pair| pair[1].start < pair[0].end)
    {
        return None;
    }
    Some(ranges)
}

/// Connected-arena invalidation ranges for proven load-only overlays.
///
/// Unlike [`per_slot_invalidation_ranges`], which refuses overlapping distinct
/// load addresses so an unverified table cannot conflate unrelated slots, this
/// merges overlapping proven intervals `[load_start, proven_reach_end)` into
/// disjoint connected arenas `[arena_start, arena_end)`.
///
/// Intended strictly for overlay sets whose destinations have already been
/// independently proven (for example, by `scan_recovered_overlay_regions`
/// matching `delta_vote` or corroborated CFG against descriptor fields) where
/// a hierarchical overlay loader nests sub-overlays inside a larger mode
/// overlay's arena. Every overlay in an arena gets `arena_end` as its
/// conservative invalidation high-water mark so swapping any member clears
/// everything above its `load_start` in that arena, while disjoint arenas
/// remain independent.
///
/// Returns `None` if `mappings` is empty, any mapping lacks a proven
/// destination or overflows, or any merged arena fails KSEG direct-mapped
/// physical span validation.
pub fn arena_invalidation_ranges(
    mappings: &[OverlayLoadMappingV1],
) -> Option<Vec<std::ops::Range<u32>>> {
    if mappings.is_empty() {
        return None;
    }
    let mut intervals: Vec<(u32, u32)> = Vec::with_capacity(mappings.len());
    for mapping in mappings {
        let start = mapping.load_start?;
        let end = mapping.proven_reach_end()?;
        if end <= start {
            return None;
        }
        intervals.push((start, end));
    }
    intervals.sort_unstable();
    let mut arenas: Vec<std::ops::Range<u32>> = Vec::new();
    for (start, end) in intervals {
        if let Some(last) = arenas.last_mut() {
            if start < last.end {
                last.end = last.end.max(end);
                continue;
            }
        }
        arenas.push(start..end);
    }
    if arenas
        .iter()
        .any(|arena| direct_mapped_physical_span(arena.start, arena.end).is_none())
    {
        return None;
    }
    Some(arenas)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OverlayLoadMappingError {
    NoUniqueAdmittedTable {
        admitted: usize,
        refusal: AdmittedLayoutRefusal,
    },
    DescriptorAddressOverflow {
        record: usize,
    },
    DescriptorOutsideRom {
        record: usize,
    },
    /// The recovered record disagrees with the descriptor words it names --
    /// the same guard `overlay_recipe` applies, kept here so a weaker product
    /// is not also a less-checked one.
    SourceFieldsChanged {
        record: usize,
    },
    InvalidRomInterval {
        record: usize,
    },
}

/// Whether the table's destination field can be a load address at all.
///
/// Admission proves each destination is a plausible RDRAM address; it does not
/// prove the field means "destination". Bottom of the 9th points that field at
/// the overlay's name string, and those pointers pass every per-record check.
///
/// Two overlays resident at once cannot occupy the same bytes, so real
/// destinations either stay disjoint or repeat one address exactly (a reused
/// slot -- the swapping-engine shape `overlay_regions` already recognizes). A
/// name table satisfies neither: its pointers step by a few bytes per entry
/// while the images are kilobytes, so consecutive images would overlap almost
/// entirely at distinct addresses.
///
/// Returns false only for that partial-overlap shape, so the check costs
/// nothing for tables that are genuinely load descriptors.
pub(crate) fn destinations_are_loadable(table: &CandidateTable) -> bool {
    let mut ends: BTreeMap<u32, u32> = BTreeMap::new();
    for record in &table.records {
        let Some(len) = record.rom_end.checked_sub(record.rom_start) else {
            continue;
        };
        let Some(end) = record.vram_dest.checked_add(len) else {
            continue;
        };
        ends.entry(record.vram_dest)
            .and_modify(|current| *current = (*current).max(end))
            .or_insert(end);
    }
    let images: Vec<(u32, u32)> = ends.into_iter().collect();
    // After collapsing reused slots to the furthest end per distinct start,
    // anything genuinely loadable is disjoint. A swapping engine leaves a
    // single entry and passes trivially; a name table leaves one entry per
    // record, still overlapping, and fails.
    images.windows(2).all(|pair| pair[1].0 >= pair[0].1)
}

/// Unique shared-slot VA independently inferred by `delta_vote` for a
/// named-segment chaining table whose destination column is provably not a
/// load address (e.g. a table carrying segment-name string pointers).
///
/// Requires ALL of:
/// - `admission.admitted` is true,
/// - `records_chain(&admission.table)` (contiguous ROM partition, zero gaps),
/// - `!destinations_are_loadable(&admission.table)` (destination column cannot
///   be load addresses),
/// - `>= 3` distinct records independently win `delta_vote` at one unique
///   word-aligned direct-mapped KSEG0 RDRAM VA `slot_va`, with NO other VA
///   winning `>= 2` distinct records in the table.
pub(crate) fn named_segment_shared_slot_va(admission: &TableAdmission) -> Option<u32> {
    if !admission.admitted
        || !records_chain(&admission.table)
        || destinations_are_loadable(&admission.table)
        || admission.table.records.len() != admission.region_deltas.len()
    {
        return None;
    }
    let mut counts: BTreeMap<u32, usize> = BTreeMap::new();
    for (record, delta_outcome) in admission
        .table
        .records
        .iter()
        .zip(&admission.region_deltas)
    {
        let Some((delta, va_start)) = *delta_outcome else {
            continue;
        };
        if record.rom_start.wrapping_add(delta) != va_start || !va_start.is_multiple_of(4) {
            continue;
        }
        let Some(va_end) = va_start.checked_add(record.byte_len()) else {
            continue;
        };
        if !(0x8000_0000..0xa000_0000).contains(&va_start)
            || direct_mapped_physical_span(va_start, va_end).is_none()
        {
            continue;
        }
        *counts.entry(va_start).or_insert(0) += 1;
    }
    let multi: Vec<(u32, usize)> = counts
        .into_iter()
        .filter(|&(_, count)| count >= 2)
        .collect();
    match multi.as_slice() {
        [(slot_va, count)] if *count >= 3 => Some(*slot_va),
        _ => None,
    }
}

/// The `[start, start, end]` allocation triple a record opens with, if it has
/// one, OR the `vram_bss_end` word in a four-word Layout-4 `(vram_data_end,
/// vram_bss_end, rom_start, rom_end)` ExclusiveEnd descriptor.
///
/// The repeated first word is the whole evidence. One address sitting above
/// another proves nothing -- any two unrelated pointers do that -- but a value
/// stated twice and then bounded is a start/start/end triple, which is how
/// Batman of the Future's records open. Requiring the repetition keeps this
/// from promoting an arbitrary descriptor word into a memory bound.
///
/// Only reads words the record's own stride spans, so a narrower table (Bottom
/// of the 9th's four-word records) yields `None` instead of reading its
/// neighbour's fields.
fn allocation_extent<F>(
    read: &F,
    table: &CandidateTable,
    raw_dest: u32,
) -> Result<Option<u32>, OverlayLoadMappingError>
where
    F: Fn(u32) -> Result<u32, OverlayLoadMappingError>,
{
    // Layout 4 ExclusiveEnd: `(vram_data_end, vram_bss_end, rom_start, rom_end)`.
    if table.destination_field == DestinationFieldSemantics::ExclusiveEnd
        && table.field_vram_dest.checked_add(8) == Some(table.field_rom_start)
        && table.field_rom_start.checked_add(4) == Some(table.field_rom_end)
    {
        let bss_end = read(table.field_vram_dest + 4)?;
        if bss_end.is_multiple_of(4) && bss_end >= raw_dest && bss_end <= 0x8080_0000 {
            return Ok(Some(bss_end));
        }
    }
    // The triple occupies words 0..3; the record must also still contain the
    // ROM/destination fields the table already names.
    const TRIPLE_WORDS: u32 = 3;
    if table.record_stride < TRIPLE_WORDS * 4 {
        return Ok(None);
    }
    let occupied = [
        table.field_rom_start,
        table.field_rom_end,
        table.field_vram_dest,
    ];
    if occupied
        .iter()
        .any(|offset| *offset < TRIPLE_WORDS * 4)
    {
        // The triple's words are the same words the table reads as ROM
        // bounds or destination, so there is no separate allocation here.
        return Ok(None);
    }
    let start = read(0)?;
    let repeated = read(4)?;
    let end = read(8)?;
    if start != repeated || end <= start {
        return Ok(None);
    }
    Ok(Some(end))
}

/// Recover load-only mappings from one already-recovered table.
///
/// Every record is re-read from the ROM at its descriptor offset and checked
/// against the recovered candidate, so a mapping never reports geometry the
/// descriptor words do not still say.
pub fn parse_overlay_load_mappings_v1(
    rom_bytes: &[u8],
    table: &CandidateTable,
) -> Result<Vec<OverlayLoadMappingV1>, OverlayLoadMappingError> {
    let loadable = destinations_are_loadable(table);
    let mut mappings = Vec::with_capacity(table.records.len());
    for (record_index, candidate) in table.records.iter().enumerate() {
        let record_delta = u32::try_from(record_index)
            .ok()
            .and_then(|index| index.checked_mul(table.record_stride))
            .ok_or(OverlayLoadMappingError::DescriptorAddressOverflow {
                record: record_index,
            })?;
        let descriptor_rom_offset = table.table_rom_offset.checked_add(record_delta).ok_or(
            OverlayLoadMappingError::DescriptorAddressOverflow {
                record: record_index,
            },
        )?;
        let read = |field_offset: u32| -> Result<u32, OverlayLoadMappingError> {
            let offset = descriptor_rom_offset.checked_add(field_offset).ok_or(
                OverlayLoadMappingError::DescriptorAddressOverflow {
                    record: record_index,
                },
            )?;
            rom_bytes
                .get(offset as usize..offset as usize + 4)
                .map(|word| u32::from_be_bytes(word.try_into().unwrap()))
                .ok_or(OverlayLoadMappingError::DescriptorOutsideRom {
                    record: record_index,
                })
        };

        let rom_start = read(table.field_rom_start)?;
        let raw_rom_end = read(table.field_rom_end)?;
        let Some(rom_end) =
            normalize_record_source_end(rom_start, raw_rom_end, table.source_end_field)
        else {
            return Err(OverlayLoadMappingError::SourceFieldsChanged {
                record: record_index,
            });
        };
        if (rom_start, rom_end) != (candidate.rom_start, candidate.rom_end) {
            return Err(OverlayLoadMappingError::SourceFieldsChanged {
                record: record_index,
            });
        }
        if rom_end <= rom_start || rom_end as usize > rom_bytes.len() {
            return Err(OverlayLoadMappingError::InvalidRomInterval {
                record: record_index,
            });
        }
        let raw_dest = read(table.field_vram_dest)?;
        let descriptor_start = match table.destination_field {
            DestinationFieldSemantics::Start => Some(raw_dest),
            DestinationFieldSemantics::ExclusiveEnd => raw_dest.checked_sub(rom_end - rom_start),
        };
        if descriptor_start != Some(candidate.vram_dest) {
            return Err(OverlayLoadMappingError::SourceFieldsChanged {
                record: record_index,
            });
        }

        // An allocation extent, when the record's own words prove one.
        //
        // Batman of the Future's records open with `[w0, w0, w2]`: a repeated
        // start and a bound above it. That repetition is the evidence -- a
        // single word above another proves nothing, but a value stated twice
        // and then bounded is a start/start/end triple, and in 3 of its 6
        // records `w2` reaches past the loaded image.
        //
        // Recovered only from words the stride actually spans, and only from a
        // record whose first two words agree. Anything else leaves this None
        // rather than promoting an arbitrary word to a memory bound.
        let allocation_end = allocation_extent(&read, table, raw_dest)?;

        // `overlay_regions` has already normalized the destination to a start
        // address under the table's semantics, so the normalized value -- not a
        // re-read of the raw field -- is what a mapping would report.
        //
        // But admission does not prove that field IS a destination. Bottom of
        // the 9th stores a pointer to the overlay's NAME there ("bb2code",
        // "tpitcode"): plausible RDRAM addresses that pass every per-record
        // check, so the table is admitted and `vram_dest` is a string pointer.
        // Reporting it as a load address would be a confident falsehood, which
        // is worse than the refusal this product replaces.
        //
        // Destinations of a real load do not overlap: two overlays resident at
        // once cannot occupy the same bytes, and a reused slot repeats one
        // address exactly rather than sliding by a few bytes. A name table
        // fails both ways at once -- its pointers step by string lengths, so
        // consecutive images at those addresses would overlap almost entirely.
        // `destinations_are_loadable` below tests exactly that, table-wide.
        let load_start = loadable.then_some(candidate.vram_dest);

        let loaded = rom_bytes.get(rom_start as usize..rom_end as usize).ok_or(
            OverlayLoadMappingError::DescriptorOutsideRom {
                record: record_index,
            },
        )?;
        mappings.push(OverlayLoadMappingV1 {
            schema: OVERLAY_LOAD_MAPPING_SCHEMA_V1.to_string(),
            descriptor_rom_offset,
            rom_start,
            rom_end,
            load_start,
            allocation_end,
            loaded_sha256: format!("{:x}", Sha256::digest(loaded)),
        });
    }
    Ok(mappings)
}

/// Recover load-only mappings from one admitted layout. Multiple equivalent
/// or subsumed tables may prove that layout. The missing upper bound on writes
/// prevents inferring that independent layouts can safely be combined.
pub fn admitted_overlay_load_mappings_v1(
    rom_bytes: &[u8],
    recovery: &OverlayRecovery,
) -> Result<Vec<OverlayLoadMappingV1>, OverlayLoadMappingError> {
    reconcile_admitted_layouts(
        rom_bytes,
        recovery,
        parse_overlay_load_mappings_v1,
        |mapping| {
            Some((
                mapping.descriptor_rom_offset,
                OverlayLayout {
                    rom: mapping.rom_start..mapping.rom_end,
                    load_start: mapping.load_start?,
                    extent: OverlayExtent::LoadOnly {
                        allocation_end: mapping.allocation_end,
                    },
                },
            ))
        },
        |admitted, refusal| OverlayLoadMappingError::NoUniqueAdmittedTable { admitted, refusal },
    )
}

/// Recover load-only mappings for an explicit set of already-proven physical
/// overlay banks `(rom_start, rom_end, va_start)`.
///
/// Unlike [`admitted_overlay_load_mappings_v1`], which validates every raw
/// candidate record across admitted tables before any bank is proven, this
/// resolves only the proven `(rom_start, rom_end, va_start)` overlays that
/// `scan_recovered_overlay_regions` already admitted into `FactDb`:
///
/// - Rejects if there are no admitted tables or if any two admitted tables
///   disagree on the destination of any shared ROM interval (matching
///   `scan_recovered_overlay_regions`'s contradiction rule).
/// - Re-reads every matching descriptor record from `rom_bytes` and enforces
///   the same source-field, destination-field, and ROM-bounds checks as
///   [`parse_overlay_load_mappings_v1`].
/// - Requires every requested `(rom_start, rom_end, va_start)` to match an
///   admitted descriptor record whose normalized destination equals `va_start`,
///   and checks that the resulting reach stays within `recovery.config`'s
///   direct-mapped KSEG window.
/// - Preserves any `[start, start, end]` `allocation_end` proven by a matching
///   record (taking the furthest reach if stride-aliased tables describe the
///   same record).
pub fn proven_overlay_load_mappings_v1(
    rom_bytes: &[u8],
    recovery: &OverlayRecovery,
    proven_overlays: &[(u32, u32, u32)],
) -> Result<Vec<OverlayLoadMappingV1>, OverlayLoadMappingError> {
    let mut admitted: Vec<_> = recovery.admissions.iter().filter(|a| a.admitted).collect();
    let admitted_count = admitted.len();
    let refuse = |refusal| OverlayLoadMappingError::NoUniqueAdmittedTable {
        admitted: admitted_count,
        refusal,
    };
    if admitted.is_empty() {
        return Err(refuse(AdmittedLayoutRefusal::NoAdmittedTable));
    }
    if proven_overlays.is_empty() {
        return Err(refuse(AdmittedLayoutRefusal::UnprovenLoadDestination));
    }
    admitted.sort_by_key(|a| {
        let table = &a.table;
        (
            table.table_rom_offset,
            table.record_stride,
            table.field_rom_start,
            table.field_rom_end,
            table.field_vram_dest,
            table.source_end_field,
            table.destination_field,
        )
    });

    // Reject any destination contradiction across admitted tables, mirroring
    // `scan_recovered_overlay_regions::contradicting_destination`.
    let mut agreed_dest: BTreeMap<(u32, u32), u32> = BTreeMap::new();
    for admission in &admitted {
        for record in &admission.table.records {
            let key = (record.rom_start, record.rom_end);
            if let Some(&existing) = agreed_dest.get(&key) {
                if existing != record.vram_dest {
                    return Err(refuse(AdmittedLayoutRefusal::ConflictingSectionBounds));
                }
            } else {
                agreed_dest.insert(key, record.vram_dest);
            }
        }
    }

    // Require distinct, non-overlapping ROM source intervals across the proven set.
    let mut requested: BTreeMap<(u32, u32), u32> = BTreeMap::new();
    for &(rom_start, rom_end, va_start) in proven_overlays {
        if rom_end <= rom_start
            || requested.insert((rom_start, rom_end), va_start).is_some()
        {
            return Err(refuse(AdmittedLayoutRefusal::OverlappingRomSource));
        }
    }
    let mut previous_end = 0u32;
    for &(start, end) in requested.keys() {
        if start < previous_end {
            return Err(refuse(AdmittedLayoutRefusal::OverlappingRomSource));
        }
        previous_end = end;
    }

    // Re-read and verify every admitted occurrence of each requested interval.
    let mut resolved: BTreeMap<(u32, u32), OverlayLoadMappingV1> = BTreeMap::new();
    for admission in &admitted {
        let table = &admission.table;
        let named_shared_slot = named_segment_shared_slot_va(admission);
        for (record_index, candidate) in table.records.iter().enumerate() {
            let key = (candidate.rom_start, candidate.rom_end);
            let Some(&expected_va) = requested.get(&key) else {
                continue;
            };
            let record_delta = u32::try_from(record_index)
                .ok()
                .and_then(|index| index.checked_mul(table.record_stride))
                .ok_or(OverlayLoadMappingError::DescriptorAddressOverflow {
                    record: record_index,
                })?;
            let descriptor_rom_offset = table.table_rom_offset.checked_add(record_delta).ok_or(
                OverlayLoadMappingError::DescriptorAddressOverflow {
                    record: record_index,
                },
            )?;
            let read = |field_offset: u32| -> Result<u32, OverlayLoadMappingError> {
                let offset = descriptor_rom_offset.checked_add(field_offset).ok_or(
                    OverlayLoadMappingError::DescriptorAddressOverflow {
                        record: record_index,
                    },
                )?;
                rom_bytes
                    .get(offset as usize..offset as usize + 4)
                    .map(|word| u32::from_be_bytes(word.try_into().unwrap()))
                    .ok_or(OverlayLoadMappingError::DescriptorOutsideRom {
                        record: record_index,
                    })
            };

            let rom_start = read(table.field_rom_start)?;
            let raw_rom_end = read(table.field_rom_end)?;
            let Some(rom_end) =
                normalize_record_source_end(rom_start, raw_rom_end, table.source_end_field)
            else {
                return Err(OverlayLoadMappingError::SourceFieldsChanged {
                    record: record_index,
                });
            };
            if (rom_start, rom_end) != key {
                return Err(OverlayLoadMappingError::SourceFieldsChanged {
                    record: record_index,
                });
            }
            if rom_end <= rom_start || rom_end as usize > rom_bytes.len() {
                return Err(OverlayLoadMappingError::InvalidRomInterval {
                    record: record_index,
                });
            }
            let raw_dest = read(table.field_vram_dest)?;
            let descriptor_start = match table.destination_field {
                DestinationFieldSemantics::Start => Some(raw_dest),
                DestinationFieldSemantics::ExclusiveEnd => raw_dest.checked_sub(rom_end - rom_start),
            };
            if descriptor_start != Some(candidate.vram_dest) {
                return Err(OverlayLoadMappingError::SourceFieldsChanged {
                    record: record_index,
                });
            }
            let named_slot_matches = named_shared_slot == Some(expected_va)
                && admission
                    .region_deltas
                    .get(record_index)
                    .copied()
                    .flatten()
                    .is_some_and(|(delta, va)| {
                        va == expected_va && rom_start.wrapping_add(delta) == expected_va
                    });
            if candidate.vram_dest != expected_va && !named_slot_matches {
                return Err(refuse(AdmittedLayoutRefusal::UnprovenLoadDestination));
            }

            let allocation_end = allocation_extent(&read, table, raw_dest)?;
            let image_end = expected_va
                .checked_add(rom_end - rom_start)
                .ok_or_else(|| refuse(AdmittedLayoutRefusal::OutsideAddressWindow))?;
            let reach_end = match allocation_end {
                Some(end) => image_end.max(end),
                None => image_end,
            };
            if expected_va < recovery.config.vram_lo
                || reach_end > recovery.config.vram_hi
                || direct_mapped_physical_span(expected_va, reach_end).is_none()
            {
                return Err(refuse(AdmittedLayoutRefusal::OutsideAddressWindow));
            }

            let loaded = rom_bytes.get(rom_start as usize..rom_end as usize).ok_or(
                OverlayLoadMappingError::DescriptorOutsideRom {
                    record: record_index,
                },
            )?;
            match resolved.get_mut(&key) {
                Some(existing) => {
                    if descriptor_rom_offset < existing.descriptor_rom_offset {
                        existing.descriptor_rom_offset = descriptor_rom_offset;
                    }
                    existing.allocation_end = match (existing.allocation_end, allocation_end) {
                        (Some(a), Some(b)) => Some(a.max(b)),
                        (Some(a), None) => Some(a),
                        (None, Some(b)) => Some(b),
                        (None, None) => None,
                    };
                }
                None => {
                    resolved.insert(
                        key,
                        OverlayLoadMappingV1 {
                            schema: OVERLAY_LOAD_MAPPING_SCHEMA_V1.to_string(),
                            descriptor_rom_offset,
                            rom_start,
                            rom_end,
                            load_start: Some(expected_va),
                            allocation_end,
                            loaded_sha256: format!("{:x}", Sha256::digest(loaded)),
                        },
                    );
                }
            }
        }
    }

    if resolved.len() != requested.len() {
        return Err(refuse(AdmittedLayoutRefusal::UnprovenLoadDestination));
    }
    Ok(resolved.into_values().collect())
}

#[cfg(test)]
mod tests;

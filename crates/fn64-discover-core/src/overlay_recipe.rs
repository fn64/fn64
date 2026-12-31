//! Typed materialization recipes for the public libultra overlay sequence.
//!
//! A recovered three-field table proves only a ROM interval and load address.
//! AKI-family records carry the complete nine-word layout described by the
//! public overlay-loading sequence: ROM bounds, loaded image start, text/data
//! cache extents, and the zeroed BSS extent. This module promotes that wider
//! shape only when every role is present and all independent range equations
//! agree. Compact records encode the equal load and text starts once.

pub use crate::overlay_regions::admitted_layout::AdmittedLayoutRefusal;
use crate::overlay_regions::admitted_layout::{
    reconcile_admitted_layouts, OverlayExtent, OverlayLayout,
};
use crate::overlay_regions::{
    CandidateTable, DestinationFieldSemantics, OverlayRecovery, SourceEndSemantics,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const OVERLAY_RECIPE_SCHEMA_V1: &str = "fn64.overlay-load-recipe.v1";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverlayLoadRecipeV1 {
    pub schema: String,
    pub descriptor_rom_offset: u32,
    pub rom_start: u32,
    pub rom_end: u32,
    pub load_start: u32,
    pub text_start: u32,
    pub text_end: u32,
    pub data_start: u32,
    pub data_end: u32,
    pub bss_start: u32,
    pub bss_end: u32,
    pub loaded_sha256: String,
    /// SHA-256 of the TEXT extent only, i.e. `[text_start, text_end)`.
    ///
    /// `loaded_sha256` covers the whole loaded image, which includes the
    /// overlay's data section. A correct program writes its own data at
    /// runtime -- WM2000 stores four bytes at `0x80107efc`, inside overlay 0's
    /// `0x9eb0`-byte data span -- so a whole-image digest cannot survive
    /// execution. Only the text extent is immutable, so only it can identify a
    /// generation across time.
    pub text_sha256: String,
}

/// Shard granularity the dense-AOT pack tiles generations with.
pub const DENSE_SHARD_BYTES: u32 = 64 * 1024;

/// How many ROM bytes of an overlay a GENERATION covers.
///
/// A generation covers the overlay's TEXT, not its whole loaded image: the
/// data section is mutable, and a correct program writes it at runtime, so a
/// generation digested over it cannot survive execution. WM2000 stores four
/// bytes at VA `0x80107efc` inside overlay 0's data span, which invalidated
/// the whole generation and stopped the certified route.
///
/// This is EXACTLY the text length -- never rounded to a shard boundary.
///
/// Rounding up to whole shards was the earlier rule, on the belief that a
/// generation's image had to end on a shard boundary for the shard list to
/// tile. It does not. `PrecompiledGeneration::new`
/// (`fn64-cpu-runtime/src/generation/mod.rs:109-126`) requires only that shards
/// tile contiguously from `image_start` and COVER `image_end`; the final shard
/// may legitimately overhang, because "the digest covers
/// `[image_start, image_end)` only, which is precisely why a generation may end
/// mid-shard without weakening what it asserts."
///
/// Rounding up therefore bought nothing and cost correctness: it pulled the
/// overlay's own mutable DATA back inside the digested extent, which is the
/// exact failure this function exists to prevent. On WM2000 it put `0x2c80`
/// data bytes into overlay 0's digest and `0x5550` into overlay 3's. Once the
/// guest wrote its own data there, re-entering that overlay's TEXT could never
/// re-activate: the certified route died at `0x800E1FAC` -- an address inside
/// overlay 0's text -- because all three generations containing it digested
/// bytes the guest had legitimately written.
///
/// Every consumer derives from this one function so they cannot disagree --
/// the dense pack, the topology, the runtime catalog and the emitted pack all
/// fold shard extents into digests that must match.
pub fn generation_source_span(recipe: &OverlayLoadRecipeV1) -> u32 {
    recipe.text_end - recipe.load_start
}

impl OverlayLoadRecipeV1 {
    pub fn loaded_byte_len(&self) -> u32 {
        self.rom_end - self.rom_start
    }

    pub fn executable_byte_len(&self) -> u32 {
        self.text_end - self.text_start
    }

    pub fn executable_range(&self) -> std::ops::Range<u32> {
        self.text_start..self.text_end
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OverlayRecipeError {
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
    SourceFieldsChanged {
        record: usize,
    },
    UnalignedField {
        record: usize,
        value: u32,
    },
    InvalidRangeRelations {
        record: usize,
    },
    LoadedExtentMismatch {
        record: usize,
    },
}

fn read_u32(bytes: &[u8], offset: u32) -> Option<u32> {
    bytes
        .get(offset as usize..offset as usize + 4)
        .map(|word| u32::from_be_bytes(word.try_into().unwrap()))
}

/// Parse nine-role records, including compact records with a single
/// load/text start. Both forms must satisfy the same section equations.
/// The table's phase-adjusted `field_rom_start` identifies the first semantic
/// word; consecutive semantic records remain exactly `record_stride` apart.
pub fn parse_overlay_load_recipes_v1(
    rom_bytes: &[u8],
    table: &CandidateTable,
) -> Result<Vec<OverlayLoadRecipeV1>, OverlayRecipeError> {
    let compact = table.record_stride == 8 * 4;
    // Nine-word section records store `load_start == text_start` at `+8` and
    // `+12`, so a layout-3 candidate table (`field_vram_dest == +12`) refers
    // to the same record; all nine range equations below still enforce
    // `load_start == text_start == candidate.vram_dest`.
    let vram_field_matches = table.field_rom_start.checked_add(8) == Some(table.field_vram_dest)
        || (!compact && table.field_rom_start.checked_add(12) == Some(table.field_vram_dest));
    if (!compact && table.record_stride < 9 * 4)
        || table.field_rom_start.checked_add(4) != Some(table.field_rom_end)
        || !vram_field_matches
        || table.source_end_field != SourceEndSemantics::ExclusiveEnd
    {
        return Err(OverlayRecipeError::InvalidRangeRelations { record: 0 });
    }
    let mut recipes = Vec::with_capacity(table.records.len());
    for (record_index, candidate) in table.records.iter().enumerate() {
        let record_delta = u32::try_from(record_index)
            .ok()
            .and_then(|index| index.checked_mul(table.record_stride))
            .ok_or(OverlayRecipeError::DescriptorAddressOverflow {
                record: record_index,
            })?;
        let descriptor_rom_offset = table
            .table_rom_offset
            .checked_add(record_delta)
            .and_then(|base| base.checked_add(table.field_rom_start))
            .ok_or(OverlayRecipeError::DescriptorAddressOverflow {
                record: record_index,
            })?;
        let mut fields = [0u32; 9];
        for (field_index, field) in fields.iter_mut().enumerate() {
            let index = if compact && field_index >= 3 {
                field_index - 1
            } else {
                field_index
            };
            let offset = descriptor_rom_offset
                .checked_add(index as u32 * 4)
                .ok_or(OverlayRecipeError::DescriptorAddressOverflow {
                    record: record_index,
                })?;
            *field =
                read_u32(rom_bytes, offset).ok_or(OverlayRecipeError::DescriptorOutsideRom {
                    record: record_index,
                })?;
        }
        let [rom_start, rom_end, load_start, text_start, text_end, data_start, data_end, bss_start, bss_end] =
            fields;
        if table.source_end_field != SourceEndSemantics::ExclusiveEnd
            || table.destination_field != DestinationFieldSemantics::Start
            || (rom_start, rom_end, load_start)
                != (candidate.rom_start, candidate.rom_end, candidate.vram_dest)
        {
            return Err(OverlayRecipeError::SourceFieldsChanged {
                record: record_index,
            });
        }
        if let Some(value) = fields
            .iter()
            .copied()
            .find(|value| !value.is_multiple_of(4))
        {
            return Err(OverlayRecipeError::UnalignedField {
                record: record_index,
                value,
            });
        }
        if load_start != text_start
            || text_start >= text_end
            || text_end != data_start
            || data_start > data_end
            || data_end != bss_start
            || bss_start > bss_end
        {
            return Err(OverlayRecipeError::InvalidRangeRelations {
                record: record_index,
            });
        }
        if rom_end.checked_sub(rom_start) != data_end.checked_sub(load_start) {
            return Err(OverlayRecipeError::LoadedExtentMismatch {
                record: record_index,
            });
        }
        let loaded = rom_bytes.get(rom_start as usize..rom_end as usize).ok_or(
            OverlayRecipeError::DescriptorOutsideRom {
                record: record_index,
            },
        )?;
        recipes.push(OverlayLoadRecipeV1 {
            schema: OVERLAY_RECIPE_SCHEMA_V1.to_string(),
            descriptor_rom_offset,
            rom_start,
            rom_end,
            load_start,
            text_start,
            text_end,
            data_start,
            data_end,
            bss_start,
            bss_end,
            loaded_sha256: format!("{:x}", Sha256::digest(loaded)),
            text_sha256: {
                // text_start/text_end are VIRTUAL; convert to the ROM window
                // the loaded slice already represents.
                // Must span exactly what a GENERATION covers, which is the
                // bare text extent. A generation folds this digest into its
                // identity, so any disagreement here would never match the
                // bytes the generation admits.
                //
                // Computed inline rather than via `generation_source_span`
                // because the recipe is still being constructed here. It must
                // stay identical to that function: the exact text length, with
                // no shard rounding, so the overlay's mutable data never lands
                // inside the digested extent.
                let span = text_end - load_start;
                let text_rom_start = rom_start;
                let text_rom_end = rom_start + span;
                let text = rom_bytes
                    .get(text_rom_start as usize..text_rom_end as usize)
                    .ok_or(OverlayRecipeError::DescriptorOutsideRom {
                        record: record_index,
                    })?;
                format!("{:x}", Sha256::digest(text))
            },
        });
    }
    Ok(recipes)
}

/// Recover recipes from one admitted layout. Multiple tables can describe
/// the same records or independent slots, whose write extents may overlap within
/// one KSEG but never alias across two.
pub fn admitted_overlay_load_recipes_v1(
    rom_bytes: &[u8],
    recovery: &OverlayRecovery,
) -> Result<Vec<OverlayLoadRecipeV1>, OverlayRecipeError> {
    reconcile_admitted_layouts(
        rom_bytes,
        recovery,
        parse_overlay_load_recipes_v1,
        |recipe| {
            Some((
                recipe.descriptor_rom_offset,
                OverlayLayout {
                    rom: recipe.rom_start..recipe.rom_end,
                    load_start: recipe.load_start,
                    extent: OverlayExtent::Sections {
                        text_end: recipe.text_end,
                        data_end: recipe.data_end,
                        bss_end: recipe.bss_end,
                    },
                },
            ))
        },
        |admitted, refusal| OverlayRecipeError::NoUniqueAdmittedTable { admitted, refusal },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay_regions::{CandidateRecord, SearchConfig, TableAdmission};

    fn put(words: &mut [u8], offset: usize, value: u32) {
        words[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
    }

    #[test]
    fn parses_phase_adjusted_complete_recipe() {
        let mut rom = vec![0u8; 0x5000];
        let table = CandidateTable {
            table_rom_offset: 0x100,
            record_stride: 0x24,
            field_rom_start: 0x18,
            field_rom_end: 0x1c,
            field_vram_dest: 0x20,
            source_end_field: SourceEndSemantics::ExclusiveEnd,
            destination_field: crate::overlay_regions::DestinationFieldSemantics::Start,
            records: vec![CandidateRecord {
                rom_start: 0x2000,
                rom_end: 0x2040,
                vram_dest: 0x8000_1000,
            }],
        };
        for (index, value) in [
            0x2000,
            0x2040,
            0x8000_1000,
            0x8000_1000,
            0x8000_1020,
            0x8000_1020,
            0x8000_1040,
            0x8000_1040,
            0x8000_1080,
        ]
        .into_iter()
        .enumerate()
        {
            put(&mut rom, 0x118 + index * 4, value);
        }
        let recipes = parse_overlay_load_recipes_v1(&rom, &table).unwrap();
        assert_eq!(recipes[0].descriptor_rom_offset, 0x118);
        assert_eq!(recipes[0].executable_range(), 0x8000_1000..0x8000_1020);
        assert_eq!(recipes[0].loaded_byte_len(), 0x40);
    }

    #[test]
    fn rejects_loaded_extent_that_disagrees_with_rom() {
        let mut rom = vec![0u8; 0x5000];
        let table = CandidateTable {
            table_rom_offset: 0x100,
            record_stride: 0x24,
            field_rom_start: 0,
            field_rom_end: 4,
            field_vram_dest: 8,
            source_end_field: SourceEndSemantics::ExclusiveEnd,
            destination_field: crate::overlay_regions::DestinationFieldSemantics::Start,
            records: vec![CandidateRecord {
                rom_start: 0x2000,
                rom_end: 0x2040,
                vram_dest: 0x8000_1000,
            }],
        };
        for (index, value) in [
            0x2000,
            0x2040,
            0x8000_1000,
            0x8000_1000,
            0x8000_1020,
            0x8000_1020,
            0x8000_1030,
            0x8000_1030,
            0x8000_1080,
        ]
        .into_iter()
        .enumerate()
        {
            put(&mut rom, 0x100 + index * 4, value);
        }
        assert_eq!(
            parse_overlay_load_recipes_v1(&rom, &table),
            Err(OverlayRecipeError::LoadedExtentMismatch { record: 0 })
        );
    }

    #[test]
    fn rejects_byte_length_source_end_semantics() {
        let mut rom = vec![0u8; 0x5000];
        let table = CandidateTable {
            table_rom_offset: 0x100,
            record_stride: 0x24,
            field_rom_start: 0,
            field_rom_end: 4,
            field_vram_dest: 8,
            source_end_field: SourceEndSemantics::ByteLength,
            destination_field: DestinationFieldSemantics::Start,
            records: vec![CandidateRecord {
                rom_start: 0x2000,
                rom_end: 0x2040,
                vram_dest: 0x8000_1000,
            }],
        };
        for (index, value) in [
            0x2000,
            0x0040,
            0x8000_1000,
            0x8000_1000,
            0x8000_1020,
            0x8000_1020,
            0x8000_1040,
            0x8000_1040,
            0x8000_1080,
        ]
        .into_iter()
        .enumerate()
        {
            put(&mut rom, 0x100 + index * 4, value);
        }
        assert!(parse_overlay_load_recipes_v1(&rom, &table).is_err());
    }

    #[test]
    fn malformed_alias_table_with_conflicting_bss_is_refused_from_rom_words() {
        const LOADS: [(u32, u32); 2] = [(0x2000, 0x8004_0000), (0x2040, 0x8005_0000)];
        let build = |alias_bss: u32, alias_text_start: u32| {
            let mut rom = vec![0u8; 0x3000];
            let mut admissions = Vec::new();
            for (offset, bss_end, second_text_start) in [
                (0x100u32, 0x8004_0100, 0x8005_0000),
                (0x200, alias_bss, alias_text_start),
            ] {
                for (index, (source, load)) in LOADS.into_iter().enumerate() {
                    let (text_start, bss_end) = match index {
                        0 => (load, bss_end),
                        _ => (second_text_start, load + 0x100),
                    };
                    let words = [
                        source,
                        source + 0x40,
                        load,
                        text_start,
                        load + 0x20,
                        load + 0x20,
                        load + 0x40,
                        load + 0x40,
                        bss_end,
                    ];
                    for (field, value) in words.into_iter().enumerate() {
                        put(&mut rom, offset as usize + index * 0x24 + field * 4, value);
                    }
                }
                admissions.push(TableAdmission {
                    table: CandidateTable {
                        table_rom_offset: offset,
                        record_stride: 0x24,
                        field_rom_start: 0,
                        field_rom_end: 4,
                        field_vram_dest: 8,
                        source_end_field: SourceEndSemantics::ExclusiveEnd,
                        destination_field: DestinationFieldSemantics::Start,
                        records: LOADS
                            .map(|(source, load)| CandidateRecord {
                                rom_start: source,
                                rom_end: source + 0x40,
                                vram_dest: load,
                            })
                            .to_vec(),
                    },
                    mapped_regions: 0,
                    region_deltas: vec![None; 2],
                    admitted: true,
                });
            }
            let recovery = OverlayRecovery {
                config: SearchConfig::aki_family(),
                delta_config: Default::default(),
                min_mapped_regions: 1,
                candidate_tables: vec![],
                admissions,
            };
            admitted_overlay_load_recipes_v1(&rom, &recovery)
        };
        const MALFORMED: u32 = 0x8005_0004;
        assert_eq!(build(0x8004_0100, MALFORMED).unwrap().len(), 2);
        assert_eq!(
            build(0x8004_0180, MALFORMED),
            Err(OverlayRecipeError::NoUniqueAdmittedTable {
                admitted: 2,
                refusal: AdmittedLayoutRefusal::ConflictingSectionBounds,
            })
        );
    }

    #[test]
    fn admitted_layout_reconciles_complete_slots_and_rejects_conflicts() {
        let mut rom = vec![0u8; 0x3000];
        let mut table = |offset: u32, entries: &[(u32, u32, u32)]| {
            let records = entries
                .iter()
                .enumerate()
                .map(|(index, &(source, load, bss_end))| {
                    let words = [
                        source,
                        source + 0x40,
                        load,
                        load,
                        load + 0x20,
                        load + 0x20,
                        load + 0x40,
                        load + 0x40,
                        bss_end,
                    ];
                    for (field, value) in words.into_iter().enumerate() {
                        put(&mut rom, offset as usize + index * 0x24 + field * 4, value);
                    }
                    CandidateRecord {
                        rom_start: source,
                        rom_end: source + 0x40,
                        vram_dest: load,
                    }
                })
                .collect();
            CandidateTable {
                table_rom_offset: offset,
                record_stride: 0x24,
                field_rom_start: 0,
                field_rom_end: 4,
                field_vram_dest: 8,
                source_end_field: SourceEndSemantics::ExclusiveEnd,
                destination_field: DestinationFieldSemantics::Start,
                records,
            }
        };
        let a = (0x2000, 0x8004_0000, 0x8004_0100);
        let b = (0x2040, 0x8004_0100, 0x8004_0200);
        let shared_slot = (0x2080, a.1, a.2);
        let left = table(0x100, &[a]);
        let alias = table(0x200, &[a]);
        let disjoint = table(0x300, &[b]);
        let superset = table(0x400, &[shared_slot, a]);
        let separate_slot_member = table(0x700, &[(shared_slot.0, a.1, a.2 - 0x40), b]);
        let inside_larger_bss = table(0x800, &[(0x20c0, a.2 - 0x40, a.2)]);
        let uncached_alias = table(
            0x900,
            &[(shared_slot.0, a.1 + 0x2000_0000, a.2 + 0x2000_0000)],
        );
        let different_bss = table(0x500, &[(a.0, a.1, a.2 + 4)]);
        let overlapping_bss = table(0x600, &[(b.0, b.1 - 4, b.2)]);
        let recovery = |tables: Vec<CandidateTable>| OverlayRecovery {
            config: SearchConfig::aki_family(),
            delta_config: Default::default(),
            min_mapped_regions: 1,
            candidate_tables: tables.clone(),
            admissions: tables
                .into_iter()
                .map(|table| TableAdmission {
                    mapped_regions: table.records.len() as u32,
                    region_deltas: table
                        .records
                        .iter()
                        .map(|record| {
                            Some((
                                record.vram_dest.wrapping_sub(record.rom_start),
                                record.vram_dest,
                            ))
                        })
                        .collect(),
                    table,
                    admitted: true,
                })
                .collect(),
        };

        let combined = recovery(vec![left.clone(), separate_slot_member.clone()]);
        let recipes = admitted_overlay_load_recipes_v1(&rom, &combined).unwrap();
        assert_eq!(recipes.len(), 3);
        assert_eq!(recipes[0].bss_end, a.2);
        assert_eq!(recipes[2].bss_end, a.2 - 0x40);
        let mut aliased = recovery(vec![left.clone(), uncached_alias]);
        aliased.config.vram_hi = 0xa080_0000;
        assert_eq!(
            admitted_overlay_load_recipes_v1(&rom, &aliased),
            Err(OverlayRecipeError::NoUniqueAdmittedTable {
                admitted: 2,
                refusal: AdmittedLayoutRefusal::CrossKsegAliasConflict,
            })
        );
        let nested = admitted_overlay_load_recipes_v1(
            &rom,
            &recovery(vec![
                left.clone(),
                separate_slot_member.clone(),
                inside_larger_bss,
            ]),
        )
        .unwrap();
        assert_eq!(
            nested
                .iter()
                .map(|recipe| (recipe.rom_start, recipe.load_start, recipe.bss_end))
                .collect::<Vec<_>>(),
            vec![
                a,
                b,
                (shared_slot.0, a.1, a.2 - 0x40),
                (0x20c0, a.2 - 0x40, a.2),
            ],
            "every overlapping image keeps its own write extent"
        );
        for (right, expected_sources) in [
            (separate_slot_member, vec![a.0, b.0, shared_slot.0]),
            (alias, vec![a.0]),
            (superset, vec![a.0, shared_slot.0]),
            (disjoint, vec![a.0, b.0]),
            (overlapping_bss, vec![a.0, b.0]),
        ] {
            let parsed = admitted_overlay_load_recipes_v1(
                &rom,
                &recovery(vec![left.clone(), right.clone()]),
            )
            .unwrap();
            assert_eq!(
                parsed
                    .iter()
                    .map(|recipe| recipe.rom_start)
                    .collect::<Vec<_>>(),
                expected_sources
            );
            assert_eq!(parsed[0].descriptor_rom_offset, 0x100);
            let reversed =
                admitted_overlay_load_recipes_v1(&rom, &recovery(vec![right, left.clone()]))
                    .unwrap();
            assert_eq!(parsed, reversed);
        }

        assert_eq!(
            admitted_overlay_load_recipes_v1(&rom, &recovery(vec![left, different_bss])),
            Err(OverlayRecipeError::NoUniqueAdmittedTable {
                admitted: 2,
                refusal: AdmittedLayoutRefusal::ConflictingSectionBounds,
            }),
        );
    }

    #[test]
    fn layout_3_nine_word_section_records_parse_and_fail_closed_when_inconsistent() {
        let mut rom = vec![0u8; 0x3000];
        let a = (0x2000u32, 0x8004_0000u32, 0x8004_0100u32);
        let b = (0x2040u32, 0x8004_0100u32, 0x8004_0200u32);
        let write_nine_word = |buf: &mut [u8], off: usize, src: u32, load: u32, text: u32, bss: u32| {
            let words = [
                src,
                src + 0x40,
                load,
                text,
                text + 0x20,
                text + 0x20,
                load + 0x40,
                load + 0x40,
                bss,
            ];
            for (field, value) in words.into_iter().enumerate() {
                put(buf, off + field * 4, value);
            }
        };

        // Table 1: Layout 1 (field_vram_dest == +8).
        write_nine_word(&mut rom, 0x100, a.0, a.1, a.1, a.2);
        let layout1 = CandidateTable {
            table_rom_offset: 0x100,
            record_stride: 0x24,
            field_rom_start: 0,
            field_rom_end: 4,
            field_vram_dest: 8,
            source_end_field: SourceEndSemantics::ExclusiveEnd,
            destination_field: DestinationFieldSemantics::Start,
            records: vec![CandidateRecord {
                rom_start: a.0,
                rom_end: a.0 + 0x40,
                vram_dest: a.1,
            }],
        };

        // Table 2: Layout 3 (field_vram_dest == +12, text_start == load_start).
        write_nine_word(&mut rom, 0x200, b.0, b.1, b.1, b.2);
        let layout3_valid = CandidateTable {
            table_rom_offset: 0x200,
            record_stride: 0x24,
            field_rom_start: 0,
            field_rom_end: 4,
            field_vram_dest: 12,
            source_end_field: SourceEndSemantics::ExclusiveEnd,
            destination_field: DestinationFieldSemantics::Start,
            records: vec![CandidateRecord {
                rom_start: b.0,
                rom_end: b.0 + 0x40,
                vram_dest: b.1,
            }],
        };

        let make_recovery = |tables: Vec<CandidateTable>| OverlayRecovery {
            config: SearchConfig::aki_family(),
            delta_config: Default::default(),
            min_mapped_regions: 1,
            candidate_tables: tables.clone(),
            admissions: tables
                .into_iter()
                .map(|table| TableAdmission {
                    mapped_regions: table.records.len() as u32,
                    region_deltas: table
                        .records
                        .iter()
                        .map(|r| Some((r.vram_dest.wrapping_sub(r.rom_start), r.vram_dest)))
                        .collect(),
                    table,
                    admitted: true,
                })
                .collect(),
        };

        // Layout-1 and Layout-3 9-word section tables reconcile cleanly without MixedNonRecipeTable.
        let recipes =
            admitted_overlay_load_recipes_v1(&rom, &make_recovery(vec![layout1.clone(), layout3_valid]))
                .expect("layout-1 + layout-3 9-word tables must reconcile");
        assert_eq!(recipes.len(), 2);
        assert_eq!(recipes[0].rom_start, a.0);
        assert_eq!(recipes[1].rom_start, b.0);
        assert_eq!(recipes[1].load_start, b.1);
        assert_eq!(recipes[1].text_start, b.1);
        assert_eq!(recipes[1].bss_end, b.2);

        // Fail closed: Layout-3 record where load_start (+8) != text_start (+12).
        write_nine_word(&mut rom, 0x300, b.0, b.1 - 4, b.1, b.2);
        let layout3_mismatch = CandidateTable {
            table_rom_offset: 0x300,
            record_stride: 0x24,
            field_rom_start: 0,
            field_rom_end: 4,
            field_vram_dest: 12,
            source_end_field: SourceEndSemantics::ExclusiveEnd,
            destination_field: DestinationFieldSemantics::Start,
            records: vec![CandidateRecord {
                rom_start: b.0,
                rom_end: b.0 + 0x40,
                vram_dest: b.1,
            }],
        };
        assert!(matches!(
            parse_overlay_load_recipes_v1(&rom, &layout3_mismatch),
            Err(OverlayRecipeError::SourceFieldsChanged { record: 0 })
        ));

        // Fail closed: compact 8-word record must not accept field_vram_dest == +12.
        let compact_layout3 = CandidateTable {
            table_rom_offset: 0x200,
            record_stride: 8 * 4,
            field_rom_start: 0,
            field_rom_end: 4,
            field_vram_dest: 12,
            source_end_field: SourceEndSemantics::ExclusiveEnd,
            destination_field: DestinationFieldSemantics::Start,
            records: vec![CandidateRecord {
                rom_start: b.0,
                rom_end: b.0 + 0x40,
                vram_dest: b.1,
            }],
        };
        assert!(matches!(
            parse_overlay_load_recipes_v1(&rom, &compact_layout3),
            Err(OverlayRecipeError::InvalidRangeRelations { record: 0 })
        ));
    }
}

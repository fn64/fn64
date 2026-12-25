use super::*;
use crate::overlay_regions::{CandidateRecord, DestinationFieldSemantics, SourceEndSemantics};

fn put(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
}

/// A table whose descriptor carries only `[rom_start, rom_end, dest]` -- the
/// shape that has no section extents to promote.
fn load_only_rom() -> (Vec<u8>, CandidateTable) {
    let mut rom = vec![0u8; 0x5000];
    // Distinct content per record. `index as u8` would NOT do: two 0x100-byte
    // ranges would each run 0x00..=0xff and digest identically, so the
    // per-record digest test would pass without proving anything.
    for (index, byte) in rom.iter_mut().enumerate().skip(0x2000).take(0x200) {
        *byte = (index as u8) ^ ((index >> 8) as u8);
    }
    let table = CandidateTable {
        table_rom_offset: 0x100,
        record_stride: 0x10,
        field_rom_start: 0x0,
        field_rom_end: 0x4,
        field_vram_dest: 0x8,
        source_end_field: SourceEndSemantics::ExclusiveEnd,
        destination_field: DestinationFieldSemantics::Start,
        records: vec![
            CandidateRecord {
                rom_start: 0x2000,
                rom_end: 0x2100,
                vram_dest: 0x8010_0000,
            },
            CandidateRecord {
                rom_start: 0x2100,
                rom_end: 0x2200,
                vram_dest: 0x8010_0100,
            },
        ],
    };
    for (index, record) in table.records.iter().enumerate() {
        let base = table.table_rom_offset as usize + index * table.record_stride as usize;
        put(&mut rom, base, record.rom_start);
        put(&mut rom, base + 4, record.rom_end);
        put(&mut rom, base + 8, record.vram_dest);
    }
    (rom, table)
}

#[test]
fn recovers_the_interval_and_destination_a_descriptor_actually_proves() {
    let (rom, table) = load_only_rom();

    let mappings = parse_overlay_load_mappings_v1(&rom, &table).unwrap();

    assert_eq!(mappings.len(), 2);
    assert_eq!(mappings[0].rom_start, 0x2000);
    assert_eq!(mappings[0].rom_end, 0x2100);
    assert_eq!(mappings[0].load_start, Some(0x8010_0000));
    assert_eq!(mappings[0].loaded_byte_len(), 0x100);
    assert_eq!(mappings[0].loaded_range(), Some(0x8010_0000..0x8010_0100));
    assert_eq!(mappings[0].schema, OVERLAY_LOAD_MAPPING_SCHEMA_V1);
}

/// The digest is over the loaded bytes, so two records covering different ROM
/// intervals cannot silently share provenance.
#[test]
fn each_mapping_digests_its_own_loaded_image() {
    let (rom, table) = load_only_rom();

    let mappings = parse_overlay_load_mappings_v1(&rom, &table).unwrap();

    assert_ne!(mappings[0].loaded_sha256, mappings[1].loaded_sha256);
    assert_eq!(mappings[0].loaded_sha256.len(), 64);
}

/// A weaker product must not be a less-checked one: if the ROM words no longer
/// say what the recovered record says, that is a failure, not a mapping.
#[test]
fn a_record_disagreeing_with_its_descriptor_words_is_refused() {
    let (mut rom, table) = load_only_rom();
    put(&mut rom, table.table_rom_offset as usize, 0xdead_0000);

    let error = parse_overlay_load_mappings_v1(&rom, &table).unwrap_err();

    assert_eq!(
        error,
        OverlayLoadMappingError::SourceFieldsChanged { record: 0 }
    );
}

#[test]
fn an_empty_or_reversed_rom_interval_is_refused() {
    let (mut rom, mut table) = load_only_rom();
    // Bottom of the 9th's last record has rom_start == rom_end.
    table.records[0].rom_end = table.records[0].rom_start;
    put(
        &mut rom,
        table.table_rom_offset as usize + 4,
        table.records[0].rom_end,
    );

    let error = parse_overlay_load_mappings_v1(&rom, &table).unwrap_err();

    assert_eq!(
        error,
        OverlayLoadMappingError::InvalidRomInterval { record: 0 }
    );
}

fn admitted_tables(tables: Vec<CandidateTable>) -> OverlayRecovery {
    let admission = |table: CandidateTable| crate::overlay_regions::TableAdmission {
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
        mapped_regions: table.records.len() as u32,
        table,
        admitted: true,
    };
    OverlayRecovery {
        config: crate::overlay_regions::SearchConfig::aki_family(),
        delta_config: crate::delta_vote::DeltaVoteConfig::default(),
        min_mapped_regions: 1,
        candidate_tables: tables.clone(),
        admissions: tables.into_iter().map(admission).collect(),
    }
}

#[test]
fn cold_frontier_conflicting_destinations_for_the_same_source_are_rejected() {
    let (mut rom, first) = load_only_rom();
    let mut second = first.clone();
    second.table_rom_offset = 0x180;
    rom.copy_within(0x100..0x120, 0x180);
    second.records[0].vram_dest += 0x2000;
    put(&mut rom, 0x188, second.records[0].vram_dest);

    for table in [&first, &second] {
        let mappings =
            admitted_overlay_load_mappings_v1(&rom, &admitted_tables(vec![table.clone()])).unwrap();
        assert_eq!(mappings[0].load_start, Some(table.records[0].vram_dest));
    }
    for pair in [vec![first.clone(), second.clone()], vec![second, first]] {
        assert_eq!(
            admitted_overlay_load_mappings_v1(&rom, &admitted_tables(pair)),
            Err(OverlayLoadMappingError::NoUniqueAdmittedTable {
                admitted: 2,
                refusal: AdmittedLayoutRefusal::ConflictingSectionBounds,
            }),
        );
    }
}

#[test]
fn load_only_layout_accepts_aliases_but_refuses_unbounded_disjoint_writes() {
    let (mut rom, table) = load_only_rom();
    let mut left = table.clone();
    left.records.truncate(1);
    let mut right = table.clone();
    right.table_rom_offset += table.record_stride;
    right.records.remove(0);
    let mut alias = left.clone();
    alias.table_rom_offset = 0x180;
    rom.copy_within(0x100..0x110, 0x180);
    let equivalent = admitted_tables(vec![alias, left.clone()]);
    assert_eq!(
        admitted_overlay_load_mappings_v1(&rom, &equivalent).unwrap(),
        parse_overlay_load_mappings_v1(&rom, &left).unwrap(),
    );
    let disjoint = admitted_tables(vec![left, right]);
    assert_eq!(
        admitted_overlay_load_mappings_v1(&rom, &disjoint),
        Err(OverlayLoadMappingError::NoUniqueAdmittedTable {
            admitted: 2,
            refusal: AdmittedLayoutRefusal::UnboundedLoadOnlyFragments,
        }),
    );
}

#[test]
fn load_only_exclusive_end_must_match_the_normalized_destination() {
    let (mut rom, mut table) = load_only_rom();
    table.destination_field = DestinationFieldSemantics::ExclusiveEnd;
    for (index, record) in table.records.iter().enumerate() {
        let field =
            table.table_rom_offset + index as u32 * table.record_stride + table.field_vram_dest;
        put(
            &mut rom,
            field as usize,
            record.vram_dest + record.byte_len(),
        );
    }
    let mappings = parse_overlay_load_mappings_v1(&rom, &table).unwrap();
    assert_eq!(mappings[0].load_start, Some(table.records[0].vram_dest));

    put(&mut rom, 0x108, table.records[0].vram_dest);
    assert_eq!(
        parse_overlay_load_mappings_v1(&rom, &table),
        Err(OverlayLoadMappingError::SourceFieldsChanged { record: 0 }),
    );
}

/// Bottom of the 9th's measured shape: the destination field holds a pointer
/// to the overlay's NAME string ("bb2code", "tpitcode"), stepping a few bytes
/// per record while the images are kilobytes. Those pointers are plausible
/// RDRAM addresses, so every per-record check passes and the table is
/// admitted -- but reporting them as load addresses would be a confident
/// falsehood. The interval stays proven; the address must not be.
#[test]
fn a_name_pointer_field_yields_no_load_address() {
    let (mut rom, mut table) = load_only_rom();
    for (index, record) in table.records.iter_mut().enumerate() {
        record.vram_dest = 0x8005_9bc4 - (index as u32) * 12;
    }
    for (index, record) in table.records.iter().enumerate() {
        let base = table.table_rom_offset as usize + index * table.record_stride as usize;
        put(&mut rom, base + 8, record.vram_dest);
    }

    let mappings = parse_overlay_load_mappings_v1(&rom, &table).unwrap();

    assert_eq!(mappings.len(), 2, "the ROM intervals are still recovered");
    assert!(
        mappings.iter().all(|mapping| mapping.load_start.is_none()),
        "pointers that step by string lengths cannot be load destinations"
    );
    assert_eq!(mappings[0].rom_start, 0x2000);
    assert_eq!(mappings[0].loaded_range(), None);
}

/// Batman of the Future's measured shape: every record declares the SAME
/// destination -- one reused slot, the swapping-engine shape `overlay_regions`
/// already recognizes. Overlapping destinations are the norm here, not
/// evidence of a mis-read field, so the address must survive.
#[test]
fn a_reused_destination_slot_is_still_a_load_address() {
    let (mut rom, mut table) = load_only_rom();
    for record in table.records.iter_mut() {
        record.vram_dest = 0x8022_f2c0;
    }
    for (index, record) in table.records.iter().enumerate() {
        let base = table.table_rom_offset as usize + index * table.record_stride as usize;
        put(&mut rom, base + 8, record.vram_dest);
    }

    let mappings = parse_overlay_load_mappings_v1(&rom, &table).unwrap();

    assert!(
        mappings
            .iter()
            .all(|mapping| mapping.load_start == Some(0x8022_f2c0)),
        "a swapping engine reuses one slot; that is a real destination"
    );
}

/// A four-word record has no room for an allocation triple, and reading one
/// would consume the neighbouring record's fields.
#[test]
fn a_narrow_record_proves_no_allocation_extent() {
    let (rom, table) = load_only_rom();

    let mappings = parse_overlay_load_mappings_v1(&rom, &table).unwrap();

    assert!(mappings.iter().all(|m| m.allocation_end.is_none()));
    assert_eq!(
        mappings[0].proven_reach_end(),
        Some(0x8010_0100),
        "reach falls back to the loaded image"
    );
}

/// Batman's shape: a wide record whose first three words are
/// `[start, start, end]` above the loaded image. The repetition is the
/// evidence that this is an extent rather than two unrelated pointers.
#[test]
fn a_repeated_start_and_bound_prove_an_allocation_extent() {
    let mut rom = vec![0u8; 0x5000];
    let table = CandidateTable {
        table_rom_offset: 0x100,
        record_stride: 0x20,
        field_rom_start: 0x14,
        field_rom_end: 0x18,
        field_vram_dest: 0x1c,
        source_end_field: SourceEndSemantics::ExclusiveEnd,
        destination_field: DestinationFieldSemantics::Start,
        records: vec![CandidateRecord {
            rom_start: 0x2000,
            rom_end: 0x2100,
            vram_dest: 0x8010_0000,
        }],
    };
    let base = table.table_rom_offset as usize;
    // The allocation triple reaches past the image end (0x80100100).
    put(&mut rom, base, 0x8010_0400);
    put(&mut rom, base + 4, 0x8010_0400);
    put(&mut rom, base + 8, 0x8010_0900);
    put(&mut rom, base + 0x14, 0x2000);
    put(&mut rom, base + 0x18, 0x2100);
    put(&mut rom, base + 0x1c, 0x8010_0000);

    let mapping = &parse_overlay_load_mappings_v1(&rom, &table).unwrap()[0];

    assert_eq!(mapping.allocation_end, Some(0x8010_0900));
    assert_eq!(
        mapping.proven_reach_end(),
        Some(0x8010_0900),
        "reach must widen past the image, or a swap leaves stale bytes"
    );
}

/// Without the repetition, two words in ascending order are just two words.
#[test]
fn two_unrepeated_ascending_words_are_not_an_extent() {
    let mut rom = vec![0u8; 0x5000];
    let table = CandidateTable {
        table_rom_offset: 0x100,
        record_stride: 0x20,
        field_rom_start: 0x14,
        field_rom_end: 0x18,
        field_vram_dest: 0x1c,
        source_end_field: SourceEndSemantics::ExclusiveEnd,
        destination_field: DestinationFieldSemantics::Start,
        records: vec![CandidateRecord {
            rom_start: 0x2000,
            rom_end: 0x2100,
            vram_dest: 0x8010_0000,
        }],
    };
    let base = table.table_rom_offset as usize;
    put(&mut rom, base, 0x8010_0400);
    put(&mut rom, base + 4, 0x8010_0500); // differs: not a start/start/end
    put(&mut rom, base + 8, 0x8010_0900);
    put(&mut rom, base + 0x14, 0x2000);
    put(&mut rom, base + 0x18, 0x2100);
    put(&mut rom, base + 0x1c, 0x8010_0000);

    let mapping = &parse_overlay_load_mappings_v1(&rom, &table).unwrap()[0];

    assert_eq!(mapping.allocation_end, None);
}

/// The invalidation range the lane may act on. Per-overlay reach is a lower
/// bound, so the union over a shared slot is what makes invalidation sound:
/// swapping any one overlay clears everything any sibling could have written.
#[test]
fn a_shared_slot_unions_every_overlays_reach() {
    let (mut rom, mut table) = load_only_rom();
    for record in table.records.iter_mut() {
        record.vram_dest = 0x8022_f2c0;
    }
    for (index, record) in table.records.iter().enumerate() {
        let base = table.table_rom_offset as usize + index * table.record_stride as usize;
        put(&mut rom, base + 8, record.vram_dest);
    }

    let mappings = parse_overlay_load_mappings_v1(&rom, &table).unwrap();
    let range = shared_slot_invalidation_range(&mappings).unwrap();

    assert_eq!(range.start, 0x8022_f2c0);
    assert_eq!(
        range.end,
        0x8022_f2c0 + 0x100,
        "the union must cover the largest sibling, not just the first"
    );
}

/// Distinct destinations mean the overlays are not contending for one slot, so
/// a union over them would invalidate memory no single swap replaces.
#[test]
fn distinct_destinations_yield_no_shared_slot_range() {
    let (rom, table) = load_only_rom();

    let mappings = parse_overlay_load_mappings_v1(&rom, &table).unwrap();

    assert!(shared_slot_invalidation_range(&mappings).is_none());
}

/// A mapping with no proven destination cannot contribute to an invalidation
/// range at all -- Bottom of the 9th's name-pointer table must not produce one.
#[test]
fn mappings_without_a_destination_yield_no_range() {
    let (mut rom, mut table) = load_only_rom();
    for (index, record) in table.records.iter_mut().enumerate() {
        record.vram_dest = 0x8005_9bc4 - (index as u32) * 12;
    }
    for (index, record) in table.records.iter().enumerate() {
        let base = table.table_rom_offset as usize + index * table.record_stride as usize;
        put(&mut rom, base + 8, record.vram_dest);
    }

    let mappings = parse_overlay_load_mappings_v1(&rom, &table).unwrap();

    assert!(shared_slot_invalidation_range(&mappings).is_none());
}

/// Cruis'n USA's measured shape: two overlays share one slot while a third
/// sits alone elsewhere. That is resident overlays plus a swapping pair, not
/// one engine, and each slot deserves its own union -- a union ACROSS slots
/// would invalidate live memory belonging to an overlay never swapped.
#[test]
fn each_destination_slot_gets_its_own_invalidation_range() {
    let (mut rom, mut table) = load_only_rom();
    table.records.push(CandidateRecord {
        rom_start: 0x2200,
        rom_end: 0x2280,
        vram_dest: 0x8020_0000,
    });
    // Two records share 0x80100000; the third is far away.
    table.records[0].vram_dest = 0x8010_0000;
    table.records[1].vram_dest = 0x8010_0000;
    for (index, record) in table.records.iter().enumerate() {
        let base = table.table_rom_offset as usize + index * table.record_stride as usize;
        put(&mut rom, base, record.rom_start);
        put(&mut rom, base + 4, record.rom_end);
        put(&mut rom, base + 8, record.vram_dest);
    }

    let mappings = parse_overlay_load_mappings_v1(&rom, &table).unwrap();
    let ranges = per_slot_invalidation_ranges(&mappings).unwrap();

    assert_eq!(ranges.len(), 2, "one range per distinct slot");
    assert_eq!(
        ranges[0],
        0x8010_0000..0x8010_0100,
        "the shared slot unions its two members"
    );
    assert_eq!(ranges[1], 0x8020_0000..0x8020_0080);
    assert!(
        shared_slot_invalidation_range(&mappings).is_none(),
        "the single-slot helper still refuses a multi-slot table"
    );
}

/// If one slot's union reaches into another's, the groups are not independent
/// and invalidating either would clobber the other's live bytes.
#[test]
fn overlapping_slot_groups_are_refused() {
    let (mut rom, mut table) = load_only_rom();
    // Second slot starts inside the first overlay's own extent.
    table.records[0].vram_dest = 0x8010_0000;
    table.records[1].vram_dest = 0x8010_0080;
    for (index, record) in table.records.iter().enumerate() {
        let base = table.table_rom_offset as usize + index * table.record_stride as usize;
        put(&mut rom, base + 8, record.vram_dest);
    }

    let mappings = parse_overlay_load_mappings_v1(&rom, &table).unwrap();

    assert!(per_slot_invalidation_ranges(&mappings).is_none());
}

/// The load-bearing property of this whole module. A load-only mapping proves
/// no section extents, so it must not be convertible into codegen input --
/// `DenseAotGenerationInput` requires all six and re-validates them, and
/// supplying invented values would mark guesses as proven.
///
/// This is a compile-time guarantee (no `From` impl exists), which no runtime
/// assertion can express; the test pins the invariant in prose so that adding
/// such a conversion has to consciously delete this.
#[test]
fn a_load_only_mapping_carries_no_section_extents() {
    let (rom, table) = load_only_rom();

    let mapping = &parse_overlay_load_mappings_v1(&rom, &table).unwrap()[0];
    let json = serde_json::to_value(mapping).unwrap();

    for absent in [
        "text_start",
        "text_end",
        "data_start",
        "data_end",
        "bss_start",
        "bss_end",
    ] {
        assert!(
            json.get(absent).is_none(),
            "{absent} must not appear: a load-only mapping does not prove it"
        );
    }
    assert_ne!(
        mapping.schema,
        crate::overlay_recipe::OVERLAY_RECIPE_SCHEMA_V1,
        "the schema string must distinguish this from a proven recipe"
    );
}

#[test]
fn load_only_byte_length_source_end_normalizes_and_rejects_raw_end_mismatch() {
    let (mut rom, mut table) = load_only_rom();
    table.source_end_field = SourceEndSemantics::ByteLength;
    for (index, record) in table.records.iter().enumerate() {
        let field =
            table.table_rom_offset + index as u32 * table.record_stride + table.field_rom_end;
        put(&mut rom, field as usize, record.byte_len());
    }

    let mappings = parse_overlay_load_mappings_v1(&rom, &table).unwrap();
    assert_eq!(mappings.len(), 2);
    assert_eq!(mappings[0].rom_start, 0x2000);
    assert_eq!(mappings[0].rom_end, 0x2100);
    assert_eq!(mappings[0].loaded_byte_len(), 0x100);
    assert_eq!(mappings[0].load_start, Some(0x8010_0000));
    assert_eq!(mappings[1].rom_start, 0x2100);
    assert_eq!(mappings[1].rom_end, 0x2200);

    // Putting the raw exclusive end in a ByteLength table must fail the
    // descriptor re-read check rather than silently trusting `CandidateRecord`.
    put(&mut rom, 0x104, table.records[0].rom_end);
    assert_eq!(
        parse_overlay_load_mappings_v1(&rom, &table),
        Err(OverlayLoadMappingError::SourceFieldsChanged { record: 0 })
    );

    // Overflowing `rom_start + raw_len` also fails cleanly.
    put(&mut rom, 0x104, u32::MAX);
    assert_eq!(
        parse_overlay_load_mappings_v1(&rom, &table),
        Err(OverlayLoadMappingError::SourceFieldsChanged { record: 0 })
    );
}

#[test]
fn destinations_are_loadable_uses_furthest_end_of_shared_slot() {
    let (mut rom, mut table) = load_only_rom();
    // Two overlays share slot 0x8010_0000: a short one (0x100 bytes) and a
    // longer one (0x400 bytes) that reaches past a third slot at 0x8010_0200.
    // Collapsing by shortest end would falsely mark the table loadable.
    table.records = vec![
        CandidateRecord {
            rom_start: 0x2000,
            rom_end: 0x2100,
            vram_dest: 0x8010_0000,
        },
        CandidateRecord {
            rom_start: 0x2100,
            rom_end: 0x2500,
            vram_dest: 0x8010_0000,
        },
        CandidateRecord {
            rom_start: 0x2500,
            rom_end: 0x2600,
            vram_dest: 0x8010_0200,
        },
    ];
    for (index, record) in table.records.iter().enumerate() {
        let base = table.table_rom_offset as usize + index * table.record_stride as usize;
        put(&mut rom, base, record.rom_start);
        put(&mut rom, base + 4, record.rom_end);
        put(&mut rom, base + 8, record.vram_dest);
    }

    let mappings = parse_overlay_load_mappings_v1(&rom, &table).unwrap();
    assert!(
        mappings.iter().all(|m| m.load_start.is_none()),
        "longer sibling reaching into a distinct later slot must fail loadability"
    );
}

#[test]
fn proven_overlay_load_mappings_reconciles_fragments_and_ignores_unproven_records() {
    let (mut rom, mut first) = load_only_rom();
    // Add an unproven overlapping candidate record to `first` that would fail
    // table-wide `destinations_are_loadable` if not filtered to proven banks.
    first.records.push(CandidateRecord {
        rom_start: 0x2200,
        rom_end: 0x2400,
        vram_dest: 0x8010_0040,
    });
    // Second fragment adds a third proven overlay plus an alias of record 1.
    let mut second = first.clone();
    second.table_rom_offset = 0x200;
    second.records = vec![
        first.records[1],
        CandidateRecord {
            rom_start: 0x2600,
            rom_end: 0x2800,
            vram_dest: 0x8020_0000,
        },
    ];
    for table in [&first, &second] {
        for (index, record) in table.records.iter().enumerate() {
            let base = table.table_rom_offset as usize + index * table.record_stride as usize;
            put(&mut rom, base, record.rom_start);
            put(&mut rom, base + 4, record.rom_end);
            put(&mut rom, base + 8, record.vram_dest);
        }
    }
    let recovery = admitted_tables(vec![first.clone(), second.clone()]);
    let proven = [
        (0x2000, 0x2100, 0x8010_0000),
        (0x2100, 0x2200, 0x8010_0100),
        (0x2600, 0x2800, 0x8020_0000),
    ];

    let mappings = proven_overlay_load_mappings_v1(&rom, &recovery, &proven).unwrap();
    assert_eq!(mappings.len(), 3);
    assert_eq!(mappings[0].load_start, Some(0x8010_0000));
    assert_eq!(mappings[1].load_start, Some(0x8010_0100));
    assert_eq!(
        mappings[1].descriptor_rom_offset,
        first.table_rom_offset + first.record_stride,
        "alias keeps lowest descriptor ROM offset"
    );
    assert_eq!(mappings[2].load_start, Some(0x8020_0000));

    // Requesting a VA that disagrees with the admitted descriptor is rejected.
    let wrong_va = [(0x2000, 0x2100, 0x8010_4000)];
    assert_eq!(
        proven_overlay_load_mappings_v1(&rom, &recovery, &wrong_va),
        Err(OverlayLoadMappingError::NoUniqueAdmittedTable {
            admitted: 2,
            refusal: AdmittedLayoutRefusal::UnprovenLoadDestination,
        })
    );

    // Contradicting destinations between two admitted tables are rejected.
    let mut bad_second = second.clone();
    bad_second.records[0].vram_dest = 0x8010_9000;
    put(&mut rom, 0x208, 0x8010_9000);
    let conflicting = admitted_tables(vec![first, bad_second]);
    assert_eq!(
        proven_overlay_load_mappings_v1(&rom, &conflicting, &proven),
        Err(OverlayLoadMappingError::NoUniqueAdmittedTable {
            admitted: 2,
            refusal: AdmittedLayoutRefusal::ConflictingSectionBounds,
        })
    );
}

#[test]
fn arena_invalidation_ranges_merges_nested_slots_and_preserves_disjoint_arenas() {
    let mapping = |rom_start: u32, len: u32, load_start: u32| OverlayLoadMappingV1 {
        schema: OVERLAY_LOAD_MAPPING_SCHEMA_V1.to_string(),
        descriptor_rom_offset: 0x100,
        rom_start,
        rom_end: rom_start + len,
        load_start: Some(load_start),
        allocation_end: None,
        loaded_sha256: "0".repeat(64),
    };
    let mappings = vec![
        mapping(0x2000, 0x4000, 0x8010_0000), // [0x8010_0000..0x8010_4000)
        mapping(0x6000, 0x2000, 0x8010_2000), // nested inside first -> merges to ..0x8010_4000
        mapping(0x8000, 0x3000, 0x8010_3000), // extends arena to 0x8010_6000
        mapping(0xc000, 0x1000, 0x8020_0000), // independent arena
    ];

    let arenas = arena_invalidation_ranges(&mappings).unwrap();
    assert_eq!(
        arenas,
        vec![0x8010_0000..0x8010_6000, 0x8020_0000..0x8020_1000]
    );

    // Missing load_start is still refused.
    let mut missing = mappings.clone();
    missing[0].load_start = None;
    assert!(arena_invalidation_ranges(&missing).is_none());
}

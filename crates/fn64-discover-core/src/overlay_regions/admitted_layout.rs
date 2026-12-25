//! Reconcile the layout claims of already-admitted physical descriptor tables.

use super::{CandidateTable, OverlayRecovery, TableAdmission};
use crate::hardware_address::direct_mapped_physical_span;
use std::collections::{btree_map::Entry, BTreeMap, BTreeSet};
use std::ops::Range;

#[derive(PartialEq, Eq)]
pub(crate) enum OverlayExtent {
    LoadOnly {
        allocation_end: Option<u32>,
    },
    Sections {
        text_end: u32,
        data_end: u32,
        bss_end: u32,
    },
}

#[derive(PartialEq, Eq)]
pub(crate) struct OverlayLayout {
    pub rom: Range<u32>,
    pub load_start: u32,
    pub extent: OverlayExtent,
}

impl OverlayLayout {
    /// Exclusive end of every write the descriptor accounts for. A load-only
    /// descriptor proves this much and no upper bound.
    fn known_write_end(&self) -> Option<u32> {
        let loaded_end = self.load_start.checked_add(self.rom.end - self.rom.start)?;
        Some(match self.extent {
            OverlayExtent::LoadOnly { allocation_end } => {
                loaded_end.max(allocation_end.unwrap_or(loaded_end))
            }
            OverlayExtent::Sections { bss_end, .. } => bss_end,
        })
    }

    fn has_sections(&self) -> bool {
        matches!(self.extent, OverlayExtent::Sections { .. })
    }
}

/// Why the admitted tables do not prove one combined overlay layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdmittedLayoutRefusal {
    NoAdmittedTable,
    /// The admission's counts or declared records disagree with the descriptor
    /// words parsed from its table.
    InconsistentAdmission,
    /// A table that is not a section recipe claims something no admitted
    /// recipe table already states.
    MixedNonRecipeTable,
    /// A delta vote contradicts the declared destination, or stayed open for a
    /// record with no section extents to stand in for it.
    OpenDeltaConflict,
    /// The descriptor's destination field is not proven to be a load address.
    UnprovenLoadDestination,
    /// A write extent leaves the searched window or the direct-mapped segments.
    OutsideAddressWindow,
    /// The same ROM span is given different destinations or section bounds.
    ConflictingSectionBounds,
    /// Distinct records read overlapping ROM spans.
    OverlappingRomSource,
    /// Load-only tables cannot be combined: their writes have no proven end.
    UnboundedLoadOnlyFragments,
    /// Distinct tables write the same physical memory through different KSEGs.
    CrossKsegAliasConflict,
}

struct AdmittedLayouts<T> {
    by_source: BTreeMap<(u32, u32), (u32, OverlayLayout, T)>,
    /// Exact `(rom_start, rom_end, load_start)` claims of each section-recipe table.
    recipe_claims: Vec<BTreeSet<(u32, u32, u32)>>,
    largest_table: usize,
}

pub(crate) fn reconcile_admitted_layouts<T, E>(
    rom: &[u8],
    recovery: &OverlayRecovery,
    parse: impl Fn(&[u8], &CandidateTable) -> Result<Vec<T>, E>,
    layout_of: impl Fn(&T) -> Option<(u32, OverlayLayout)>,
    no_unique: impl Fn(usize, AdmittedLayoutRefusal) -> E,
) -> Result<Vec<T>, E> {
    let mut admitted: Vec<_> = recovery.admissions.iter().filter(|a| a.admitted).collect();
    let admitted_count = admitted.len();
    match admitted.as_slice() {
        [] => return Err(no_unique(0, AdmittedLayoutRefusal::NoAdmittedTable)),
        [only] => return parse(rom, &only.table),
        _ => {}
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
    let mut parsed = Vec::new();
    let mut unparsed = Vec::new();
    let mut first_error = None;
    for admission in admitted {
        match parse(rom, &admission.table) {
            Ok(records) => parsed.push((admission, records)),
            Err(error) => {
                unparsed.push(admission);
                first_error.get_or_insert(error);
            }
        }
    }
    if let (true, Some(error)) = (parsed.is_empty(), first_error) {
        return Err(error);
    }

    collect_layouts(recovery, parsed, &layout_of)
        .and_then(|layouts| {
            for admission in unparsed {
                check_subsumed_alias(admission, &layouts.recipe_claims)?;
                check_alias_bounds(rom, &admission.table, &layouts, &parse, &layout_of)?;
            }
            check_combined_writes(&layouts)?;
            Ok(layouts)
        })
        .map(|layouts| {
            layouts
                .by_source
                .into_values()
                .map(|(_, _, record)| record)
                .collect()
        })
        .map_err(|refusal| no_unique(admitted_count, refusal))
}

/// Admission metadata must describe the table it is attached to.
fn check_admission(admission: &TableAdmission) -> Result<(), AdmittedLayoutRefusal> {
    let count = admission.table.records.len();
    let mapped = admission.region_deltas.iter().flatten().count();
    if count == 0
        || count != admission.region_deltas.len()
        || mapped != admission.mapped_regions as usize
    {
        return Err(AdmittedLayoutRefusal::InconsistentAdmission);
    }
    Ok(())
}

fn delta_contradicts(delta: Option<(u32, u32)>, rom_start: u32, load_start: u32) -> bool {
    delta.is_some_and(|delta| delta != (load_start.wrapping_sub(rom_start), load_start))
}

fn collect_layouts<T>(
    recovery: &OverlayRecovery,
    tables: Vec<(&TableAdmission, Vec<T>)>,
    layout_of: impl Fn(&T) -> Option<(u32, OverlayLayout)>,
) -> Result<AdmittedLayouts<T>, AdmittedLayoutRefusal> {
    use AdmittedLayoutRefusal as Refusal;

    let mut by_source = BTreeMap::<_, (u32, OverlayLayout, T)>::new();
    let mut recipe_claims = Vec::new();
    let mut largest_table = 0;
    for (admission, records) in tables {
        check_admission(admission)?;
        let count = records.len();
        if count != admission.table.records.len() {
            return Err(Refusal::InconsistentAdmission);
        }
        let mut claims = BTreeSet::new();
        let mut sources = BTreeSet::new();
        let mut all_sections = true;
        for ((record, declared), delta) in records
            .into_iter()
            .zip(&admission.table.records)
            .zip(&admission.region_deltas)
        {
            let (offset, layout) = layout_of(&record).ok_or(Refusal::UnprovenLoadDestination)?;
            let key = (layout.rom.start, layout.rom.end);
            if key != (declared.rom_start, declared.rom_end)
                || layout.load_start != declared.vram_dest
            {
                return Err(Refusal::InconsistentAdmission);
            }
            let extent_end = layout
                .known_write_end()
                .ok_or(Refusal::OutsideAddressWindow)?;
            let has_sections = layout.has_sections();
            all_sections &= has_sections;
            // An open vote is absence of evidence. Only the nine-word range
            // equations corroborate the destination without it.
            if (delta.is_none() && !has_sections)
                || delta_contradicts(*delta, layout.rom.start, layout.load_start)
            {
                return Err(Refusal::OpenDeltaConflict);
            }
            if layout.load_start < recovery.config.vram_lo || extent_end > recovery.config.vram_hi {
                return Err(Refusal::OutsideAddressWindow);
            }
            if !sources.insert(key) {
                return Err(Refusal::OverlappingRomSource);
            }
            claims.insert((key.0, key.1, layout.load_start));
            match by_source.entry(key) {
                Entry::Vacant(entry) => {
                    entry.insert((offset, layout, record));
                }
                Entry::Occupied(mut entry) => {
                    if entry.get().1 != layout {
                        return Err(Refusal::ConflictingSectionBounds);
                    }
                    if offset < entry.get().0 {
                        entry.insert((offset, layout, record));
                    }
                }
            }
        }
        if all_sections {
            recipe_claims.push(claims);
        }
        largest_table = largest_table.max(count);
    }
    Ok(AdmittedLayouts {
        by_source,
        recipe_claims,
        largest_table,
    })
}

/// A table that does not parse may be set aside only when one recipe table
/// already makes every one of its claims.
fn check_subsumed_alias(
    admission: &TableAdmission,
    recipe_claims: &[BTreeSet<(u32, u32, u32)>],
) -> Result<(), AdmittedLayoutRefusal> {
    check_admission(admission)?;
    let records = &admission.table.records;
    if records
        .iter()
        .zip(&admission.region_deltas)
        .any(|(record, delta)| delta_contradicts(*delta, record.rom_start, record.vram_dest))
    {
        return Err(AdmittedLayoutRefusal::OpenDeltaConflict);
    }
    recipe_claims
        .iter()
        .any(|claims| {
            records
                .iter()
                .all(|r| claims.contains(&(r.rom_start, r.rom_end, r.vram_dest)))
        })
        .then_some(())
        .ok_or(AdmittedLayoutRefusal::MixedNonRecipeTable)
}

/// One malformed record fails its whole table, which must not hide a sibling
/// that parses and disagrees with the recipe about where its sections end.
fn check_alias_bounds<T, E>(
    rom: &[u8],
    table: &CandidateTable,
    layouts: &AdmittedLayouts<T>,
    parse: impl Fn(&[u8], &CandidateTable) -> Result<Vec<T>, E>,
    layout_of: impl Fn(&T) -> Option<(u32, OverlayLayout)>,
) -> Result<(), AdmittedLayoutRefusal> {
    for (index, record) in table.records.iter().enumerate() {
        let Some(table_rom_offset) = u32::try_from(index)
            .ok()
            .and_then(|index| index.checked_mul(table.record_stride))
            .and_then(|offset| offset.checked_add(table.table_rom_offset))
        else {
            continue;
        };
        let single = CandidateTable {
            table_rom_offset,
            records: vec![*record],
            ..table.clone()
        };
        let Ok(parsed) = parse(rom, &single) else {
            continue;
        };
        let agrees = parsed.iter().all(|parsed| {
            layout_of(parsed).is_some_and(|(_, layout)| {
                layouts
                    .by_source
                    .get(&(layout.rom.start, layout.rom.end))
                    .is_some_and(|(_, admitted, _)| *admitted == layout)
            })
        });
        if !agrees {
            return Err(AdmittedLayoutRefusal::ConflictingSectionBounds);
        }
    }
    Ok(())
}

fn check_combined_writes<T>(layouts: &AdmittedLayouts<T>) -> Result<(), AdmittedLayoutRefusal> {
    use AdmittedLayoutRefusal as Refusal;

    let mut previous_end = 0;
    for &(start, end) in layouts.by_source.keys() {
        if start < previous_end {
            return Err(Refusal::OverlappingRomSource);
        }
        previous_end = end;
    }
    let mut arenas = BTreeSet::new();
    for (_, layout, _) in layouts.by_source.values() {
        let physical = layout
            .known_write_end()
            .and_then(|end| direct_mapped_physical_span(layout.load_start, end))
            .ok_or(Refusal::OutsideAddressWindow)?;
        arenas.insert((
            physical.start,
            physical.end,
            layout.load_start - physical.start,
        ));
    }
    // Arenas may overlap within one segment: each generation carries its own
    // write extent through BSS and the runtime retires what a load overwrites.
    // It compares virtual extents, so an alias in another segment would escape.
    let mut furthest_end = BTreeMap::<u32, u32>::new();
    for (start, end, segment) in arenas {
        if furthest_end
            .iter()
            .any(|(&other, &other_end)| other != segment && start < other_end)
        {
            return Err(Refusal::CrossKsegAliasConflict);
        }
        let furthest = furthest_end.entry(segment).or_insert(end);
        *furthest = (*furthest).max(end);
    }
    // One table containing the entire layout needs no combining, so the missing
    // upper bound on load-only writes matters only across fragments.
    let fragments = layouts.by_source.len() != layouts.largest_table;
    if fragments && !layouts.by_source.values().all(|(_, l, _)| l.has_sections()) {
        return Err(Refusal::UnboundedLoadOnlyFragments);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay_regions::{
        CandidateRecord, DestinationFieldSemantics, SearchConfig, SourceEndSemantics,
    };

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct DummyRecord {
        offset: u32,
        rom_start: u32,
        rom_end: u32,
        load_start: u32,
        bss_end: u32,
    }

    #[derive(Debug, PartialEq, Eq)]
    enum DummyError {
        ParseFailed(&'static str),
        NoUnique(usize, AdmittedLayoutRefusal),
    }

    fn make_table(offset: u32, items: &[(u32, u32, u32)]) -> CandidateTable {
        CandidateTable {
            table_rom_offset: offset,
            record_stride: 0x24,
            field_rom_start: 0,
            field_rom_end: 4,
            field_vram_dest: 8,
            source_end_field: SourceEndSemantics::ExclusiveEnd,
            destination_field: DestinationFieldSemantics::Start,
            records: items
                .iter()
                .map(|&(rom_start, rom_end, vram_dest)| CandidateRecord {
                    rom_start,
                    rom_end,
                    vram_dest,
                })
                .collect(),
        }
    }

    fn make_admission(offset: u32, items: &[(u32, u32, u32)]) -> TableAdmission {
        let region_deltas = items
            .iter()
            .map(|&(rom_start, _, vram_dest)| Some((vram_dest.wrapping_sub(rom_start), vram_dest)))
            .collect();
        TableAdmission {
            table: make_table(offset, items),
            mapped_regions: items.len() as u32,
            region_deltas,
            admitted: true,
        }
    }

    fn make_recovery(admissions: Vec<TableAdmission>) -> OverlayRecovery {
        OverlayRecovery {
            config: SearchConfig::aki_family(),
            delta_config: crate::delta_vote::DeltaVoteConfig::default(),
            min_mapped_regions: 1,
            candidate_tables: admissions.iter().map(|a| a.table.clone()).collect(),
            admissions,
        }
    }

    fn sections_layout(record: &DummyRecord) -> Option<(u32, OverlayLayout)> {
        let loaded_end = record.load_start + (record.rom_end - record.rom_start);
        Some((
            record.offset,
            OverlayLayout {
                rom: record.rom_start..record.rom_end,
                load_start: record.load_start,
                extent: OverlayExtent::Sections {
                    text_end: loaded_end,
                    data_end: loaded_end,
                    bss_end: record.bss_end,
                },
            },
        ))
    }

    fn parse_default(_rom: &[u8], table: &CandidateTable) -> Result<Vec<DummyRecord>, DummyError> {
        Ok(table
            .records
            .iter()
            .enumerate()
            .map(|(i, r)| {
                let len = r.rom_end - r.rom_start;
                DummyRecord {
                    offset: table.table_rom_offset + i as u32 * 0x24,
                    rom_start: r.rom_start,
                    rom_end: r.rom_end,
                    load_start: r.vram_dest,
                    bss_end: r.vram_dest + len + 0x100,
                }
            })
            .collect())
    }

    fn load_only_layout(record: &DummyRecord) -> Option<(u32, OverlayLayout)> {
        sections_layout(record).map(|(offset, layout)| {
            let extent = OverlayExtent::LoadOnly {
                allocation_end: None,
            };
            (offset, OverlayLayout { extent, ..layout })
        })
    }

    fn reconcile(admissions: Vec<TableAdmission>) -> Result<Vec<DummyRecord>, DummyError> {
        reconcile_admitted_layouts(
            &[],
            &make_recovery(admissions),
            parse_default,
            sections_layout,
            DummyError::NoUnique,
        )
    }

    /// Reconcile with the table at `non_recipe` failing to parse.
    fn reconcile_with_non_recipe(
        non_recipe: u32,
        admissions: Vec<TableAdmission>,
    ) -> Result<Vec<DummyRecord>, DummyError> {
        reconcile_admitted_layouts(
            &[],
            &make_recovery(admissions),
            |rom, table| {
                if table.table_rom_offset == non_recipe {
                    Err(DummyError::ParseFailed("non-recipe table"))
                } else {
                    parse_default(rom, table)
                }
            },
            sections_layout,
            DummyError::NoUnique,
        )
    }

    fn refused(
        admitted: usize,
        refusal: AdmittedLayoutRefusal,
    ) -> Result<Vec<DummyRecord>, DummyError> {
        Err(DummyError::NoUnique(admitted, refusal))
    }

    fn open_delta(mut admission: TableAdmission, record: usize) -> TableAdmission {
        admission.region_deltas[record] = None;
        admission.mapped_regions -= 1;
        admission
    }

    fn sources(records: &[DummyRecord]) -> Vec<u32> {
        records.iter().map(|record| record.rom_start).collect()
    }

    // Each image is 0x1000 bytes with 0x100 bytes of BSS after it.
    const X: (u32, u32, u32) = (0x4000, 0x5000, 0x8010_0000);
    const Y: (u32, u32, u32) = (0x6000, 0x7000, 0x8012_0000);
    const Z: (u32, u32, u32) = (0x8000, 0x9000, 0x8014_0000);

    #[test]
    fn no_admitted_table_is_its_own_refusal() {
        assert_eq!(
            reconcile(vec![]),
            refused(0, AdmittedLayoutRefusal::NoAdmittedTable)
        );
    }

    #[test]
    fn r1a_non_recipe_alias_subsumed_by_one_recipe_table_is_set_aside() {
        for alias in [
            make_admission(0x2000, &[Y]),
            make_admission(0x2000, &[Y, X]),
            open_delta(make_admission(0x2000, &[Y]), 0),
        ] {
            let combined =
                reconcile_with_non_recipe(0x2000, vec![alias, make_admission(0x1000, &[X, Y])])
                    .unwrap();
            assert_eq!(sources(&combined), [X.0, Y.0]);
            assert!(combined.iter().all(|record| record.offset < 0x2000));
        }
    }

    #[test]
    fn r1b_non_recipe_table_with_its_own_claim_is_refused() {
        let moved = (Y.0, Y.1, Y.2 + 0x1000);
        for items in [&[Z][..], &[Y, Z], &[moved]] {
            assert_eq!(
                reconcile_with_non_recipe(
                    0x2000,
                    vec![
                        make_admission(0x1000, &[X, Y]),
                        make_admission(0x2000, items)
                    ],
                ),
                refused(2, AdmittedLayoutRefusal::MixedNonRecipeTable)
            );
        }
        // No single recipe table states both claims.
        assert_eq!(
            reconcile_with_non_recipe(
                0x3000,
                vec![
                    make_admission(0x1000, &[X]),
                    make_admission(0x2000, &[Y]),
                    make_admission(0x3000, &[X, Y]),
                ],
            ),
            refused(3, AdmittedLayoutRefusal::MixedNonRecipeTable)
        );
    }

    #[test]
    fn malformed_sibling_cannot_hide_a_record_with_conflicting_bss() {
        // Table 0x2000 repeats X and Y. Y never parses, so neither does the table.
        let reconcile_alias = |x_bss_delta: u32| {
            reconcile_admitted_layouts(
                &[],
                &make_recovery(vec![
                    make_admission(0x1000, &[X, Y]),
                    make_admission(0x2000, &[X, Y]),
                ]),
                |rom, table| {
                    let mut records = parse_default(rom, table)?;
                    if table.table_rom_offset >= 0x2000 {
                        if records.iter().any(|record| record.rom_start == Y.0) {
                            return Err(DummyError::ParseFailed("malformed record"));
                        }
                        records[0].bss_end += x_bss_delta;
                    }
                    Ok(records)
                },
                sections_layout,
                DummyError::NoUnique,
            )
        };
        assert_eq!(sources(&reconcile_alias(0).unwrap()), [X.0, Y.0]);
        assert_eq!(
            reconcile_alias(4),
            refused(2, AdmittedLayoutRefusal::ConflictingSectionBounds)
        );
    }

    #[test]
    fn a_superset_table_cannot_carry_a_cross_kseg_alias() {
        let alias = (Z.0, Z.1, X.2 + 0x2000_0000);
        for layout in [sections_layout, load_only_layout] {
            let reconcile_superset = |superset: &[(u32, u32, u32)]| {
                let mut recovery = make_recovery(vec![
                    make_admission(0x1000, superset),
                    make_admission(0x2000, &[X]),
                ]);
                recovery.config.vram_hi = 0xa080_0000;
                reconcile_admitted_layouts(
                    &[],
                    &recovery,
                    parse_default,
                    layout,
                    DummyError::NoUnique,
                )
            };
            assert_eq!(
                reconcile_superset(&[X, alias]),
                refused(2, AdmittedLayoutRefusal::CrossKsegAliasConflict)
            );
            assert_eq!(sources(&reconcile_superset(&[X, Z]).unwrap()), [X.0, Z.0]);
        }
    }

    #[test]
    fn non_recipe_alias_whose_delta_contradicts_the_recipe_is_refused() {
        let mut alias = make_admission(0x2000, &[Y]);
        alias.region_deltas[0] = Some((0, Y.2 + 0x1000));
        assert_eq!(
            reconcile_with_non_recipe(0x2000, vec![make_admission(0x1000, &[X, Y]), alias]),
            refused(2, AdmittedLayoutRefusal::OpenDeltaConflict)
        );
    }

    #[test]
    fn a_load_only_table_cannot_vouch_for_a_non_recipe_alias() {
        assert_eq!(
            reconcile_admitted_layouts(
                &[],
                &make_recovery(vec![
                    make_admission(0x1000, &[X, Y]),
                    make_admission(0x2000, &[Y]),
                ]),
                |rom, table| match table.table_rom_offset {
                    0x2000 => Err(DummyError::ParseFailed("unreadable table")),
                    _ => parse_default(rom, table),
                },
                load_only_layout,
                DummyError::NoUnique,
            ),
            refused(2, AdmittedLayoutRefusal::MixedNonRecipeTable)
        );
    }

    #[test]
    fn all_tables_failing_to_parse_report_the_lowest_table_error() {
        let recovery = make_recovery(vec![
            make_admission(0x2000, &[Y]),
            make_admission(0x1000, &[X]),
        ]);
        let result = reconcile_admitted_layouts(
            &[],
            &recovery,
            |_, table| -> Result<Vec<DummyRecord>, _> {
                Err(DummyError::ParseFailed(match table.table_rom_offset {
                    0x1000 => "first",
                    _ => "second",
                }))
            },
            sections_layout,
            DummyError::NoUnique,
        );
        assert_eq!(result, Err(DummyError::ParseFailed("first")));
    }

    #[test]
    fn r2_open_delta_is_accepted_only_with_complete_section_extents() {
        let tables = || {
            vec![
                open_delta(make_admission(0x1000, &[X, Y]), 1),
                make_admission(0x2000, &[Z]),
            ]
        };
        assert_eq!(sources(&reconcile(tables()).unwrap()), [X.0, Y.0, Z.0]);
        // The single-table path already accepted the same open record.
        assert_eq!(
            sources(&reconcile(tables()[..1].to_vec()).unwrap()),
            [X.0, Y.0]
        );
        assert_eq!(
            reconcile_admitted_layouts(
                &[],
                &make_recovery(tables()),
                parse_default,
                load_only_layout,
                DummyError::NoUnique,
            ),
            refused(2, AdmittedLayoutRefusal::OpenDeltaConflict)
        );
    }

    #[test]
    fn r2_delta_disagreeing_with_declared_destination_is_refused() {
        let mut disagreeing = make_admission(0x2000, &[Y]);
        disagreeing.region_deltas[0] = Some(((Y.2 + 0x1000).wrapping_sub(Y.0), Y.2 + 0x1000));
        assert_eq!(
            reconcile(vec![make_admission(0x1000, &[X]), disagreeing]),
            refused(2, AdmittedLayoutRefusal::OpenDeltaConflict)
        );
    }

    #[test]
    fn r3_same_source_with_different_bounds_is_refused_and_identical_bounds_combine() {
        let tables = vec![
            make_admission(0x1000, &[X, Y]),
            make_admission(0x2000, &[Y, Z]),
        ];
        let combined = reconcile(tables.clone()).unwrap();
        assert_eq!(sources(&combined), [X.0, Y.0, Z.0]);
        assert_eq!(
            combined[1].offset, 0x1024,
            "keeps the lower descriptor offset"
        );

        let different_bss = reconcile_admitted_layouts(
            &[],
            &make_recovery(tables),
            |rom, table| {
                let mut records = parse_default(rom, table)?;
                if table.table_rom_offset == 0x2000 {
                    records[0].bss_end += 4;
                }
                Ok(records)
            },
            sections_layout,
            DummyError::NoUnique,
        );
        assert_eq!(
            different_bss,
            refused(2, AdmittedLayoutRefusal::ConflictingSectionBounds)
        );
        let moved = (Y.0, Y.1, Y.2 + 0x1000);
        assert_eq!(
            reconcile(vec![
                make_admission(0x1000, &[X, Y]),
                make_admission(0x2000, &[moved])
            ]),
            refused(2, AdmittedLayoutRefusal::ConflictingSectionBounds)
        );
    }

    #[test]
    fn r4_overlapping_rom_sources_are_refused_and_adjacent_sources_combine() {
        let long = (0x4000, 0x5800, 0x8010_0000);
        let overlapping = (0x5000, 0x6000, 0x8020_0000);
        let adjacent = (0x5800, 0x6000, 0x8020_0000);
        assert_eq!(
            reconcile(vec![
                make_admission(0x1000, &[long]),
                make_admission(0x2000, &[overlapping])
            ]),
            refused(2, AdmittedLayoutRefusal::OverlappingRomSource)
        );
        assert_eq!(
            reconcile(vec![
                make_admission(0x1000, &[X, X]),
                make_admission(0x2000, &[Y])
            ]),
            refused(2, AdmittedLayoutRefusal::OverlappingRomSource)
        );
        let combined = reconcile(vec![
            make_admission(0x1000, &[long]),
            make_admission(0x2000, &[adjacent]),
        ])
        .unwrap();
        assert_eq!(sources(&combined), [0x4000, 0x5800]);
    }

    #[test]
    fn r5_same_kseg_arenas_may_overlap_but_never_alias_across_ksegs() {
        const UNCACHED: u32 = 0x2000_0000;
        // +0x800 lands in X's loaded bytes; +0x1080 only in its zeroed tail.
        for (load_start, same_kseg) in [
            (X.2 + 0x800, true),
            (X.2 + 0x1080, true),
            (X.2 + UNCACHED, false),
            (X.2 + 0x800 + UNCACHED, false),
            (X.2 + 0x1080 + UNCACHED, false),
            (X.2 - 0x1080 + UNCACHED, false),
        ] {
            let tables = [
                make_admission(0x1000, &[X, Y]),
                make_admission(0x2000, &[(Z.0, Z.1, load_start)]),
            ];
            for order in [[0, 1], [1, 0]] {
                let mut recovery = make_recovery(order.map(|i| tables[i].clone()).to_vec());
                recovery.config.vram_hi = 0xa080_0000;
                let result = reconcile_admitted_layouts(
                    &[],
                    &recovery,
                    parse_default,
                    sections_layout,
                    DummyError::NoUnique,
                );
                if same_kseg {
                    let combined = result.unwrap();
                    assert_eq!(sources(&combined), [X.0, Y.0, Z.0]);
                    assert_eq!(combined[0].bss_end, X.2 + 0x1100);
                    assert_eq!(combined[2].bss_end, load_start + 0x1100);
                } else {
                    assert_eq!(
                        result,
                        refused(2, AdmittedLayoutRefusal::CrossKsegAliasConflict),
                        "load_start={load_start:#x}"
                    );
                }
            }
        }
    }

    #[test]
    fn r5_alias_conflict_is_found_past_an_intervening_same_kseg_arena() {
        // Sorted by physical start, X's segment has the nearer neighbour.
        let long = (0x4000, 0x6000, 0x8010_0000);
        let nested = (0x6000, 0x6100, 0x8010_0100);
        let alias = (0x8000, 0x8100, 0xa010_1000);
        let mut recovery = make_recovery(vec![
            make_admission(0x1000, &[long, nested]),
            make_admission(0x2000, &[alias]),
        ]);
        recovery.config.vram_hi = 0xa080_0000;
        assert_eq!(
            reconcile_admitted_layouts(
                &[],
                &recovery,
                parse_default,
                sections_layout,
                DummyError::NoUnique,
            ),
            refused(2, AdmittedLayoutRefusal::CrossKsegAliasConflict)
        );
    }

    #[test]
    fn load_only_fragments_and_unproven_destinations_are_refused() {
        let tables = vec![make_admission(0x1000, &[X]), make_admission(0x2000, &[Y])];
        assert_eq!(
            reconcile_admitted_layouts(
                &[],
                &make_recovery(tables.clone()),
                parse_default,
                load_only_layout,
                DummyError::NoUnique,
            ),
            refused(2, AdmittedLayoutRefusal::UnboundedLoadOnlyFragments)
        );
        assert_eq!(
            reconcile_admitted_layouts(
                &[],
                &make_recovery(tables),
                parse_default,
                |_| None,
                DummyError::NoUnique,
            ),
            refused(2, AdmittedLayoutRefusal::UnprovenLoadDestination)
        );
    }

    #[test]
    fn records_outside_the_searched_window_are_refused() {
        let low = (0x6000, 0x7000, 0x8000_0000);
        let bss_past_end = (0x6000, 0x7000, 0x803f_f000);
        for (item, vram_lo, vram_hi) in [
            (low, 0x8001_0000, 0x8080_0000),
            (bss_past_end, 0x8000_0000, 0x8040_0000),
        ] {
            let mut recovery = make_recovery(vec![
                make_admission(0x1000, &[X]),
                make_admission(0x2000, &[item]),
            ]);
            recovery.config.vram_lo = vram_lo;
            recovery.config.vram_hi = vram_hi;
            assert_eq!(
                reconcile_admitted_layouts(
                    &[],
                    &recovery,
                    parse_default,
                    sections_layout,
                    DummyError::NoUnique,
                ),
                refused(2, AdmittedLayoutRefusal::OutsideAddressWindow)
            );
        }
    }

    #[test]
    fn admission_metadata_disagreeing_with_its_table_is_refused() {
        let mut wrong_mapped_count = make_admission(0x2000, &[Y]);
        wrong_mapped_count.mapped_regions = 0;
        let mut missing_deltas = make_admission(0x2000, &[Y]);
        missing_deltas.region_deltas.clear();
        for bad in [
            wrong_mapped_count,
            missing_deltas,
            make_admission(0x2000, &[]),
        ] {
            assert_eq!(
                reconcile(vec![make_admission(0x1000, &[X]), bad]),
                refused(2, AdmittedLayoutRefusal::InconsistentAdmission)
            );
        }
    }
}

//! Reconcile the layout claims of already-admitted physical descriptor tables.

use super::{CandidateTable, OverlayRecovery};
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

pub(crate) fn reconcile_admitted_layouts<T, E>(
    rom: &[u8],
    recovery: &OverlayRecovery,
    parse: impl Fn(&[u8], &CandidateTable) -> Result<Vec<T>, E>,
    layout_of: impl Fn(&T) -> Option<(u32, OverlayLayout)>,
    no_unique: impl Fn(usize) -> E,
) -> Result<Vec<T>, E> {
    let mut admitted: Vec<_> = recovery.admissions.iter().filter(|a| a.admitted).collect();
    let admitted_count = admitted.len();
    let ambiguous = || no_unique(admitted_count);
    match admitted.as_slice() {
        [] => return Err(ambiguous()),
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
    let mut layouts: Vec<_> = admitted.iter().map(|a| parse(rom, &a.table)).collect();
    if layouts.iter().all(Result::is_err) {
        return layouts.swap_remove(0);
    }

    let mut by_source = BTreeMap::<_, (u32, OverlayLayout, T)>::new();
    let mut largest = 0;
    for (admission, records) in admitted.iter().zip(layouts) {
        let records = records.map_err(|_| ambiguous())?;
        let count = records.len();
        if count == 0
            || count != admission.region_deltas.len()
            || count != admission.table.records.len()
            || count != admission.mapped_regions as usize
        {
            return Err(ambiguous());
        }
        let mut sources = BTreeSet::new();
        for ((record, declared), delta) in records
            .into_iter()
            .zip(&admission.table.records)
            .zip(&admission.region_deltas)
        {
            let (offset, layout) = layout_of(&record).ok_or_else(ambiguous)?;
            let key = (layout.rom.start, layout.rom.end);
            let loaded_end = layout
                .load_start
                .checked_add(layout.rom.end - layout.rom.start)
                .ok_or_else(ambiguous)?;
            let extent_end = match layout.extent {
                OverlayExtent::LoadOnly { allocation_end } => {
                    loaded_end.max(allocation_end.unwrap_or(loaded_end))
                }
                OverlayExtent::Sections { bss_end, .. } => bss_end,
            };
            if key != (declared.rom_start, declared.rom_end)
                || layout.load_start != declared.vram_dest
                || *delta
                    != Some((
                        layout.load_start.wrapping_sub(layout.rom.start),
                        layout.load_start,
                    ))
                || layout.load_start < recovery.config.vram_lo
                || extent_end > recovery.config.vram_hi
                || !sources.insert(key)
            {
                return Err(ambiguous());
            }
            match by_source.entry(key) {
                Entry::Vacant(entry) => {
                    entry.insert((offset, layout, record));
                }
                Entry::Occupied(mut entry) => {
                    if entry.get().1 != layout {
                        return Err(ambiguous());
                    }
                    if offset < entry.get().0 {
                        entry.insert((offset, layout, record));
                    }
                }
            }
        }
        largest = largest.max(count);
    }

    let mut previous_end = 0;
    for &(start, end) in by_source.keys() {
        if start < previous_end {
            return Err(ambiguous());
        }
        previous_end = end;
    }
    // A table that already contains the entire layout proves any shared slots.
    // Independent fragments must bound each slot's entire write through BSS.
    if by_source.len() != largest {
        let mut slot_ends = BTreeMap::<u32, u32>::new();
        for (_, layout, _) in by_source.values() {
            let OverlayExtent::Sections { bss_end, .. } = layout.extent else {
                return Err(ambiguous());
            };
            slot_ends
                .entry(layout.load_start)
                .and_modify(|end| *end = (*end).max(bss_end))
                .or_insert(bss_end);
        }
        // Only equal virtual starts share a slot. Distinct KSEG aliases still conflict.
        let mut writes = Vec::with_capacity(slot_ends.len());
        for (start, end) in slot_ends {
            let physical = direct_mapped_physical_span(start, end).ok_or_else(ambiguous)?;
            writes.push((physical.start, physical.end));
        }
        writes.sort_unstable();
        if writes.windows(2).any(|pair| pair[1].0 < pair[0].1) {
            return Err(ambiguous());
        }
    }
    Ok(by_source
        .into_values()
        .map(|(_, _, record)| record)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay_regions::{
        CandidateRecord, DestinationFieldSemantics, SearchConfig, SourceEndSemantics,
        TableAdmission,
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
        NoUnique(usize),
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

    #[test]
    fn rejects_overlapping_rom_source_intervals_across_admitted_tables() {
        let a = make_admission(0x1000, &[(0x4000, 0x5800, 0x8010_0000)]);
        let b = make_admission(0x2000, &[(0x5000, 0x6000, 0x8020_0000)]);
        let recovery = make_recovery(vec![a, b]);
        let err = reconcile_admitted_layouts(
            &[],
            &recovery,
            parse_default,
            sections_layout,
            DummyError::NoUnique,
        )
        .unwrap_err();
        assert_eq!(err, DummyError::NoUnique(2));
    }

    #[test]
    fn rejects_delta_disagreeing_with_declared_destination() {
        let a = make_admission(0x1000, &[(0x4000, 0x5000, 0x8010_0000)]);
        let mut b = make_admission(0x2000, &[(0x6000, 0x7000, 0x8020_0000)]);
        b.region_deltas[0] = Some((0x8021_0000u32.wrapping_sub(0x6000), 0x8021_0000));
        let recovery = make_recovery(vec![a, b]);
        let err = reconcile_admitted_layouts(
            &[],
            &recovery,
            parse_default,
            sections_layout,
            DummyError::NoUnique,
        )
        .unwrap_err();
        assert_eq!(err, DummyError::NoUnique(2));
    }

    #[test]
    fn rejects_record_outside_vram_lo_or_vram_hi_bounds() {
        let a = make_admission(0x1000, &[(0x4000, 0x5000, 0x8010_0000)]);
        let b_low = make_admission(0x2000, &[(0x6000, 0x7000, 0x8000_0000)]);
        let mut recovery_low = make_recovery(vec![a.clone(), b_low]);
        recovery_low.config.vram_lo = 0x8001_0000;
        assert_eq!(
            reconcile_admitted_layouts(
                &[],
                &recovery_low,
                parse_default,
                sections_layout,
                DummyError::NoUnique,
            ),
            Err(DummyError::NoUnique(2))
        );

        let b_high = make_admission(0x2000, &[(0x6000, 0x7000, 0x803f_f000)]);
        let mut recovery_high = make_recovery(vec![a, b_high]);
        recovery_high.config.vram_hi = 0x8040_0000; // bss_end = 0x8040_0100 > vram_hi
        assert_eq!(
            reconcile_admitted_layouts(
                &[],
                &recovery_high,
                parse_default,
                sections_layout,
                DummyError::NoUnique,
            ),
            Err(DummyError::NoUnique(2))
        );
    }

    #[test]
    fn rejects_record_count_mismatches_against_admission_metadata() {
        let a = make_admission(0x1000, &[(0x4000, 0x5000, 0x8010_0000)]);
        let mut b = make_admission(0x2000, &[(0x6000, 0x7000, 0x8020_0000)]);
        b.mapped_regions = 0;
        let recovery = make_recovery(vec![a.clone(), b]);
        assert_eq!(
            reconcile_admitted_layouts(
                &[],
                &recovery,
                parse_default,
                sections_layout,
                DummyError::NoUnique,
            ),
            Err(DummyError::NoUnique(2))
        );

        let mut b_deltas = make_admission(0x2000, &[(0x6000, 0x7000, 0x8020_0000)]);
        b_deltas.region_deltas.clear();
        let recovery_deltas = make_recovery(vec![a, b_deltas]);
        assert_eq!(
            reconcile_admitted_layouts(
                &[],
                &recovery_deltas,
                parse_default,
                sections_layout,
                DummyError::NoUnique,
            ),
            Err(DummyError::NoUnique(2))
        );
    }

    #[test]
    fn mixed_parse_success_and_failure_returns_no_unique() {
        let a = make_admission(0x1000, &[(0x4000, 0x5000, 0x8010_0000)]);
        let b = make_admission(0x2000, &[(0x6000, 0x7000, 0x8020_0000)]);
        let recovery = make_recovery(vec![a, b]);
        let err = reconcile_admitted_layouts(
            &[],
            &recovery,
            |_rom, table| {
                if table.table_rom_offset == 0x1000 {
                    parse_default(&[], table)
                } else {
                    Err(DummyError::ParseFailed("non-recipe table"))
                }
            },
            sections_layout,
            DummyError::NoUnique,
        )
        .unwrap_err();
        assert_eq!(err, DummyError::NoUnique(2));
    }

    #[test]
    fn partially_overlapping_tables_combine_when_writes_are_disjoint_and_reject_overlap() {
        let x = (0x4000, 0x5000, 0x8010_0000);
        let y = (0x6000, 0x7000, 0x8012_0000);
        let z_disjoint = (0x8000, 0x9000, 0x8014_0000);
        let z_overlap = (0x8000, 0x9000, 0x8010_0800);

        let ok_recovery = make_recovery(vec![
            make_admission(0x1000, &[x, y]),
            make_admission(0x2000, &[y, z_disjoint]),
        ]);
        let combined = reconcile_admitted_layouts(
            &[],
            &ok_recovery,
            parse_default,
            sections_layout,
            DummyError::NoUnique,
        )
        .expect("partially overlapping tables with disjoint writes should combine");
        assert_eq!(combined.len(), 3);
        assert_eq!(combined[0].rom_start, 0x4000);
        assert_eq!(combined[1].rom_start, 0x6000);
        assert_eq!(combined[1].offset, 0x1024); // keeps lower descriptor offset
        assert_eq!(combined[2].rom_start, 0x8000);

        let bad_recovery = make_recovery(vec![
            make_admission(0x1000, &[x, y]),
            make_admission(0x2000, &[y, z_overlap]),
        ]);
        assert_eq!(
            reconcile_admitted_layouts(
                &[],
                &bad_recovery,
                parse_default,
                sections_layout,
                DummyError::NoUnique,
            ),
            Err(DummyError::NoUnique(2))
        );
    }
}

//! Linked section descriptors separated by vacant or sub-floor slots.
use super::*;

const STRIDE: u32 = 7 * 4;
const MAX_SLOT_DISTANCE: u32 = 16;

struct Segment {
    record: CandidateRecord,
    allocation_end: u32,
}

fn segment(rom: &[u8], offset: u32, config: &SearchConfig) -> Option<Segment> {
    let row = rom.get(offset as usize..offset.checked_add(STRIDE)? as usize)?;
    let field = |i| read_u32_be(row, i);
    let record = CandidateRecord {
        vram_dest: field(0)?,
        rom_start: field(8)?,
        rom_end: field(12)?,
    };
    let allocation_end = field(4)?;
    let text_end = field(20)?;
    if !record_valid(&record, rom.len() as u32, config, rom)
        || field(16)? != record.vram_dest
        || field(24)? != 0
        || !text_end.is_multiple_of(4)
        || !allocation_end.is_multiple_of(4)
        || text_end <= record.vram_dest
        || text_end > record.vram_dest + record.byte_len()
        || record.vram_dest + record.byte_len() > allocation_end
        || allocation_end > config.vram_hi
    {
        return None;
    }
    Some(Segment {
        record,
        allocation_end,
    })
}

fn linked_pair(
    rom: &[u8],
    config: &SearchConfig,
    anchor: u32,
    direction: i32,
) -> Option<CandidateTable> {
    let short = SearchConfig {
        min_region_len: 0,
        ..config.clone()
    };
    for distance in 1..=MAX_SLOT_DISTANCE {
        let stride = STRIDE * distance;
        let offset = anchor.checked_add_signed(direction * stride as i32)?;
        if offset < config.min_rom_offset {
            return None;
        }
        let row = rom.get(offset as usize..offset.checked_add(STRIDE)? as usize)?;
        if row.iter().all(|&byte| byte == 0) {
            continue;
        }
        // A short section can establish slot alignment, never a mapping.
        let other = segment(rom, offset, &short)?;
        if !record_valid(&other.record, rom.len() as u32, config, rom) {
            continue;
        }
        let here = segment(rom, anchor, config)?;
        let (left, right) = if offset < anchor {
            (other, here)
        } else {
            (here, other)
        };
        if distance == 1
            || left.record.rom_end != right.record.rom_start
            || left.allocation_end != right.record.vram_dest
        {
            return None;
        }
        // Preserve the actual spacing for independent descriptor re-reads.
        return Some(CandidateTable {
            table_rom_offset: offset.min(anchor),
            record_stride: stride,
            field_rom_start: 8,
            field_rom_end: 12,
            field_vram_dest: 0,
            source_end_field: SourceEndSemantics::ExclusiveEnd,
            destination_field: DestinationFieldSemantics::Start,
            records: vec![left.record, right.record],
        });
    }
    None
}

fn prove_pair(
    rom: &[u8],
    delta_config: &DeltaVoteConfig,
    table: CandidateTable,
) -> Option<TableAdmission> {
    let mut region_deltas = Vec::new();
    for rec in &table.records {
        let bytes = rom.get(rec.rom_start as usize..rec.rom_end as usize)?;
        let DeltaVoteOutcome::Admitted { delta, va_start } =
            infer_region_delta(bytes, rec.rom_start, &[], delta_config).outcome
        else {
            return None;
        };
        if va_start != rec.vram_dest {
            return None;
        }
        descriptor_mapping_corroborated(bytes, MappingHypothesis::from_delta(*rec, va_start)?)
            .ok()?;
        region_deltas.push(Some((delta, va_start)));
    }
    Some(TableAdmission {
        table,
        admitted: true,
        mapped_regions: 2,
        region_deltas,
    })
}

pub(super) fn extend(
    rom: &[u8],
    recovery: &mut OverlayRecovery,
    fallback_keys: &BTreeSet<(usize, usize)>,
) {
    let config = &recovery.config;
    if config.min_records > 2
        || recovery.min_mapped_regions > 2
        || !config.strides.contains(&STRIDE)
    {
        return;
    }
    let mut pairs = Vec::new();
    for (index, admission) in recovery.admissions.iter().enumerate() {
        // The new votes can invalidate fallbacks, so an anchor must stand
        // independently of every fallback that will be reconsidered.
        if !admission.admitted
            || fallback_keys
                .range((index, 0)..=(index, usize::MAX))
                .next()
                .is_some()
        {
            continue;
        }
        let table = &admission.table;
        if table.record_stride != STRIDE
            || table.source_end_field != SourceEndSemantics::ExclusiveEnd
            || table.destination_field != DestinationFieldSemantics::Start
            || table.field_vram_dest.checked_add(8) != Some(table.field_rom_start)
            || table.field_rom_start.checked_add(4) != Some(table.field_rom_end)
            || table.records.len() < 2
            || delta_destination_agreements(admission) != table.records.len()
        {
            continue;
        }
        let Some(first) = table.table_rom_offset.checked_add(table.field_vram_dest) else {
            continue;
        };
        let slot = |i: usize| first.checked_add(u32::try_from(i).ok()?.checked_mul(STRIDE)?);
        if !table.records.iter().enumerate().all(|(i, r)| {
            slot(i)
                .and_then(|p| segment(rom, p, config))
                .is_some_and(|s| s.record == *r)
        }) {
            continue;
        }
        let Some(last) = slot(table.records.len() - 1) else {
            continue;
        };
        for (anchor, direction) in [(first, -1), (last, 1)] {
            if let Some(pair) = linked_pair(rom, config, anchor, direction) {
                pairs.push(pair);
            }
        }
    }
    let existing: Vec<_> = recovery
        .admissions
        .iter()
        .filter(|a| a.admitted)
        .flat_map(|a| &a.table.records)
        .copied()
        .collect();
    let conflicts = |a: &CandidateRecord, b: &CandidateRecord| {
        a != b && a.rom_start < b.rom_end && b.rom_start < a.rom_end
    };
    for pair in &pairs {
        if pair.records.iter().all(|r| existing.contains(r))
            || pair.records.iter().any(|r| {
                existing
                    .iter()
                    .chain(pairs.iter().flat_map(|t| &t.records))
                    .any(|other| conflicts(r, other))
            })
        {
            continue;
        }
        if let Some(admission) = prove_pair(rom, &recovery.delta_config, pair.clone()) {
            recovery.candidate_tables.push(pair.clone());
            recovery.admissions.push(admission);
        }
    }
}

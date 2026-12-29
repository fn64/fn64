use super::*;

#[path = "../../../../fn64-session/tests/support/compressed.rs"]
mod compressed;
#[path = "../../../../fn64-session/tests/support/elf_rom.rs"]
mod elf_rom;

#[test]
fn elf_boot_packs_only_initialized_code_at_the_true_entry() {
    for wide in [false, true] {
        for (entry, segments) in [
            (elf_rom::ENTRY, elf_rom::segments()),
            (
                compressed::COMPRESSED_ENTRY,
                compressed::compressed_segments(),
            ),
        ] {
            let bytes = elf_rom::elf_rom(wide, entry, &segments);
            let discovery = fn64_discover::run_discovery_auto_detailed(&bytes).unwrap();
            let rom = discovery.rom;
            let prepared = prepare_rom_recompile(&rom, discovery.outcome, None).unwrap();
            assert_eq!(prepared.resident, BOOT_BANK);
            assert_eq!(prepared.composed_bank_count, 1);
            let bank = &prepared.materialized[0];
            assert_eq!(bank.blocks[0].start_va, entry);
            assert_eq!(bank.blocks[0].words[0], 0x3c08_8000);
            let plan =
                overlay_banks::plan_elf(&rom, &prepared.physical, &prepared.materialized, true)
                    .unwrap();
            assert!(!plan.emit().unwrap().is_empty());
            assert_eq!(rom.bytes, bytes);
        }
    }
}

#[test]
fn elf_boot_cross_segment_call_reaches_only_executable_loads() {
    let mut loads = compressed::compressed_segments();
    let mut secondary = elf_rom::segments().remove(1);
    secondary.flags = 5;
    secondary.bytes = [0x03e0_0008u32, 0x2402_002a]
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect();
    loads[2] = secondary;
    let code = &mut loads[1].bytes[7 + 8..];
    code[..8].copy_from_slice(&0x0c00_0400_0000_0000u64.to_be_bytes());
    loads.swap(1, 2);
    let bytes = elf_rom::elf_rom(true, compressed::COMPRESSED_ENTRY, &loads);
    let discovery = fn64_discover::run_discovery_auto_detailed(&bytes).unwrap();
    let rom = discovery.rom;
    let prepared = prepare_rom_recompile(&rom, discovery.outcome, None).unwrap();
    assert_eq!(prepared.resident, BOOT_BANK);
    assert_eq!(prepared.materialized.len(), 2);
    let callee = &prepared.materialized[1];
    assert_eq!(callee.blocks[0].start_va, 0x8000_1000);
    assert_eq!(callee.blocks[0].words, [0x03e0_0008, 0x2402_002a]);
    for compile_gaps in [false, true] {
        let plan = overlay_banks::plan_elf(
            &rom,
            &prepared.physical,
            &prepared.materialized,
            compile_gaps,
        )
        .unwrap();
        assert!(plan.images.is_empty());
        assert!(plan.resident.blocks.contains(&callee.blocks[0]));
        let shards = plan.emit().unwrap();
        assert!(shards.iter().any(|shard| shard.start_va == 0x8000_1000));
    }
}

#[test]
fn elf_boot_receipt_rechecks_the_source_and_excludes_partial_words_and_bss() {
    use fn64_discover::snapshot_inputs::{prepare_snapshot_banks, PrepareSnapshotBanksError};

    for (entry, mut segments, code) in [
        (elf_rom::ENTRY, elf_rom::segments(), 0),
        (
            compressed::COMPRESSED_ENTRY,
            compressed::compressed_segments(),
            1,
        ),
    ] {
        let text = &mut segments[code];
        let expected = text.mem_len as usize;
        text.mem_len += 128;
        text.bytes.push(0x42);
        if code == 1 {
            text.bytes[6] += 1; // one more literal
        }
        let last = elf_rom::ELF_AT + text.file_at as usize + text.bytes.len() - 1;
        let bytes = elf_rom::elf_rom(false, entry, &segments);
        let (mut rom, facts) = fn64_discover::run_discovery(&bytes, None).unwrap();
        let prepared = prepare_snapshot_banks(&rom, &facts).unwrap();
        assert_eq!(prepared.banks().len(), 1);
        let bank = &prepared.banks()[0];
        assert_eq!(bank.bytes.len(), expected);
        assert_eq!(bank.traversal_seeds, [entry]);
        if code == 1 {
            // Even a change outside the word prefix invalidates the receipt.
            rom.bytes[last] ^= 1;
            assert!(matches!(
                prepare_snapshot_banks(&rom, &facts),
                Err(PrepareSnapshotBanksError::EvaluatedImageRederivation { .. })
            ));
        }
    }
}

#[test]
fn elf_boot_rejects_conflicting_physical_loads_and_invalid_compression() {
    use fn64_discover::{elf_boot::ElfBootError, RomRejectReason};
    let mut loads = compressed::compressed_segments();
    loads[2].paddr = 0xa000_0408;
    let reject = |loads: &[elf_rom::Segment]| {
        let rom = elf_rom::elf_rom(true, compressed::COMPRESSED_ENTRY, loads);
        fn64_discover::run_discovery_auto_detailed(&rom).unwrap_err()
    };
    assert_eq!(
        reject(&loads),
        RomRejectReason::ElfBoot(ElfBootError::OverlappingLoads)
    );
    loads[1].bytes[2] = 0;
    assert_eq!(
        reject(&loads),
        RomRejectReason::ElfBoot(ElfBootError::InvalidLz4(1))
    );
}

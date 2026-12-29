use super::*;
use crate::discover::BootBank;
use crate::discover::{DiscoverOptions, PreparedRom, SessionError};
use fn64_abi::recompiled::Lz4RomBlock;
use fn64_runtime::TvType;

#[path = "../../tests/support/elf_rom.rs"]
mod elf_rom;
use elf_rom::{elf_rom, segments, Segment, ELF_AT, ENTRY};

fn parse(rom: &[u8]) -> Result<ElfBoot, ElfBootError> {
    ElfBoot::find(rom).expect("the ROM holds an ELF")
}

#[test]
fn both_elf_classes_give_the_same_boot() {
    let [narrow, wide] = [false, true].map(|wide| parse(&elf_rom(wide, ENTRY, &segments())));
    let boot = wide.unwrap();
    assert_eq!(narrow.unwrap(), boot);
    assert_eq!(boot.entry, ENTRY);
    assert_eq!(boot.entry_segment(), &boot.segments[0]);
    assert_eq!(
        boot.segments,
        [
            BootBank {
                rom_start: 0x1d00,
                rom_end: 0x1d2c,
                va_start: 0x8000_0400,
                decoded: None,
            },
            BootBank {
                rom_start: 0x1e00,
                rom_end: 0x1e08,
                va_start: 0x8000_1000,
                decoded: None,
            },
        ]
    );
}

#[test]
fn boot_flags_name_the_console_and_the_elf() {
    let boot = parse(&elf_rom(true, ENTRY, &segments())).unwrap();
    let dmem = boot.sp_dmem(TvType::Mpal);
    assert_eq!(dmem[0..4], 0x80_0000u32.to_be_bytes());
    assert_eq!(dmem[8..16], [0, 2, 0, 0, 0, 0x19, 0, 0]);
    assert!(dmem[16..].iter().all(|&byte| byte == 0));
}

#[test]
fn only_a_loadable_mips_executable_boots() {
    let with = |change: fn(&mut Vec<Segment>)| {
        let mut segments = segments();
        change(&mut segments);
        parse(&elf_rom(true, ENTRY, &segments)).unwrap_err()
    };
    assert_eq!(with(|s| s[1].flags |= 0x1000), ElfBootError::Compressed(1));
    assert_eq!(with(|s| s[1].vaddr += 4), ElfBootError::Misaligned(1));
    assert_eq!(with(|s| s[1].file_at += 1), ElfBootError::Misaligned(1));
    assert_eq!(
        with(|s| s[1].file_at = 0x4000),
        ElfBootError::SegmentOutsideRom(1)
    );
    assert_eq!(
        with(|s| s[1].vaddr = 0x0000_1000),
        ElfBootError::SegmentOutsideRdram(1)
    );
    assert_eq!(
        with(|s| s[1].mem_len = 0x80_0000),
        ElfBootError::SegmentOutsideRdram(1)
    );
    assert_eq!(
        with(|s| s[1].mem_len = 4),
        ElfBootError::SegmentOutsideRdram(1)
    );
    assert_eq!(
        with(|s| s[0].flags = 4),
        ElfBootError::EntryNotLoaded(ENTRY)
    );
    for (at, byte) in [(4, 3), (5, 1), (0x11, 3), (0x13, 3)] {
        let mut rom = elf_rom(true, ENTRY, &segments());
        rom[ELF_AT + at] = byte;
        assert_eq!(parse(&rom), Err(ElfBootError::NotMipsExecutable), "{at:#x}");
    }
    for len in [ELF_AT + 4, ELF_AT + 0x20, ELF_AT + 0x60] {
        let mut rom = elf_rom(true, ENTRY, &segments());
        rom.truncate(len);
        assert_eq!(parse(&rom), Err(ElfBootError::Truncated), "{len:#x}");
    }
}

#[test]
fn a_rom_without_an_elf_keeps_the_ipl3_refusal() {
    let mut rom = elf_rom(true, ENTRY, &segments());
    rom[ELF_AT] = 0;
    assert_eq!(ElfBoot::find(&rom), None);
    assert!(matches!(
        PreparedRom::discover(&rom, DiscoverOptions::default()),
        Err(SessionError::BootBankOpen(_))
    ));
    let mut compressed = segments();
    compressed[0].flags |= 0x1000;
    assert!(matches!(
        PreparedRom::discover(
            &elf_rom(true, ENTRY, &compressed),
            DiscoverOptions::default()
        ),
        Err(SessionError::Elf(ElfBootError::Compressed(0)))
    ));
}

#[path = "../../tests/support/compressed.rs"]
mod compressed;
use compressed::{compressed_segments, COMPRESSED_ENTRY};

#[test]
fn compressed_elf_uses_the_expanded_entry_and_preserves_the_original_rom() {
    for wide in [false, true] {
        let mut loads = compressed_segments();
        loads[2] = segments().remove(1);
        let rom = elf_rom(wide, COMPRESSED_ENTRY, &loads);
        let prepared = PreparedRom::discover(&rom, DiscoverOptions::default()).unwrap();
        assert_eq!(prepared.rom, rom);
        assert_eq!(prepared.entry_pc(), COMPRESSED_ENTRY);
        assert_eq!(prepared.entry_word(), 0x3c08_8000);
        let boot = prepared.elf.unwrap();
        assert_eq!(boot.segments.len(), 2);
        let text = &boot.segments[0];
        assert_eq!(text.va_start, loads[1].paddr);
        assert_eq!(&text.bytes(&rom)[..64], &[0xaa; 64]);
        assert_eq!(&text.bytes(&rom)[64..], segments()[0].bytes);
        assert_eq!(boot.segments[1].bytes(&rom), loads[2].bytes);
    }
}

#[test]
fn compressed_elf_rejects_truncation_bad_distances_and_invalid_endings() {
    let reject = |data: &[u8]| {
        let mut loads = compressed_segments();
        loads[2].bytes = data.to_vec();
        assert_eq!(
            parse(&elf_rom(false, COMPRESSED_ENTRY, &loads)),
            Err(ElfBootError::InvalidLz4(2)),
            "{data:?}"
        );
    };
    let valid = &compressed_segments()[2].bytes;
    for cut in 0..valid.len() {
        reject(&valid[..cut]);
    }
    for distance in [0, 5] {
        let mut invalid = valid.clone();
        invalid[5] = distance;
        reject(&invalid);
    }
    reject(&[0xf0, 255]);
    reject(&[0x1f, 1, 1, 0, 255]);
    reject(&[0x18, 1, 1, 0, 0x40, 1, 2, 3, 4]);
    reject(&[0x10, 1, 1, 0, 0x50, 1, 2, 3, 4, 5]);
    reject(&[valid.as_slice(), &[0]].concat());
}

#[test]
fn compressed_elf_bounds_expansion_and_excludes_bss_from_the_entry() {
    let mut loads = compressed_segments();
    loads[1].mem_len -= 1;
    assert_eq!(
        parse(&elf_rom(false, COMPRESSED_ENTRY, &loads)),
        Err(ElfBootError::InvalidLz4(1))
    );
    loads[1].mem_len += 128;
    let bss_entry = loads[1].paddr + 108;
    assert_eq!(
        parse(&elf_rom(false, bss_entry, &loads)),
        Err(ElfBootError::EntryNotLoaded(bss_entry))
    );
    loads[1].bytes = vec![0x1f, 1, 1, 0, 255, 255, 0, 0x50, 1, 2, 3, 4, 5];
    assert_eq!(
        parse(&elf_rom(false, COMPRESSED_ENTRY, &loads)),
        Err(ElfBootError::InvalidLz4(1))
    );
}

#[test]
fn compressed_elf_checks_both_addresses_and_the_total_memory_budget() {
    let with = |change: fn(&mut [Segment])| {
        let mut loads = compressed_segments();
        change(&mut loads);
        parse(&elf_rom(true, COMPRESSED_ENTRY, &loads)).unwrap_err()
    };
    assert_eq!(with(|s| s[0].bytes.clear()), ElfBootError::Compressed(1));
    assert_eq!(
        with(|s| s[1].vaddr = 0x807f_fff8),
        ElfBootError::SegmentOutsideRdram(1)
    );
    assert_eq!(
        with(|s| s[1].paddr = 0x807f_fff8),
        ElfBootError::SegmentOutsideRdram(1)
    );
    assert_eq!(
        with(|s| s[1].paddr = 0x400),
        ElfBootError::SegmentOutsideRdram(1)
    );
    assert_eq!(with(|s| s[1].paddr += 4), ElfBootError::Misaligned(1));
    assert_eq!(
        with(|s| s[1].mem_len = u32::MAX),
        ElfBootError::SegmentOutsideRdram(1)
    );
    assert_eq!(
        with(|s| {
            s[2].paddr = 0xa000_0000;
            s[2].mem_len = crate::GUEST_RDRAM_LEN as u32;
        }),
        ElfBootError::SegmentOutsideRdram(2)
    );
}

#[test]
fn compressed_elf_rejects_overflowing_wide_file_ranges() {
    let mut rom = elf_rom(true, COMPRESSED_ENTRY, &compressed_segments());
    let header = ELF_AT + 0x40 + 0x38;
    for field in [0x08, 0x20] {
        let range = header + field..header + field + 8;
        let old = rom[range.clone()].to_vec();
        rom[range.clone()].fill(0xff);
        assert!(matches!(
            parse(&rom),
            Err(ElfBootError::SegmentOutsideRom(1) | ElfBootError::Truncated)
        ));
        rom[range].copy_from_slice(&old);
    }
}

#[test]
fn compressed_elf_caps_input_before_normalization_and_expansion() {
    let limit = fn64_rom_intake::MAX_ROM_BYTES;
    assert!(matches!(
        PreparedRom::discover(&vec![0; limit + 4], DiscoverOptions::default()),
        Err(SessionError::RomTooLarge(bytes)) if bytes == limit
    ));
    let mut rom = elf_rom(false, COMPRESSED_ENTRY, &compressed_segments());
    let file_size = ELF_AT + 0x34 + 0x20 + 0x10;
    rom[file_size..file_size + 4].copy_from_slice(&u32::MAX.to_be_bytes());
    assert_eq!(parse(&rom), Err(ElfBootError::SegmentOutsideRom(1)));
    assert!(Lz4RomBlock::decode(&[0x10, 1], crate::GUEST_RDRAM_LEN + 1).is_none());
}

#[test]
fn canonical_tail_matches_intake_discovery_and_session() {
    use sha2::Digest;
    for trailing in 1..=3 {
        let mut raw = elf_rom(false, ENTRY, &segments());
        raw.extend_from_slice(&[0x51, 0x62, 0x73][..trailing]);
        let mut padded = raw.clone();
        padded.resize(raw.len().next_multiple_of(4), 0);
        let intake = fn64_rom_intake::normalize_rom_bytes(raw.clone()).unwrap();
        let discovery = fn64_discover_core::rom::normalize(&raw).unwrap();
        let session = PreparedRom::discover(&raw, DiscoverOptions::default()).unwrap();
        assert_eq!(intake.bytes, padded);
        assert_eq!(discovery.bytes, padded);
        assert_eq!(session.rom, padded);
        assert_eq!(intake.sha256, discovery.sha256);
        assert_eq!(session.sha256, sha2::Sha256::digest(&padded).as_slice());
        for magic in [0x3780_4012u32, 0x4012_3780] {
            raw[..4].copy_from_slice(&magic.to_be_bytes());
            assert!(matches!(
                fn64_rom_intake::normalize_rom_bytes(raw.clone()),
                Err(fn64_rom_intake::RomIntakeError::NotWordAligned { .. })
            ));
            assert!(matches!(
                PreparedRom::discover(&raw, DiscoverOptions::default()),
                Err(SessionError::Rom(
                    fn64_discover_core::rom::RomRejectReason::NotWordAligned { .. }
                ))
            ));
        }
    }
}

#[test]
fn expanded_cart_limit_is_inclusive() {
    let limit = 128 * 1024 * 1024;
    let mut raw = elf_rom(false, ENTRY, &segments());
    raw.resize(limit, 0);
    raw[limit - 1] = 0xa5;
    let image = fn64_rom_intake::normalize_rom_bytes(raw).unwrap();
    let prepared = PreparedRom::discover(&image.bytes, DiscoverOptions::default()).unwrap();
    assert_eq!(prepared.rom[limit - 1], 0xa5);
    let mut dma = fn64_runtime::PiDma::new(fn64_runtime::InMemoryRom::new(prepared.rom));
    let mut rdram = fn64_runtime::Rdram::new(64);
    dma.start_dma(
        &mut rdram,
        fn64_runtime::DmaDirection::ToRdram,
        fn64_runtime::RdramAddr::from_offset(0),
        fn64_runtime::PiDeviceAddress::RomOffset(limit as u32 - 4),
        8,
    );
    assert_eq!(rdram.dma_read_bytes_flat(0, 8), [0, 0, 0, 0xa5, 0, 0, 0, 2]);
    let mut oversized = image.bytes;
    oversized.push(0);
    assert!(
        matches!(PreparedRom::discover(&oversized, DiscoverOptions::default()), Err(SessionError::RomTooLarge(n)) if n == limit)
    );
    assert!(matches!(
        fn64_rom_intake::normalize_rom_bytes(oversized),
        Err(fn64_rom_intake::RomIntakeError::ExceedsSizeLimit { .. })
    ));
}

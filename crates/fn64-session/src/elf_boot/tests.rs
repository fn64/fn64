use super::*;
use crate::discover::{DiscoverOptions, PreparedRom, SessionError};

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
    assert_eq!(boot.entry_segment, boot.segments[0]);
    assert_eq!(
        boot.segments,
        [
            BootBank {
                rom_start: 0x1d00,
                rom_end: 0x1d2c,
                va_start: 0x8000_0400
            },
            BootBank {
                rom_start: 0x1e00,
                rom_end: 0x1e08,
                va_start: 0x8000_1000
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

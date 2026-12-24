use super::*;
use crate::discover::{DiscoverOptions, PreparedRom, SessionError};
use crate::start::StartOptions;

const ELF_AT: usize = 0x1900;
const ENTRY: u32 = 0x8000_0408;

struct Segment {
    flags: u32,
    file_at: u32,
    vaddr: u32,
    bytes: Vec<u8>,
    mem_len: u32,
}

impl Segment {
    fn new(flags: u32, file_at: u32, vaddr: u32, words: &[u32]) -> Self {
        let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_be_bytes()).collect();
        let mem_len = bytes.len() as u32;
        Self { flags, file_at, vaddr, bytes, mem_len }
    }
}

/// A ROM with an unknown IPL3 and one ELF at `ELF_AT`.
fn elf_rom(wide: bool, entry: u32, segments: &[Segment]) -> Vec<u8> {
    let mut rom = vec![0; 0x4000];
    rom[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
    rom[0x3e] = b'P';
    let elf = &mut rom[ELF_AT..];
    let mut put = |at: usize, bytes: &[u8]| elf[at..at + bytes.len()].copy_from_slice(bytes);
    let sign_extended = |address: u32| i64::from(address as i32).to_be_bytes();
    put(0, &[0x7f, b'E', b'L', b'F', 1 + u8::from(wide), 2]);
    put(0x10, &[0, 2, 0, 8]);
    let count = (segments.len() as u16).to_be_bytes();
    let (table, stride) = if wide { (0x40, 0x38) } else { (0x34, 0x20) };
    if wide {
        put(0x18, &sign_extended(entry));
        put(0x20, &(table as u64).to_be_bytes());
        put(0x36, &(stride as u16).to_be_bytes());
        put(0x38, &count);
    } else {
        put(0x18, &entry.to_be_bytes());
        put(0x1c, &(table as u32).to_be_bytes());
        put(0x2a, &(stride as u16).to_be_bytes());
        put(0x2c, &count);
    }
    for (index, segment) in segments.iter().enumerate() {
        let at = table + index * stride;
        let file_len = segment.bytes.len() as u32;
        put(at, &PT_LOAD.to_be_bytes());
        if wide {
            put(at + 0x04, &segment.flags.to_be_bytes());
            put(at + 0x08, &u64::from(segment.file_at).to_be_bytes());
            put(at + 0x10, &sign_extended(segment.vaddr));
            put(at + 0x20, &u64::from(file_len).to_be_bytes());
            put(at + 0x28, &u64::from(segment.mem_len).to_be_bytes());
        } else {
            put(at + 0x04, &segment.file_at.to_be_bytes());
            put(at + 0x08, &segment.vaddr.to_be_bytes());
            put(at + 0x10, &file_len.to_be_bytes());
            put(at + 0x14, &segment.mem_len.to_be_bytes());
            put(at + 0x18, &segment.flags.to_be_bytes());
        }
        if (segment.file_at as usize) < 0x1000 {
            put(segment.file_at as usize, &segment.bytes);
        }
    }
    rom
}

/// Text whose entry is its third word, and a data segment.
fn segments() -> Vec<Segment> {
    vec![
        Segment::new(
            PF_X | 4,
            0x400,
            0x8000_0400,
            &[
                0xdead_beef,
                0xdead_beef,
                0x3c08_8000, // lui   $t0, 0x8000
                0x8d09_1000, // lw    $t1, 0x1000($t0)
                0x3c0a_a400, // lui   $t2, 0xa400
                0x8d4b_000c, // lw    $t3, 12($t2)
                0xad09_2000, // sw    $t1, 0x2000($t0)
                0xad0b_2004, // sw    $t3, 0x2004($t0)
                0xad1d_2008, // sw    $sp, 0x2008($t0)
                0x1000_ffff, // b     .
                0,
            ],
        ),
        Segment::new(6, 0x500, 0x8000_1000, &[0x1234_5678, 0]),
    ]
}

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
            BootBank { rom_start: 0x1d00, rom_end: 0x1d2c, va_start: 0x8000_0400 },
            BootBank { rom_start: 0x1e00, rom_end: 0x1e08, va_start: 0x8000_1000 },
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
    assert_eq!(with(|s| s[1].file_at = 0x4000), ElfBootError::SegmentOutsideRom(1));
    assert_eq!(with(|s| s[1].vaddr = 0x0000_1000), ElfBootError::SegmentOutsideRdram(1));
    assert_eq!(with(|s| s[1].mem_len = 0x80_0000), ElfBootError::SegmentOutsideRdram(1));
    assert_eq!(with(|s| s[1].mem_len = 4), ElfBootError::SegmentOutsideRdram(1));
    assert_eq!(with(|s| s[0].flags = 4), ElfBootError::EntryNotLoaded(ENTRY));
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
        PreparedRom::discover(&elf_rom(true, ENTRY, &compressed), DiscoverOptions::default()),
        Err(SessionError::Elf(ElfBootError::Compressed(0)))
    ));
}

#[test]
fn an_elf_rom_runs_from_its_entry_with_the_loaders_state() {
    crate::on_session_thread(|| {
        let mut segments = segments();
        // The bss tail, and low RDRAM where a retail IPL3 leaves its globals.
        segments[1].mem_len = 0x100;
        let rom = elf_rom(true, ENTRY, &segments);
        let prepared = PreparedRom::discover(&rom, DiscoverOptions::default()).unwrap();
        assert_eq!(prepared.tv_type(), TvType::Pal);
        prepared.install().start(StartOptions::default()).expect("start");
        let read = |offset| {
            fn64_abi::with_registered_physical_rdram_read(|rdram| {
                rdram.read_u32(fn64_runtime::RdramAddr::from_offset(offset))
            })
            .expect("the ABI owns guest RDRAM after start")
        };
        for offset in (0x300..0x400).step_by(4) {
            assert_eq!(read(offset), 0, "{offset:#x}");
        }
        for _ in 0..8 {
            if read(0x2008) == 0 {
                assert!(fn64_abi::run_one_step());
            }
        }
        assert_eq!(read(0x2000), 0x1234_5678);
        assert_eq!(read(0x2004), 0x0019_0000);
        assert_eq!(read(0x2008), 0x807f_fff0);
    });
}

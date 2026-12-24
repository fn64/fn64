//! Boots an ELF ROM through the public session API. It has its own test binary because a
//! process may publish only one ROM image, and the unit tests publish the synthetic kernel.

use fn64_runtime::TvType;
use fn64_session::{DiscoverOptions, PreparedRom, StartOptions};

#[path = "support/elf_rom.rs"]
mod elf_rom;
use elf_rom::{elf_rom, segments, ENTRY};

#[test]
fn an_elf_rom_runs_from_its_entry_with_the_loaders_state() {
    let mut segments = segments();
    // The bss tail, and low RDRAM where a retail IPL3 leaves its globals.
    segments[1].mem_len = 0x100;
    let rom = elf_rom(true, ENTRY, &segments);
    let prepared = PreparedRom::discover(&rom, DiscoverOptions::default()).unwrap();
    assert_eq!(prepared.tv_type(), TvType::Pal);
    prepared
        .install()
        .start(StartOptions::default())
        .expect("start");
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
}

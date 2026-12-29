//! A separate process because the ABI publishes one cartridge per process.

#[path = "support/compressed.rs"]
mod compressed;
#[path = "support/elf_rom.rs"]
mod elf_rom;

use compressed::{compressed_segments, COMPRESSED_ENTRY};
use fn64_session::{DiscoverOptions, PreparedRom, StartOptions};
use sha2::{Digest, Sha256};

#[test]
fn compressed_elf_runs_decoded_code_and_loads_data_without_changing_the_cartridge() {
    let rom = elf_rom::elf_rom(false, COMPRESSED_ENTRY, &compressed_segments());
    let prepared = PreparedRom::discover(&rom, DiscoverOptions::default()).unwrap();
    assert_eq!(prepared.sha256(), <[u8; 32]>::from(Sha256::digest(&rom)));
    prepared.install().start(StartOptions::default()).unwrap();
    assert_eq!(fn64_cpu_runtime::normalized_rom_image(), Some(&rom[..]));
    let read = |offset| {
        fn64_abi::with_registered_physical_rdram_read(|rdram| {
            rdram.read_u32(fn64_runtime::RdramAddr::from_offset(offset))
        })
        .unwrap()
    };
    assert_eq!(read(0x400), 0xaaaa_aaaa);
    assert_eq!(read(0x1010), 0x1234_5678);
    assert_eq!(read(0x1018), 0x0500_0000);
    assert_eq!(read(0x1080), 0);
    for _ in 0..8 {
        if read(0x2008) == 0 {
            assert!(fn64_abi::run_one_step());
        }
    }
    assert_eq!(read(0x2000), 0x1234_5678);
    assert_eq!(read(0x2004), 0x0019_0000);
    assert_eq!(read(0x2008), 0x807f_fff0);
}

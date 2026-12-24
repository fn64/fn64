//! The IPL3 handoff state derived from the cartridge header and CIC.

use crate::boot_clock;
use fn64_cpu_runtime::{
    BootCicIdentity, BootContext, BootCop0Context, BootRegion, BootTvStandard, Sha256Digest,
    BOOT_CONTEXT_SCHEMA_V1,
};
use fn64_runtime::TvType;
use sha2::{Digest, Sha256};

/// The television standard the cartridge destination code selects.
pub(crate) fn tv_type_of(rom: &[u8]) -> TvType {
    match TvType::from_destination_code(rom[0x3e]) {
        Ok(Some(tv_type)) => tv_type,
        Ok(None) => TvType::Ntsc,
        Err(error) => {
            eprintln!("warning: {error}. Using the corpus NTSC console");
            TvType::Ntsc
        }
    }
}

/// CP0 Count at game entry when no diagnostic replaces it. `rom` is normalized.
pub fn default_entry_count(rom: &[u8]) -> u32 {
    let header = rom[..4].try_into().expect("normalized ROM header");
    boot_clock::entry_count(fn64_runtime::Ipl3Build::identify(rom), header, None)
}

pub(crate) fn derive_cic_boot_context(
    rom: &[u8],
    entry_pc: u32,
    entry_count: Option<u32>,
    tv_type: TvType,
) -> BootContext {
    let rom_sha256: [u8; 32] = Sha256::digest(rom).into();
    let ipl3_sha256: [u8; 32] =
        Sha256::digest(&rom[fn64_runtime::IPL3_ROM_START..fn64_runtime::IPL3_ROM_END]).into();
    let build = fn64_runtime::Ipl3Build::identify(rom);
    let cic_seed: u64 = match build {
        fn64_runtime::Ipl3Build::Cic6103Or7103 => 0x78,
        fn64_runtime::Ipl3Build::Cic6105Or7105 => 0x91,
        fn64_runtime::Ipl3Build::Cic6106Or7106 => 0x85,
        fn64_runtime::Ipl3Build::Cic6101
        | fn64_runtime::Ipl3Build::Cic6102Or7101
        | fn64_runtime::Ipl3Build::Cic7102
        | fn64_runtime::Ipl3Build::Unrecognized => 0x3f,
    };
    let destination_code = rom[0x3e];
    let mut gprs = [0u64; 32];
    gprs[20] = tv_type as u64;
    gprs[22] = cic_seed;
    gprs[29] = 0xffff_ffff_a400_1ff0;
    let mut cp0 = [0u64; 32];
    cp0[1] = 31;
    cp0[12] = 0x3400_0000;
    cp0[15] = 0x0000_0b10;
    cp0[16] = 0x7006_e463;
    cp0[9] = u64::from(boot_clock::entry_count(
        build,
        rom[..4].try_into().expect("normalized ROM header"),
        entry_count,
    ));
    BootContext {
        schema: BOOT_CONTEXT_SCHEMA_V1.to_string(),
        producer: "cic-architectural-derived (non-black-box)".to_string(),
        normalized_rom_sha256: Sha256Digest::from_bytes(rom_sha256),
        cic: BootCicIdentity {
            ipl3_sha256: Sha256Digest::from_bytes(ipl3_sha256),
        },
        region: BootRegion {
            destination_code,
            tv_standard: match tv_type {
                TvType::Pal => BootTvStandard::Pal,
                TvType::Ntsc => BootTvStandard::Ntsc,
                TvType::Mpal => BootTvStandard::Mpal,
            },
        },
        entry_pc,
        gprs,
        hi: 0,
        lo: 0,
        cp0: BootCop0Context { registers: cp0 },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cartridge_tv_selection_sets_entry_region_and_s4() {
        let mut rom = [0; fn64_runtime::IPL3_ROM_END];
        for (code, standard, s4) in [
            (b'P', BootTvStandard::Pal, 0),
            (b'B', BootTvStandard::Mpal, 2),
            (b'E', BootTvStandard::Ntsc, 1),
            (b'A', BootTvStandard::Ntsc, 1),
            (0, BootTvStandard::Ntsc, 1),
        ] {
            rom[0x3e] = code;
            let tv_type = tv_type_of(&rom);
            let context = derive_cic_boot_context(&rom, 0x8000_0400, None, tv_type);
            assert_eq!(tv_type as u64, s4);
            assert_eq!(context.region.destination_code, code);
            assert_eq!(context.region.tv_standard, standard);
            assert_eq!(context.gprs[20], s4);
        }
    }

    #[test]
    fn the_default_entry_count_is_the_one_a_boot_uses() {
        let rom = [0; fn64_runtime::IPL3_ROM_END];
        let count = |diagnostic| {
            derive_cic_boot_context(&rom, 0x8000_0400, diagnostic, TvType::Ntsc)
                .cp0
                .registers[9]
        };
        assert_eq!(count(None), u64::from(default_entry_count(&rom)));
        assert_eq!(count(Some(7)), 7);
    }

    #[test]
    fn cartridge_tv_selection_preserves_ntsc_for_unclassified_headers() {
        for code in [b'7', 0xff] {
            let mut rom = [0; fn64_runtime::IPL3_ROM_END];
            rom[0x3e] = code;
            let tv_type = tv_type_of(&rom);
            let context = derive_cic_boot_context(&rom, 0x8000_0400, None, tv_type);
            assert_eq!(tv_type, TvType::Ntsc);
            assert_eq!(context.region.destination_code, code);
            assert_eq!(context.region.tv_standard, BootTvStandard::Ntsc);
            assert_eq!(context.gprs[20], 1);
        }
    }
}

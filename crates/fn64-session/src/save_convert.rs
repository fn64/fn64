//! Battery image layouts from the save interchange specification in
//! docs/CLI-RECOMP.md. A chip is always supplied by the caller. File size
//! cannot distinguish a four-port Pak dump from FlashRAM.
use fn64_runtime::SaveType;

pub const SRM_BYTES: usize = 0x48800;
const PAK_BYTES: usize = SaveType::ControllerPak.byte_len();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    Fn64Raw,
    RetroArchMupen64PlusNextSrm,
    Project64,
    Mupen64Plus,
    Ares,
    EverDrive,
    SummerCart64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot {
    chip: SaveType,
    offset: usize,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ConversionError {
    #[error("only a Controller Pak has a port (1 through 4)")]
    Port,
    #[error("expected {expected} bytes for this save layout, found {found}")]
    Size { expected: usize, found: usize },
    #[error("data beyond the selected EEPROM is not erased")]
    Padding,
}

impl Slot {
    pub fn new(chip: SaveType, port: Option<u8>) -> Result<Self, ConversionError> {
        let offset = match (chip, port) {
            (SaveType::ControllerPak, Some(n @ 1..=4)) => usize::from(n - 1) * PAK_BYTES,
            (_, None) => 0,
            _ => return Err(ConversionError::Port),
        };
        Ok(Self { chip, offset })
    }

    fn start(self) -> usize {
        match self.chip {
            SaveType::Eeprom4k | SaveType::Eeprom16k => 0,
            SaveType::ControllerPak => 0x800 + self.offset,
            SaveType::SramBanked => 0x20800,
            SaveType::FlashRam => 0x28800,
        }
    }
}

fn exact(found: usize, expected: usize) -> Result<(), ConversionError> {
    if found != expected {
        return Err(ConversionError::Size { expected, found });
    }
    Ok(())
}

fn blank_fill_byte(bytes: &[u8]) -> Option<u8> {
    if bytes.iter().all(|&b| b == 0x00) {
        Some(0x00)
    } else if bytes.iter().all(|&b| b == 0xff) {
        Some(0xff)
    } else {
        None
    }
}

impl Profile {
    /// Return non-blocking diagnostic warnings for an importable container.
    ///
    /// Detects RetroArch `.srm` files where a requested non-EEPROM cartridge
    /// slot (SRAM or FlashRAM) is completely blank (all `0x00` or all `0xFF`)
    /// while another cartridge slot (EEPROM, SRAM, or FlashRAM) contains
    /// non-blank data.
    pub fn import_warnings(self, slot: Slot, source: &[u8]) -> Vec<String> {
        if self != Self::RetroArchMupen64PlusNextSrm || source.len() < SRM_BYTES {
            return Vec::new();
        }
        let (selected_label, other_slots): (&str, [(&str, usize, usize); 2]) = match slot.chip {
            SaveType::SramBanked => (
                "SRAM (0x20800..0x28800)",
                [
                    ("EEPROM (0x00000..0x00800)", 0x00000, 0x00800),
                    ("FlashRAM (0x28800..0x48800)", 0x28800, 0x48800),
                ],
            ),
            SaveType::FlashRam => (
                "FlashRAM (0x28800..0x48800)",
                [
                    ("EEPROM (0x00000..0x00800)", 0x00000, 0x00800),
                    ("SRAM (0x20800..0x28800)", 0x20800, 0x28800),
                ],
            ),
            _ => return Vec::new(),
        };
        let start = slot.start();
        let Some(fill) = blank_fill_byte(&source[start..start + slot.chip.byte_len()]) else {
            return Vec::new();
        };
        let populated: Vec<&str> = other_slots
            .into_iter()
            .filter_map(|(label, begin, end)| {
                blank_fill_byte(&source[begin..end]).is_none().then_some(label)
            })
            .collect();
        if populated.is_empty() {
            return Vec::new();
        }
        vec![format!(
            "RetroArch .srm {selected_label} slot is blank (all 0x{fill:02x}), but non-blank data was found in {}; this .srm file may be mispacked",
            populated.join(", ")
        )]
    }
    fn separate_swapped(self) -> bool {
        matches!(self, Self::Project64 | Self::Mupen64Plus)
    }

    fn reorder(self, chip: SaveType, bytes: &mut [u8]) {
        if matches!(chip, SaveType::SramBanked | SaveType::FlashRam)
            && (self.separate_swapped() || self == Self::RetroArchMupen64PlusNextSrm)
        {
            bytes.chunks_exact_mut(4).for_each(<[u8]>::reverse);
        }
    }

    fn combined_offset(self, slot: Slot, len: usize) -> Result<Option<usize>, ConversionError> {
        if self == Self::RetroArchMupen64PlusNextSrm {
            if len < SRM_BYTES {
                return Err(ConversionError::Size {
                    expected: SRM_BYTES,
                    found: len,
                });
            }
            return Ok(Some(slot.start()));
        }
        if self.separate_swapped() && slot.chip == SaveType::ControllerPak && len == 4 * PAK_BYTES {
            return Ok(Some(slot.offset));
        }
        Ok(None)
    }

    /// Extract one hardware image. Short EEPROMs require a specific emulator
    /// profile. The unused part of the combined EEPROM slot is opaque on export.
    pub fn import(self, slot: Slot, source: &[u8]) -> Result<Vec<u8>, ConversionError> {
        let len = slot.chip.byte_len();
        let bytes = if let Some(at) = self.combined_offset(slot, source.len())? {
            if slot.chip == SaveType::Eeprom4k && source[len..0x800].iter().any(|&b| b != 0xff) {
                return Err(ConversionError::Padding);
            }
            &source[at..at + len]
        } else if self.separate_swapped()
            && matches!(slot.chip, SaveType::Eeprom4k | SaveType::Eeprom16k)
            && (1..=2048).contains(&source.len())
        {
            if source.len() > len && source[len..].iter().any(|&b| b != 0xff) {
                return Err(ConversionError::Padding);
            }
            let mut bytes = source[..source.len().min(len)].to_vec();
            bytes.resize(len, 0xff);
            return Ok(bytes);
        } else {
            exact(source.len(), len)?;
            source
        };
        let mut raw = bytes.to_vec();
        self.reorder(slot.chip, &mut raw);
        Ok(raw)
    }

    /// Replace only the selected slot of an existing container. A new Pak
    /// dump is single-port unless a four-port image is supplied for merging.
    pub fn export(
        self,
        slot: Slot,
        raw: &[u8],
        existing: Option<&[u8]>,
    ) -> Result<Vec<u8>, ConversionError> {
        exact(raw.len(), slot.chip.byte_len())?;
        let mut bytes = raw.to_vec();
        self.reorder(slot.chip, &mut bytes);
        let len = existing.map_or(SRM_BYTES, <[u8]>::len);
        if let Some(at) = self.combined_offset(slot, len)? {
            let mut out = existing.map_or_else(|| vec![0xff; SRM_BYTES], <[u8]>::to_vec);
            out[at..at + bytes.len()].copy_from_slice(&bytes);
            return Ok(out);
        }
        if let Some(old) = existing {
            self.import(slot, old)?;
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_runtime::{pfs::PfsKey, ControllerPak as Pak};
    use Profile::*;
    use SaveType::*;

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 37 + i / 256) as u8).collect()
    }

    #[test]
    fn all_profiles_and_slots_preserve_synthetic_notes_and_word_order() {
        let mut pak = Pak::new();
        let key = PfsKey {
            company_code: 7,
            game_code: 42,
            game_name: [5; 16],
            ext_name: [6; 4],
        };
        let note = pak.allocate(key, 256).unwrap();
        pak.write(note, 0, &pattern(256)).unwrap();
        for profile in [
            Fn64Raw,
            RetroArchMupen64PlusNextSrm,
            Project64,
            Mupen64Plus,
            Ares,
            EverDrive,
            SummerCart64,
        ] {
            for (chip, at) in [
                (Eeprom4k, 0),
                (Eeprom16k, 0),
                (SramBanked, 0x20800),
                (FlashRam, 0x28800),
                (ControllerPak, 0x18800),
            ] {
                let slot = Slot::new(chip, (chip == ControllerPak).then_some(4)).unwrap();
                let raw = if chip == ControllerPak {
                    pak.raw_image().to_vec()
                } else {
                    pattern(chip.byte_len())
                };
                let foreign = profile.export(slot, &raw, None).unwrap();
                let start = if profile == RetroArchMupen64PlusNextSrm {
                    at
                } else {
                    0
                };
                if matches!(chip, SramBanked | FlashRam)
                    && matches!(
                        profile,
                        Project64 | Mupen64Plus | RetroArchMupen64PlusNextSrm
                    )
                {
                    assert_eq!(
                        &foreign[start..start + 8],
                        &[111, 74, 37, 0, 3, 222, 185, 148]
                    );
                } else {
                    assert_eq!(&foreign[start..start + raw.len()], raw);
                }
                let imported = profile.import(slot, &foreign).unwrap();
                assert_eq!(imported, raw);
                assert_eq!(
                    profile.export(slot, &imported, Some(&foreign)).unwrap(),
                    foreign
                );
            }
        }
    }

    #[test]
    fn merged_slots_leave_all_other_bytes_intact() {
        for (profile, n, base) in [
            (RetroArchMupen64PlusNextSrm, SRM_BYTES + 777, 2048),
            (Project64, 4 * PAK_BYTES, 0),
            (Mupen64Plus, 4 * PAK_BYTES, 0),
        ] {
            let old = pattern(n);
            for port in 1..=4 {
                let slot = Slot::new(ControllerPak, Some(port)).unwrap();
                let at = base + usize::from(port - 1) * PAK_BYTES;
                let mut expected = old.clone();
                expected[at..at + PAK_BYTES].fill(port);
                let merged = profile
                    .export(slot, &vec![port; PAK_BYTES], Some(&old))
                    .unwrap();
                assert_eq!(merged, expected);
                assert_eq!(
                    profile.import(slot, &merged).unwrap(),
                    vec![port; PAK_BYTES]
                );
            }
        }
        let old = pattern(SRM_BYTES + 47);
        let slot = Slot::new(Eeprom4k, None).unwrap();
        let merged = RetroArchMupen64PlusNextSrm
            .export(slot, &[9; 512], Some(&old))
            .unwrap();
        assert_eq!(&merged[512..], &old[512..]);
        assert_eq!(
            RetroArchMupen64PlusNextSrm.import(slot, &merged),
            Err(ConversionError::Padding)
        );
    }

    #[test]
    fn strict_sizes_and_padding() {
        let slot = Slot::new(Eeprom4k, None).unwrap();
        for profile in [Project64, Mupen64Plus] {
            assert!(profile.import(slot, &[]).is_err());
            assert_eq!(profile.import(slot, &[3; 31]).unwrap()[31..], [0xff; 481]);
            assert_eq!(profile.import(slot, &[0xff; 2048]).unwrap(), [0xff; 512]);
            assert_eq!(
                profile.import(slot, &[0; 2048]),
                Err(ConversionError::Padding)
            );
        }
        assert!(Fn64Raw.import(slot, &[1; 511]).is_err());
        assert!(RetroArchMupen64PlusNextSrm
            .export(slot, &[1; 512], Some(&[0; 32]))
            .is_err());
        assert!(Slot::new(ControllerPak, Some(0)).is_err());
        assert!(Slot::new(ControllerPak, Some(5)).is_err());
        assert!(Slot::new(FlashRam, Some(1)).is_err());
    }

    #[test]
    fn retroarch_srm_mispacked_slot_warnings() {
        let sram_slot = Slot::new(SramBanked, None).unwrap();
        let flash_slot = Slot::new(FlashRam, None).unwrap();
        let eep_slot = Slot::new(Eeprom16k, None).unwrap();

        // 1. Mispacked .srm: SRAM slot all-0x00 while EEPROM (0x00000..0x00800) has data.
        let mut mispacked_zero = vec![0x00; SRM_BYTES];
        mispacked_zero[0x00000..0x00010].copy_from_slice(&[1, 2, 3, 4].repeat(4));
        let warnings = RetroArchMupen64PlusNextSrm.import_warnings(sram_slot, &mispacked_zero);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("SRAM (0x20800..0x28800)"));
        assert!(warnings[0].contains("all 0x00"));
        assert!(warnings[0].contains("EEPROM (0x00000..0x00800)"));

        // 2. Mispacked .srm: FlashRAM slot all-0xFF while EEPROM and SRAM have data.
        let mut mispacked_ff = vec![0xff; SRM_BYTES];
        mispacked_ff[0x00000] = 0x42;
        mispacked_ff[0x20800] = 0x99;
        let warnings = RetroArchMupen64PlusNextSrm.import_warnings(flash_slot, &mispacked_ff);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("FlashRAM (0x28800..0x48800)"));
        assert!(warnings[0].contains("all 0xff"));
        assert!(warnings[0].contains("EEPROM (0x00000..0x00800)"));
        assert!(warnings[0].contains("SRAM (0x20800..0x28800)"));

        // 3. Normal populated .srm: selected SRAM slot has non-blank data -> zero warnings.
        let mut normal = vec![0xff; SRM_BYTES];
        normal[0x00000] = 0x42;
        normal[0x20800..0x20804].copy_from_slice(&[0x12, 0x34, 0x56, 0x78]);
        assert!(RetroArchMupen64PlusNextSrm
            .import_warnings(sram_slot, &normal)
            .is_empty());

        // 4. Empty .srm with formatted Controller Pak headers only -> zero warnings.
        let mut empty_with_paks = vec![0xff; SRM_BYTES];
        empty_with_paks[0x00800..0x00810].copy_from_slice(&[0x81, 0x01, 0x02, 0x03].repeat(4));
        assert!(RetroArchMupen64PlusNextSrm
            .import_warnings(sram_slot, &empty_with_paks)
            .is_empty());
        assert!(RetroArchMupen64PlusNextSrm
            .import_warnings(flash_slot, &empty_with_paks)
            .is_empty());

        // 5. EEPROM slot and non-SRM profiles emit zero warnings.
        assert!(RetroArchMupen64PlusNextSrm
            .import_warnings(eep_slot, &mispacked_ff)
            .is_empty());
        assert!(Fn64Raw
            .import_warnings(sram_slot, &mispacked_zero)
            .is_empty());
    }
}

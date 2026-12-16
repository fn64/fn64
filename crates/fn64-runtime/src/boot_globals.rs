//! Typed IPL-owned globals present before the ROM header entry runs.
//!
//! Provenance: the public libultra Functions Reference, “N64 Global Variables,”
//! defines the numeric `osTvType`, `osRomType`, and `osResetType` values. The
//! public `os_system.h` header reference identifies `osRomBase` as the
//! game-image ROM base. The public N64 memory map places cartridge domain 1
//! address 2 at physical `0x1000_0000`; the MIPS KSEG1 mapping therefore gives
//! its canonical unmapped alias `0xb000_0000`. The same “N64 Global Variables”
//! reference defines `osMemSize` as the installed RDRAM size in bytes, which
//! the public N64 memory map places at `0x8000_0318`; fn64 always populates
//! [`DEFAULT_RDRAM_SIZE`](crate::rdram::DEFAULT_RDRAM_SIZE) (an Expansion Pak
//! system), so IPL reports that size.
//!
//! The words below that depend on the IPL3 build are measured observations of
//! the cartridge IPL3 code (`docs/CLEAN-ROOM.md`, measured ROM observations),
//! read from the unencrypted stage of measured IPL3 builds in the permitted local
//! corpus and recorded in `docs/DESIGN.md` (boot harness allocation seam).

use crate::rdram::DEFAULT_RDRAM_SIZE;
use crate::{RdramAddr, RdramViewMut, TvType};

pub const OS_TV_TYPE_ADDR: RdramAddr = RdramAddr::from_offset(0x300);
pub const OS_ROM_TYPE_ADDR: RdramAddr = RdramAddr::from_offset(0x304);
pub const OS_ROM_BASE_ADDR: RdramAddr = RdramAddr::from_offset(0x308);
pub const OS_RESET_TYPE_ADDR: RdramAddr = RdramAddr::from_offset(0x30c);
pub const OS_CIC_ID_ADDR: RdramAddr = RdramAddr::from_offset(0x310);
pub const OS_MEM_SIZE_ADDR: RdramAddr = RdramAddr::from_offset(0x318);
/// RDRAM size word the CIC-6105 IPL3 stores before copying it to `osMemSize`.
pub const CIC_6105_MEM_SIZE_ADDR: RdramAddr = RdramAddr::from_offset(0x3f0);
pub const CART_ROM_KSEG1_BASE: u32 = 0xb000_0000;
const IPL_BOOT_GLOBAL_STORAGE_END: usize = 0x3f4;

/// ROM byte range holding the IPL3 image that [`Ipl3Build::identify`] digests.
pub const IPL3_ROM_START: usize = 0x40;
pub const IPL3_ROM_END: usize = 0x1000;
// Digests of ROM [0x40, 0x1000); provenance in fn64-discover-core `banks`.
const IPL3_SHA256_CIC_6101: [u8; 32] =
    hex32("b99f06c4802c2377e31e388435955ef3e99c618a6d55d24699d828eb1075f1eb");
const IPL3_SHA256_CIC_6102_7101: [u8; 32] =
    hex32("61e88238552c356c23d19409fe5570ee6910419586bc6fc740f638f761adc46e");
const IPL3_SHA256_CIC_6103_7103: [u8; 32] =
    hex32("bf3620d30817007091ebe9bddd1b88c23b8a0052170b3309cde5b6b4238e45e7");
const IPL3_SHA256_CIC_6105_7105: [u8; 32] =
    hex32("04b7bc6717a9f0eb724cf927e74ad3876c381cbb280d841736fc5e55580b756b");
const IPL3_SHA256_CIC_6106_7106: [u8; 32] =
    hex32("36adc40148af56f0d78cd505eb6a90117d1fd6f11c6309e52ed36bc4c6ba340e");
const IPL3_SHA256_CIC_7102: [u8; 32] =
    hex32("16e062ba8f190c7a712a6bdb34620207299d9be676174cd81d764403df661ad0");

const fn hex32(text: &str) -> [u8; 32] {
    const fn nibble(c: u8) -> u8 {
        match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'f' => c - b'a' + 10,
            _ => panic!("IPL3 digest must be lowercase hexadecimal"),
        }
    }
    let bytes = text.as_bytes();
    assert!(bytes.len() == 64, "IPL3 digest must be 64 hex digits");
    let mut out = [0u8; 32];
    let mut i = 0;
    while i < 32 {
        out[i] = (nibble(bytes[2 * i]) << 4) | nibble(bytes[2 * i + 1]);
        i += 1;
    }
    out
}

/// IPL-selected reset cause stored in the public `osResetType` global.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum IplResetType {
    Cold = 0,
    Nmi = 1,
}

/// IPL3 build carried in ROM `[0x40, 0x1000)`, which decides the
/// CIC-specific words IPL3 leaves in low RDRAM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ipl3Build {
    Cic6102Or7101,
    Cic6103Or7103,
    Cic6105Or7105,
    /// Its second stage is encrypted in ROM, so its stores are unmeasured.
    Cic6106Or7106,
    /// Absent from the measured corpus.
    Cic7102,
    /// Distinct NTSC IPL3. Its low-memory stores remain unmeasured.
    Cic6101,
    /// Missing, truncated, or an IPL3 image with no measured digest.
    Unrecognized,
}

impl Ipl3Build {
    /// Every build with a measured digest.
    pub const RECOGNIZED: [Self; 6] = [
        Self::Cic6102Or7101,
        Self::Cic6103Or7103,
        Self::Cic6105Or7105,
        Self::Cic6106Or7106,
        Self::Cic7102,
        Self::Cic6101,
    ];

    pub fn identify(rom: &[u8]) -> Self {
        use sha2::Digest as _;
        let Some(ipl3) = rom.get(IPL3_ROM_START..IPL3_ROM_END) else {
            return Self::Unrecognized;
        };
        let digest: [u8; 32] = sha2::Sha256::digest(ipl3).into();
        Self::RECOGNIZED
            .into_iter()
            .find(|build| build.sha256() == Some(digest))
            .unwrap_or(Self::Unrecognized)
    }

    /// SHA-256 of ROM `[0x40, 0x1000)` that identifies this build; the
    /// workspace's only IPL3 digest table.
    pub const fn sha256(self) -> Option<[u8; 32]> {
        match self {
            Self::Cic6102Or7101 => Some(IPL3_SHA256_CIC_6102_7101),
            Self::Cic6103Or7103 => Some(IPL3_SHA256_CIC_6103_7103),
            Self::Cic6105Or7105 => Some(IPL3_SHA256_CIC_6105_7105),
            Self::Cic6106Or7106 => Some(IPL3_SHA256_CIC_6106_7106),
            Self::Cic6101 => Some(IPL3_SHA256_CIC_6101),
            Self::Cic7102 => Some(IPL3_SHA256_CIC_7102),
            Self::Unrecognized => None,
        }
    }

    /// `osCicId` as this IPL3 build stores it; the 6102/7101 build never
    /// writes the word, so it keeps its cold zero fill.
    pub const fn os_cic_id(self) -> CicIdStore {
        match self {
            Self::Cic6103Or7103 => CicIdStore::Writes(6103),
            Self::Cic6105Or7105 => CicIdStore::Writes(6105),
            Self::Cic6102Or7101 => CicIdStore::NotWritten,
            Self::Cic6106Or7106 | Self::Cic7102 | Self::Cic6101 | Self::Unrecognized => {
                CicIdStore::Unmeasured
            }
        }
    }

    /// Whether this IPL3 build stores the RDRAM size at
    /// [`CIC_6105_MEM_SIZE_ADDR`] as well as at `osMemSize`.
    pub const fn stores_mem_size_at_0x3f0(self) -> bool {
        matches!(self, Self::Cic6105Or7105)
    }
}

/// What an IPL3 build stores at [`OS_CIC_ID_ADDR`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CicIdStore {
    Writes(u32),
    /// Measured: this build's IPL3 never stores `osCicId`.
    NotWritten,
    /// No measurement exists, so fn64 cannot know what hardware leaves there.
    Unmeasured,
}

/// Complete typed value set for the IPL-owned globals read during early boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IplBootGlobals {
    pub tv_type: TvType,
    pub reset_type: IplResetType,
    pub ipl3: Ipl3Build,
}

impl IplBootGlobals {
    pub const fn cold(tv_type: TvType, ipl3: Ipl3Build) -> Self {
        Self {
            tv_type,
            reset_type: IplResetType::Cold,
            ipl3,
        }
    }

    /// Exact address/value authority installed by [`Self::install`].
    pub fn words(self) -> Vec<(RdramAddr, u32)> {
        const OS_ROM_TYPE_CARTRIDGE: u32 = 0;
        let mem_size = DEFAULT_RDRAM_SIZE as u32;
        let mut words = vec![
            (OS_TV_TYPE_ADDR, self.tv_type as u32),
            (OS_ROM_TYPE_ADDR, OS_ROM_TYPE_CARTRIDGE),
            (OS_ROM_BASE_ADDR, CART_ROM_KSEG1_BASE),
            (OS_RESET_TYPE_ADDR, self.reset_type as u32),
            (OS_MEM_SIZE_ADDR, mem_size),
        ];
        if let CicIdStore::Writes(cic_id) = self.ipl3.os_cic_id() {
            words.push((OS_CIC_ID_ADDR, cic_id));
        }
        if self.ipl3.stores_mem_size_at_0x3f0() {
            words.push((CIC_6105_MEM_SIZE_ADDR, mem_size));
        }
        words
    }

    /// The diagnostic every installer of these words must print when the
    /// IPL3 build's CIC-specific stores are unmeasured.
    pub fn unmeasured_store_warning(self) -> Option<String> {
        (self.ipl3.os_cic_id() == CicIdStore::Unmeasured).then(|| {
            format!(
                "fn64: IPL3 build {:?} has no measured boot-global stores; osCicId (0x310) and \
                 the CIC-6105 RDRAM-size word (0x3f0) are left unwritten. A title that reads \
                 them may diverge from hardware (fn64/fn64#278).",
                self.ipl3
            )
        })
    }

    pub fn install(self, storage: &mut [u8]) {
        assert!(
            storage.len() >= IPL_BOOT_GLOBAL_STORAGE_END,
            "IplBootGlobals::install requires RDRAM storage through 0x{IPL_BOOT_GLOBAL_STORAGE_END:x}, got 0x{:x} bytes",
            storage.len()
        );
        if let Some(warning) = self.unmeasured_store_warning() {
            eprintln!("{warning}");
        }
        let mut view = RdramViewMut::from_storage(storage);
        for (address, value) in self.words() {
            view.write_u32(address, value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RdramView;

    const ALL_BUILDS: [Ipl3Build; 7] = [
        Ipl3Build::Cic6102Or7101,
        Ipl3Build::Cic6103Or7103,
        Ipl3Build::Cic6105Or7105,
        Ipl3Build::Cic6106Or7106,
        Ipl3Build::Cic7102,
        Ipl3Build::Cic6101,
        Ipl3Build::Unrecognized,
    ];

    #[test]
    fn installs_exact_public_ipl_global_values() {
        for ipl3 in ALL_BUILDS {
            for (tv_type, expected_tv) in [(TvType::Pal, 0), (TvType::Ntsc, 1), (TvType::Mpal, 2)] {
                for (reset_type, expected_reset) in
                    [(IplResetType::Cold, 0), (IplResetType::Nmi, 1)]
                {
                    let mut storage = [0xa5; IPL_BOOT_GLOBAL_STORAGE_END];
                    IplBootGlobals {
                        tv_type,
                        reset_type,
                        ipl3,
                    }
                    .install(&mut storage);
                    let view = RdramView::from_storage(&storage);
                    assert_eq!(view.read_u32(OS_TV_TYPE_ADDR), expected_tv);
                    assert_eq!(view.read_u32(OS_ROM_TYPE_ADDR), 0);
                    assert_eq!(view.read_u32(OS_ROM_BASE_ADDR), CART_ROM_KSEG1_BASE);
                    assert_eq!(view.read_u32(OS_RESET_TYPE_ADDR), expected_reset);
                    assert_eq!(view.read_u32(OS_MEM_SIZE_ADDR), 0x0080_0000);
                    let cic_id = match ipl3.os_cic_id() {
                        CicIdStore::Writes(cic_id) => Some(cic_id),
                        CicIdStore::NotWritten | CicIdStore::Unmeasured => None,
                    };
                    let cic_written = cic_id.is_some();
                    if let Some(cic_id) = cic_id {
                        assert_eq!(view.read_u32(OS_CIC_ID_ADDR), cic_id);
                    }
                    let size_mirror = ipl3.stores_mem_size_at_0x3f0();
                    if size_mirror {
                        assert_eq!(view.read_u32(CIC_6105_MEM_SIZE_ADDR), 0x0080_0000);
                    }
                    for (index, &byte) in storage.iter().enumerate() {
                        let written = (0x300..0x310).contains(&index)
                            || (cic_written && (0x310..0x314).contains(&index))
                            || (0x318..0x31c).contains(&index)
                            || (size_mirror && (0x3f0..0x3f4).contains(&index));
                        if !written {
                            assert_eq!(byte, 0xa5, "{ipl3:?}: unexpected mutation at {index:#x}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn cic_id_matches_the_measured_ipl3_stores() {
        assert_eq!(Ipl3Build::Cic6102Or7101.os_cic_id(), CicIdStore::NotWritten);
        assert_eq!(Ipl3Build::Cic6103Or7103.os_cic_id(), CicIdStore::Writes(6103));
        assert_eq!(Ipl3Build::Cic6105Or7105.os_cic_id(), CicIdStore::Writes(6105));
        for unmeasured in [
            Ipl3Build::Cic6106Or7106,
            Ipl3Build::Cic7102,
            Ipl3Build::Cic6101,
            Ipl3Build::Unrecognized,
        ] {
            assert_eq!(unmeasured.os_cic_id(), CicIdStore::Unmeasured);
        }
        assert!(Ipl3Build::Cic6105Or7105.stores_mem_size_at_0x3f0());
        assert!(!Ipl3Build::Cic6103Or7103.stores_mem_size_at_0x3f0());
    }

    #[test]
    fn identify_rejects_short_and_unknown_ipl3_images() {
        assert_eq!(Ipl3Build::identify(&[]), Ipl3Build::Unrecognized);
        assert_eq!(Ipl3Build::identify(&[0; 0xfff]), Ipl3Build::Unrecognized);
        assert_eq!(Ipl3Build::identify(&[0; 0x1000]), Ipl3Build::Unrecognized);
    }

    #[test]
    fn recognized_builds_have_distinct_digests_and_unrecognized_has_none() {
        assert_eq!(Ipl3Build::Unrecognized.sha256(), None);
        let digests: Vec<[u8; 32]> = Ipl3Build::RECOGNIZED
            .iter()
            .map(|build| build.sha256().expect("recognized build has a digest"))
            .collect();
        for (i, digest) in digests.iter().enumerate() {
            assert!(!digests[i + 1..].contains(digest), "duplicate IPL3 digest");
        }
        assert_eq!(
            ALL_BUILDS.iter().filter(|build| build.sha256().is_some()).count(),
            Ipl3Build::RECOGNIZED.len()
        );
    }

    #[test]
    fn digest_constants_decode_their_hex_text() {
        assert_eq!(IPL3_SHA256_CIC_6105_7105[0], 0x04);
        assert_eq!(IPL3_SHA256_CIC_6105_7105[31], 0x6b);
        assert_eq!(IPL3_SHA256_CIC_6102_7101[..4], [0x61, 0xe8, 0x82, 0x38]);
    }

    #[test]
    fn short_storage_rejection_is_atomic() {
        let mut storage = [0xa5; IPL_BOOT_GLOBAL_STORAGE_END - 1];
        let before = storage;
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            IplBootGlobals::cold(TvType::Ntsc, Ipl3Build::Unrecognized).install(&mut storage);
        }));
        assert!(panic.is_err());
        assert_eq!(storage, before);
    }
}

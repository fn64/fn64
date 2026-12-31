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
/// `osVersion` word where IPL3 stores PIF hand-off `s7` (left zero by fn64;
/// `docs/DESIGN.md`, boot harness allocation seam).
pub const OS_VERSION_ADDR: RdramAddr = RdramAddr::from_offset(0x314);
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
    /// Its encrypted second stage stores 6104 as osCicId.
    Cic6106Or7106,
    /// Measured PAL IPL3 (`6604c219c283`): stage 2 (`rom[0x4c0..0x750]`)
    /// ignores `header[0x08]` and hardcodes `0x8000_0480` for both PI DMA and
    /// `jr`, leaves `osCicId` unwritten, and zero-fills both SP banks.
    Cic7102,
    /// Distinct NTSC IPL3. Its low-memory stores remain unmeasured.
    Cic6101,
    /// Flat loader with an optional transfer length at header offset 0x10.
    FlatHeader,
    /// Header-entry boot with an alternate checksum loop.
    Alternate6102,
    /// Same relocation and handoff as 6103, with two comparison branches removed.
    Alternate6103,
    /// Two register allocations of the same fixed-address PI copy stub.
    PiStub,
    PiStubAlt,
    /// Missing, truncated, or an IPL3 image with no measured digest.
    Unrecognized,
}

impl Ipl3Build {
    /// Hardcoded KSEG0 load and jump address in the measured CIC-7102 stage-2
    /// (`rom[0x4c8..0x4d4]` PI DMA and `rom[0x740..0x748]` `jr`, ignoring
    /// `header[0x08]`).
    pub const CIC_7102_BOOT_ENTRY: u32 = 0x8000_0480;

    /// Every build with a measured digest.
    pub const RECOGNIZED: [Self; 11] = [
        Self::Cic6102Or7101,
        Self::Cic6103Or7103,
        Self::Cic6105Or7105,
        Self::Cic6106Or7106,
        Self::Cic7102,
        Self::Cic6101,
        Self::FlatHeader,
        Self::Alternate6102,
        Self::Alternate6103,
        Self::PiStub,
        Self::PiStubAlt,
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
            Self::FlatHeader => Some(hex32(
                "f716a90b1d36ec4253d096790791256d3543455e54473a755ff8c3d1199b15d5",
            )),
            Self::Alternate6102 => Some(hex32(
                "0527b1fe88c2328e96fe4403d954ffb0c167c1e3e95eb8a84b5edde77186b78b",
            )),
            Self::Alternate6103 => Some(hex32(
                "c7a854ac2e99da2c6141c8c5a57ae03af2b2edf07cf709a25f4dc69d81f9580d",
            )),
            Self::PiStub => Some(hex32(
                "659065e4cebc127e0828e645f60dea956922acb58273544cec770891721a702a",
            )),
            Self::PiStubAlt => Some(hex32(
                "d0cca473fb75b613d4b13f61c9d582007be7e316bdbeefef9ec96f7ac9441999",
            )),
            Self::Unrecognized => None,
        }
    }

    /// Effective KSEG0/KSEG1 virtual address where this IPL3 build places the
    /// boot copy and jumps on exit.
    ///
    /// - Both PI stubs jump to their fixed DMA destination at `0x8000_0400`.
    /// - `Cic7102`: ignores `header_entry` and hardcodes `0x8000_0480`.
    /// - `Cic6103Or7103`: subtracts `0x10_0000` (wrapping).
    /// - `Cic6106Or7106`: subtracts `0x20_0000` (wrapping).
    /// - All other builds: `header_entry` unchanged.
    pub const fn effective_boot_entry(self, header_entry: u32) -> u32 {
        match self {
            Self::PiStub | Self::PiStubAlt => 0x8000_0400,
            Self::Cic7102 => Self::CIC_7102_BOOT_ENTRY,
            Self::Cic6103Or7103 | Self::Alternate6103 => header_entry.wrapping_sub(0x10_0000),
            Self::Cic6106Or7106 => header_entry.wrapping_sub(0x20_0000),
            Self::FlatHeader
            | Self::Alternate6102
            | Self::Cic6101
            | Self::Cic6102Or7101
            | Self::Cic6105Or7105
            | Self::Unrecognized => header_entry,
        }
    }

    /// Checked variant of [`Self::effective_boot_entry`] that returns `None` if
    /// subtracting the CIC-6103/6106 relocation delta underflows `u32`.
    pub const fn checked_effective_boot_entry(self, header_entry: u32) -> Option<u32> {
        match self {
            Self::PiStub | Self::PiStubAlt => Some(0x8000_0400),
            Self::Cic7102 => Some(Self::CIC_7102_BOOT_ENTRY),
            Self::Cic6103Or7103 | Self::Alternate6103 => header_entry.checked_sub(0x10_0000),
            Self::Cic6106Or7106 => header_entry.checked_sub(0x20_0000),
            Self::FlatHeader
            | Self::Alternate6102
            | Self::Cic6101
            | Self::Cic6102Or7101
            | Self::Cic6105Or7105
            | Self::Unrecognized => Some(header_entry),
        }
    }

    /// `osCicId` as this IPL3 build stores it; the 6102/7101 and 7102 builds
    /// never write the word, so it keeps its cold zero fill.
    pub const fn os_cic_id(self) -> CicIdStore {
        match self {
            Self::Cic6103Or7103 | Self::Alternate6103 => CicIdStore::Writes(6103),
            Self::Cic6105Or7105 => CicIdStore::Writes(6105),
            Self::FlatHeader
            | Self::Alternate6102
            | Self::PiStub
            | Self::PiStubAlt
            | Self::Cic6102Or7101
            | Self::Cic7102 => CicIdStore::NotWritten,
            Self::Cic6106Or7106 => CicIdStore::Writes(CIC_6106_STAGE2_OS_CIC_ID),
            Self::Cic6101 | Self::Unrecognized => CicIdStore::Unmeasured,
        }
    }

    /// Whether this IPL3 build stores the RDRAM size at
    /// [`CIC_6105_MEM_SIZE_ADDR`] as well as at `osMemSize`.
    pub const fn stores_mem_size_at_0x3f0(self) -> bool {
        matches!(self, Self::Cic6105Or7105)
    }

    /// The second stage this build's IPL3 copies from SP DMEM to low RDRAM
    /// and jumps to, read from each build's own copy loop
    /// (`docs/HARDWARE-AMBIGUITY.md#14-low-rdram-left-by-ipl3`).
    pub const fn stage2(self) -> Option<Ipl3Stage2> {
        let (rom_start, rom_end, ram_offset, key) = match self {
            Self::Cic6101 => (0x4b4, 0x778, 0, None),
            Self::Alternate6102 | Self::Cic6102Or7101 => (0x4c0, 0x774, 0, None),
            Self::Cic6103Or7103 | Self::Alternate6103 => (0x4c0, 0x768, 0, None),
            Self::Cic6105Or7105 => (0x554, 0x888, 4, None),
            Self::Cic6106Or7106 => (0x4f0, 0x7ac, 0, Some(CIC_6106_SEED)),
            Self::Cic7102 => (0x4c0, 0x750, 0, None),
            Self::FlatHeader | Self::PiStub | Self::PiStubAlt | Self::Unrecognized => return None,
        };
        Some(Ipl3Stage2 {
            rom_start,
            rom_end,
            ram_offset,
            key,
        })
    }
}

impl Ipl3Build {
    /// What this build's stage 2 leaves in SP DMEM and IMEM before it jumps
    /// to the game, read from its own fill loops. `None` for 6105/7105, whose
    /// exit loop `fn64-abi` models with its RSP handoff, and for unmeasured
    /// builds.
    pub const fn sp_exit(self) -> Option<Ipl3SpExit> {
        match self {
            Self::Alternate6102 | Self::Cic6101 | Self::Cic6102Or7101 | Self::Cic7102 => {
                Some(Ipl3SpExit {
                    fill: 0,
                    imem_word0: None,
                })
            }
            Self::Cic6103Or7103 | Self::Alternate6103 => Some(Ipl3SpExit {
                fill: u32::MAX,
                imem_word0: Some(6103),
            }),
            Self::Cic6106Or7106 => Some(Ipl3SpExit {
                fill: u32::MAX,
                imem_word0: Some(CIC_6106_STAGE2_OS_CIC_ID),
            }),
            Self::FlatHeader
            | Self::PiStub
            | Self::PiStubAlt
            | Self::Cic6105Or7105
            | Self::Unrecognized => None,
        }
    }

    /// `PI_DRAM_ADDR` and `PI_CART_ADDR` as this build's stage 2 leaves them
    /// before jumping to `effective_entry`, read from the build's 1 MiB PI DMA
    /// (`rom[0x4c0..0x510]`) and final ROM entry fetch (`rom[0x764..0x768]`:
    /// `lw $t1, 8($t3)` from `0xB000_0008`, which advances `PI_CART_ADDR` to
    /// `0x1000_000C` on real hardware; ISC ares `n64/pi/bus.hpp`).
    ///
    /// Returns `None` for builds whose PI exit registers remain unmeasured.
    pub const fn pi_exit(self, effective_entry: u32) -> Option<Ipl3PiExit> {
        match self {
            Self::Cic6102Or7101 => {
                let dram_start = effective_entry & 0x00ff_fffe;
                let dram_end = (dram_start.wrapping_add(0x10_0000).wrapping_add(7) & !7)
                    & 0x00ff_fffe;
                Some(Ipl3PiExit {
                    dram_addr: RdramAddr::from_offset(dram_end),
                    cart_addr: 0x1000_000c,
                })
            }
            Self::Cic6101
            | Self::Cic6103Or7103
            | Self::Cic6105Or7105
            | Self::Cic6106Or7106
            | Self::Cic7102
            | Self::FlatHeader
            | Self::Alternate6102
            | Self::Alternate6103
            | Self::PiStub
            | Self::PiStubAlt
            | Self::Unrecognized => None,
        }
    }
}

/// `PI_DRAM_ADDR` and `PI_CART_ADDR` as a measured IPL3 stage 2 leaves them
/// when transferring control to the cartridge entry point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ipl3PiExit {
    pub dram_addr: RdramAddr,
    pub cart_addr: u32,
}

/// SP DMEM and IMEM as a build's stage 2 leaves them: every word `fill`, then
/// IMEM word 0 `imem_word0` when the build stores one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ipl3SpExit {
    pub fill: u32,
    pub imem_word0: Option<u32>,
}

impl Ipl3SpExit {
    /// The two 4 KiB banks, DMEM then IMEM, big-endian.
    pub fn banks(self) -> [[u8; 0x1000]; 2] {
        let mut banks = [[0u8; 0x1000]; 2];
        for bank in &mut banks {
            for word in bank.chunks_exact_mut(4) {
                word.copy_from_slice(&self.fill.to_be_bytes());
            }
        }
        if let Some(word0) = self.imem_word0 {
            banks[1][..4].copy_from_slice(&word0.to_be_bytes());
        }
        banks
    }
}

/// The CIC-6106 seed IPL3 receives in `s6`; the same value
/// `derive_cic_boot_context` (tools/corpus-reel) puts there.
const CIC_6106_SEED: u32 = 0x85;

/// Multiplier of the key stream the CIC-6106 IPL3 XORs its stage 2 with.
const IPL3_STAGE2_KEY_MULTIPLIER: u32 = 0x0260_bcd5;

/// `osCicId` the decrypted CIC-6106 stage 2 stores (an `addiu` of 6104 and a
/// `sw` to `0xa000_0310`).
pub const CIC_6106_STAGE2_OS_CIC_ID: u32 = 6104;

/// What IPL3 leaves in low RDRAM beyond [`IplBootGlobals`]: its
/// stage 2 and, for the CIC-6106 build, the `osCicId` that stage 2 stores.
/// Re-applies `IplBootGlobals::cold(tv_type, build)` afterwards so a stage-2
/// image spanning past `0x300` (CIC-6105/7105 covers `0x4..0x338`) does not
/// clobber `osTvType`..`osMemSize`, matching hardware where stage 2 stores
/// those globals after copying itself. Returns the bytes of stage 2 written,
/// or `None` when the build's stage 2 is unmeasured.
pub fn install_ipl3_stage2(rom: &[u8], tv_type: TvType, storage: &mut [u8]) -> Option<usize> {
    install_stage2_for_build(Ipl3Build::identify(rom), rom, tv_type, storage)
}

fn install_stage2_for_build(
    build: Ipl3Build,
    rom: &[u8],
    tv_type: TvType,
    storage: &mut [u8],
) -> Option<usize> {
    let stage2 = build.stage2()?;
    let image = stage2.image(rom)?;
    // The alternate 6102 stage requests a full MiB even on short carts.
    // Bootstrap publishes only the ROM-backed prefix as executable code.
    let tail = if build == Ipl3Build::Alternate6102 && rom.len() < 0x10_1000 {
        let entry = u32::from_be_bytes(rom.get(8..12)?.try_into().ok()?);
        let base = (entry & 0x1fff_ffff) as usize;
        let end = base.checked_add(0x10_0000)?;
        if !(0x8000_0000..0xc000_0000).contains(&entry)
            || !entry.is_multiple_of(4)
            || end > storage.len().min(DEFAULT_RDRAM_SIZE)
        {
            return None;
        }
        Some(base + rom.len().checked_sub(IPL3_ROM_END)?..end)
    } else {
        None
    };
    let stage2_end = usize::try_from(stage2.ram_offset)
        .expect("stage 2 ram_offset fits usize")
        .checked_add(image.len())
        .expect("stage 2 end overflows usize");
    let required = stage2_end.max(IPL_BOOT_GLOBAL_STORAGE_END);
    assert!(
        storage.len() >= required,
        "install_ipl3_stage2 requires RDRAM storage through 0x{required:x}, got 0x{:x} bytes",
        storage.len()
    );
    let mut view = RdramViewMut::from_storage(storage);
    for (index, word) in image.chunks_exact(4).enumerate() {
        let value = u32::from_be_bytes(word.try_into().expect("4-byte chunk"));
        let offset = stage2.ram_offset + 4 * u32::try_from(index).expect("stage 2 word index");
        view.write_u32(RdramAddr::from_offset(offset), value);
    }
    for (address, value) in IplBootGlobals::cold(tv_type, build).words() {
        view.write_u32(address, value);
    }
    // Every measured IPL3 stores PIF hand-off `s7` to `osVersion` (0x314),
    // which fn64 leaves zero; clear it after stage 2 so CIC-6105/7105's
    // 0x4..0x338 copy does not leave stage-2 code in `osVersion`.
    view.write_u32(OS_VERSION_ADDR, 0);
    if let Some(range) = tail {
        let mut data = vec![0; range.len()];
        crate::rom::fill_open_bus_dma(0x1000_0000 + rom.len() as u32, &mut data);
        view.dma_write_bytes(range.start, &data);
    }
    Some(image.len())
}

/// One build's IPL3 second stage: ROM `[rom_start, rom_end)`, copied word by
/// word to RDRAM `ram_offset`, XORed with a key stream when `key` names its
/// seed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ipl3Stage2 {
    pub rom_start: usize,
    pub rom_end: usize,
    pub ram_offset: u32,
    pub key: Option<u32>,
}

impl Ipl3Stage2 {
    /// The bytes the copy leaves at RDRAM `ram_offset`, big-endian. The key stream
    /// starts at `seed * M + 1` and each word's key is the previous one
    /// times `M` (mod 2^32), as the copy loop computes it with MULTU/MFLO.
    pub fn image(self, rom: &[u8]) -> Option<Vec<u8>> {
        let source = rom.get(self.rom_start..self.rom_end)?;
        let mut key = self
            .key
            .map(|seed| seed.wrapping_mul(IPL3_STAGE2_KEY_MULTIPLIER).wrapping_add(1));
        let mut out = Vec::with_capacity(source.len());
        for word in source.chunks_exact(4) {
            let mut value = u32::from_be_bytes(word.try_into().expect("4-byte chunk"));
            if let Some(k) = key.as_mut() {
                value ^= *k;
                *k = k.wrapping_mul(IPL3_STAGE2_KEY_MULTIPLIER);
            }
            out.extend_from_slice(&value.to_be_bytes());
        }
        Some(out)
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

    /// Zero every word [`Self::install`] can write.
    pub fn clear(storage: &mut [u8]) {
        let mut view = RdramViewMut::from_storage(storage);
        for at in (OS_TV_TYPE_ADDR.offset()..IPL_BOOT_GLOBAL_STORAGE_END as u32).step_by(4) {
            view.write_u32(RdramAddr::from_offset(at), 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RdramView;

    const ALL_BUILDS: [Ipl3Build; 12] = [
        Ipl3Build::Cic6102Or7101,
        Ipl3Build::Cic6103Or7103,
        Ipl3Build::Cic6105Or7105,
        Ipl3Build::Cic6106Or7106,
        Ipl3Build::Cic7102,
        Ipl3Build::Cic6101,
        Ipl3Build::FlatHeader,
        Ipl3Build::Alternate6102,
        Ipl3Build::Alternate6103,
        Ipl3Build::PiStub,
        Ipl3Build::PiStubAlt,
        Ipl3Build::Unrecognized,
    ];

    #[test]
    fn alternate_stage2_leaves_rom_prefix_for_publication_and_fills_open_bus_tail() {
        let mut rom = vec![0u8; 0x10_0ffc];
        rom[8..12].copy_from_slice(&0x8000_0400u32.to_be_bytes());
        let mut storage = vec![0xa5; 0x10_0404];
        assert_eq!(
            install_stage2_for_build(Ipl3Build::Alternate6102, &rom, TvType::Ntsc, &mut storage),
            Some(0x774 - 0x4c0)
        );
        let view = RdramView::from_storage(&storage);
        assert_eq!(
            view.read_u32(RdramAddr::from_offset(0x10_03f8)),
            0xa5a5_a5a5
        );
        assert_eq!(
            view.read_u32(RdramAddr::from_offset(0x10_03fc)),
            0x0ffc_0ffe
        );
        assert_eq!(
            view.read_u32(RdramAddr::from_offset(0x10_0400)),
            0xa5a5_a5a5
        );
    }

    #[test]
    fn stage2_key_stream_matches_the_copy_loop() {
        let mut rom = vec![0u8; 0x1000];
        let stage2 = Ipl3Build::Cic6106Or7106.stage2().unwrap();
        // Zero source words expose the key stream itself.
        let image = stage2.image(&rom).unwrap();
        let first = 0x85u32.wrapping_mul(0x0260_bcd5).wrapping_add(1);
        assert_eq!(image.len(), 0x7ac - 0x4f0);
        assert_eq!(u32::from_be_bytes(image[0..4].try_into().unwrap()), first);
        assert_eq!(
            u32::from_be_bytes(image[4..8].try_into().unwrap()),
            first.wrapping_mul(0x0260_bcd5)
        );
        // Encrypting a word with its key and decoding it gives it back.
        rom[0x4f0..0x4f4].copy_from_slice(&(0x1234_5678 ^ first).to_be_bytes());
        let image = stage2.image(&rom).unwrap();
        assert_eq!(&image[0..4], &0x1234_5678u32.to_be_bytes());
        // An unencrypted build copies its bytes unchanged; a short ROM has none.
        let plain = Ipl3Build::Cic6102Or7101.stage2().unwrap();
        rom[0x4c0..0x4c4].copy_from_slice(&[1, 2, 3, 4]);
        assert_eq!(&plain.image(&rom).unwrap()[0..4], &[1, 2, 3, 4]);
        assert_eq!(plain.image(&rom[..0x500]), None);
        assert_eq!(Ipl3Build::Unrecognized.stage2(), None);
        assert_eq!(
            Ipl3Build::Cic7102.stage2(),
            Some(Ipl3Stage2 {
                rom_start: 0x4c0,
                rom_end: 0x750,
                ram_offset: 0,
                key: None,
            })
        );
        assert_eq!(Ipl3Build::Cic6105Or7105.stage2().unwrap().ram_offset, 4);
    }

    #[test]
    fn stage2_install_preserves_boot_globals_for_overlapping_6105_and_sets_6106_cic_id() {
        let rom = vec![0x5au8; 0x1000];
        let mut storage = vec![0u8; IPL_BOOT_GLOBAL_STORAGE_END];
        IplBootGlobals::cold(TvType::Ntsc, Ipl3Build::Cic6105Or7105).install(&mut storage);
        let written = install_stage2_for_build(
            Ipl3Build::Cic6105Or7105,
            &rom,
            TvType::Ntsc,
            &mut storage,
        );
        assert_eq!(written, Some(0x888 - 0x554));
        let view = RdramView::from_storage(&storage);
        assert_eq!(view.read_u32(RdramAddr::from_offset(0x4)), 0x5a5a_5a5a);
        assert_eq!(view.read_u32(OS_VERSION_ADDR), 0);
        assert_eq!(view.read_u32(RdramAddr::from_offset(0x31c)), 0x5a5a_5a5a);
        assert_eq!(view.read_u32(RdramAddr::from_offset(0x334)), 0x5a5a_5a5a);
        assert_eq!(view.read_u32(OS_TV_TYPE_ADDR), TvType::Ntsc as u32);
        assert_eq!(view.read_u32(OS_ROM_TYPE_ADDR), 0);
        assert_eq!(view.read_u32(OS_ROM_BASE_ADDR), CART_ROM_KSEG1_BASE);
        assert_eq!(view.read_u32(OS_RESET_TYPE_ADDR), IplResetType::Cold as u32);
        assert_eq!(view.read_u32(OS_CIC_ID_ADDR), 6105);
        assert_eq!(view.read_u32(OS_MEM_SIZE_ADDR), DEFAULT_RDRAM_SIZE as u32);
        assert_eq!(view.read_u32(CIC_6105_MEM_SIZE_ADDR), DEFAULT_RDRAM_SIZE as u32);

        let mut storage6 = vec![0u8; IPL_BOOT_GLOBAL_STORAGE_END];
        let written6 = install_stage2_for_build(
            Ipl3Build::Cic6106Or7106,
            &rom,
            TvType::Ntsc,
            &mut storage6,
        );
        assert_eq!(written6, Some(0x7ac - 0x4f0));
        let view6 = RdramView::from_storage(&storage6);
        assert_eq!(view6.read_u32(OS_CIC_ID_ADDR), CIC_6106_STAGE2_OS_CIC_ID);

        let mut short = vec![0xa5u8; IPL_BOOT_GLOBAL_STORAGE_END - 1];
        let before = short.clone();
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = install_stage2_for_build(
                Ipl3Build::Cic6105Or7105,
                &rom,
                TvType::Ntsc,
                &mut short,
            );
        }));
        assert!(panic.is_err());
        assert_eq!(short, before);
    }

    #[test]
    fn sp_exit_banks_fill_then_store_imem_word0() {
        let [dmem, imem] = Ipl3Build::Cic6103Or7103.sp_exit().unwrap().banks();
        assert!(dmem.iter().all(|&b| b == 0xff));
        assert_eq!(&imem[..4], &6103u32.to_be_bytes());
        assert!(imem[4..].iter().all(|&b| b == 0xff));
        let [dmem, imem] = Ipl3Build::Cic6102Or7101.sp_exit().unwrap().banks();
        assert!(dmem.iter().chain(imem.iter()).all(|&b| b == 0));
        let [dmem7102, imem7102] = Ipl3Build::Cic7102.sp_exit().unwrap().banks();
        assert_eq!(
            Ipl3Build::Cic7102.sp_exit(),
            Some(Ipl3SpExit {
                fill: 0,
                imem_word0: None,
            })
        );
        assert!(dmem7102.iter().chain(imem7102.iter()).all(|&b| b == 0));
        assert_eq!(Ipl3Build::Cic6105Or7105.sp_exit(), None);
        assert_eq!(Ipl3Build::Unrecognized.sp_exit(), None);
    }

    #[test]
    fn pi_exit_matches_measured_cic_6102_handoff() {
        assert_eq!(
            Ipl3Build::Cic6102Or7101.pi_exit(0x8000_1000),
            Some(Ipl3PiExit {
                dram_addr: RdramAddr::from_offset(0x0010_1000),
                cart_addr: 0x1000_000c,
            })
        );
        assert_eq!(
            Ipl3Build::Cic6102Or7101.pi_exit(0x8000_0400),
            Some(Ipl3PiExit {
                dram_addr: RdramAddr::from_offset(0x0010_0400),
                cart_addr: 0x1000_000c,
            })
        );
        assert_eq!(Ipl3Build::Unrecognized.pi_exit(0x8000_1000), None);
    }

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
    fn effective_boot_entry_matches_all_cic_variants() {
        assert_eq!(
            Ipl3Build::Cic6101.effective_boot_entry(0x8000_0400),
            0x8000_0400
        );
        assert_eq!(
            Ipl3Build::Cic6102Or7101.effective_boot_entry(0x8000_0400),
            0x8000_0400
        );
        assert_eq!(
            Ipl3Build::Cic6102Or7101.effective_boot_entry(0x8024_1800),
            0x8024_1800
        );
        assert_eq!(
            Ipl3Build::Cic6105Or7105.effective_boot_entry(0x8008_0000),
            0x8008_0000
        );
        assert_eq!(
            Ipl3Build::Cic6103Or7103.effective_boot_entry(0x8010_0400),
            0x8000_0400
        );
        assert_eq!(
            Ipl3Build::Cic6106Or7106.effective_boot_entry(0x8020_0400),
            0x8000_0400
        );
        // CIC-7102 ignores header[0x08] and hardcodes 0x8000_0480.
        assert_eq!(
            Ipl3Build::Cic7102.effective_boot_entry(0x8000_0400),
            0x8000_0480
        );
        assert_eq!(
            Ipl3Build::Cic7102.effective_boot_entry(0x8012_3456),
            0x8000_0480
        );
        assert_eq!(
            Ipl3Build::Cic7102.effective_boot_entry(0x0000_0000),
            0x8000_0480
        );
        assert_eq!(
            Ipl3Build::Unrecognized.effective_boot_entry(0x8000_0400),
            0x8000_0400
        );
        // Checked variant rejects 6103/6106 underflow while never failing for 7102.
        assert_eq!(
            Ipl3Build::Cic6103Or7103.checked_effective_boot_entry(0x0000_0400),
            None
        );
        assert_eq!(
            Ipl3Build::Cic6106Or7106.checked_effective_boot_entry(0x0010_0400),
            None
        );
        assert_eq!(
            Ipl3Build::Cic7102.checked_effective_boot_entry(0x0000_0400),
            Some(0x8000_0480)
        );
        assert_eq!(
            Ipl3Build::Cic6103Or7103.effective_boot_entry(0x0000_0400),
            0x0000_0400u32.wrapping_sub(0x10_0000)
        );
        assert_eq!(
            Ipl3Build::Cic6106Or7106.effective_boot_entry(0x0010_0400),
            0x0010_0400u32.wrapping_sub(0x20_0000)
        );
    }

    #[test]
    fn cic_id_matches_the_measured_ipl3_stores() {
        assert_eq!(Ipl3Build::Cic6102Or7101.os_cic_id(), CicIdStore::NotWritten);
        assert_eq!(Ipl3Build::Cic7102.os_cic_id(), CicIdStore::NotWritten);
        assert_eq!(Ipl3Build::Cic6103Or7103.os_cic_id(), CicIdStore::Writes(6103));
        assert_eq!(Ipl3Build::Cic6105Or7105.os_cic_id(), CicIdStore::Writes(6105));
        assert_eq!(Ipl3Build::Cic6106Or7106.os_cic_id(), CicIdStore::Writes(6104));
        for unmeasured in [Ipl3Build::Cic6101, Ipl3Build::Unrecognized] {
            assert_eq!(unmeasured.os_cic_id(), CicIdStore::Unmeasured);
        }
        assert!(Ipl3Build::Cic6105Or7105.stores_mem_size_at_0x3f0());
        assert!(!Ipl3Build::Cic6103Or7103.stores_mem_size_at_0x3f0());
        assert!(!Ipl3Build::Cic7102.stores_mem_size_at_0x3f0());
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

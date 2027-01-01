//! Phase 2 (docs/DISCOVER-DESIGN.md "discover load images before
//! functions"): find candidate ROM-to-RDRAM mappings *before* any function
//! discovery runs, so function identity can be bank-qualified from the
//! first instruction.
//!
//! This module implements two mechanical detectors rather than heuristic
//! mapping guesses:
//!
//! 1. **The boot copy.** The admitted standard IPL3 builds DMA a fixed-size
//!    prefix of the ROM (0x100000 bytes for a PI-based CIC boot, starting
//!    at ROM offset 0x1000) to the RDRAM VA determined from the header entry
//!    and the exact IPL3 relocation profile. This is `bank "boot"`, but it
//!    becomes `Proven` only when the complete IPL3 has an exact recognized
//!    identity that establishes its relocation behavior.
//! 2. **Repeated-load VA ranges from an overlay descriptor table.** Many
//!    AKI-family engines (see faki-tools' NW4E ground truth) and other N64
//!    titles keep a fixed-shape table of `(rom_start, rom_end, vram_dest,
//!    ...)` records used by a loader dispatcher. [`scan_descriptor_table`]
//!    takes an explicit table location + record shape (never guessed) and
//!    turns each record into a `RomMapping` candidate fact.
//!
//! Both feed `FactDb::conclude` so downstream consumers see one proof
//! state per bank rather than re-deriving mapping validity themselves.

use crate::facts::{
    function_entry_subject, load_image_table_record_subject, BankAddr, CandidateDetector, Fact,
    FactDb, FunctionEntryEvidence, MappingAddressSpace, ProofState, RomAddressSpace,
};
use crate::loaders::{Physical, RomOffset};
use crate::rom::NormalizedRom;
use fn64_runtime::{Ipl3Build, IPL3_ROM_END, IPL3_ROM_START};
use serde::{Deserialize, Serialize};

/// Payload offset following the header and complete IPL3.
pub const BOOT_COPY_ROM_START: u32 = 0x1000;
/// Standard IPL3 boot-copy extent. Flat loaders can specify their own.
pub const BOOT_COPY_SIZE: u32 = 0x0010_0000;

/// Name reserved for the always-resident boot/init bank.
pub const BOOT_BANK: &str = "boot";

/// The 4032-byte IPL3 blob occupies ROM `[0x40, 0x1000)`; which build a
/// cartridge carries decides where its CIC-paired IPL3 relocates the 1 MiB
/// boot copy. CIC-6102 and 6105 builds load at the header entry point;
/// the CIC-6103 build loads at `entry point - 0x100000` (public N64 boot
/// documentation, n64brew "CIC-NUS-610x" / "IPL3"). The digests, held once
/// in [`fn64_runtime::Ipl3Build::sha256`], have this provenance. The 6103 one was
/// measured directly from a permitted Kirby 64 (US) cartridge dump and later
/// clustered with the permitted Banjo/Kirby 6103-family inputs. The 6102
/// cluster (SM64, GoldenEye, four AKI titles) and 6105 cluster (OoT, MM,
/// Perfect Dark) share their own distinct blobs and a zero delta, and Kirby's
/// decomp places `main` at
/// exactly `entry - 0x100000` (0x80000400), confirming the delta on real
/// data. The 6102/7101 and 6105/7105 SHA-256 values were measured across the
/// permitted local corpus and cross-checked against the matching IPL3 MD5
/// clusters in Dragorn421/n64checksum (CC0-1.0,
/// <https://github.com/Dragorn421/n64checksum>). No other digest inherits
/// their behavior.
///
/// The 6106/7106 and 7102 digests were added later from the same permitted
/// local corpus, which contains five distinct IPL3 blobs rather than three.
/// Both were identified by re-deriving their IPL3 MD5 *and* CRC32 from local
/// ROM bytes and matching the published clusters in Dragorn421/n64checksum
/// (6106/7106 MD5 `6460387749AC0BD925AA5430BC7864FE`, CRC32 `0xACC8580A`;
/// 7102 MD5 `955894C2E40A698BF98A67B78A4E28FA`, CRC32 `0x009E9EA3`); the same
/// procedure reproduced all three digests above, confirming the method.
///
/// Their relocation rules are proven directly from the IPL3 stage-2 machine
/// code and cross-checked empirically: 6101/6102/7101/6105/7105 load at the
/// header entry point, 6103/7103 subtracts `0x10_0000`, 6106/7106 subtracts
/// `0x20_0000`, and CIC-7102 stage-2 (`rom[0x4c0..0x750]`, measured on
/// `6604c219c283`) ignores `header[0x08]` and hardcodes `0x8000_0480` for both
/// `PI_DRAM_ADDR` (`rom[0x4c8..0x4d4]`) and `jr` (`rom[0x740..0x748]`).
/// [`fn64_runtime::Ipl3Build::effective_boot_entry`] is the workspace's single
/// authority for this mapping.
///
/// The additional 6101 digest matches the public 6101 MD5 and CRC32 in
/// the same CC0 table. N64brew CIC-NUS specifies the header entry as its
/// load address. See docs/DISCOVER-DESIGN.md for the measurements.
///
/// Measured nonstandard loaders in the permitted homebrew sweep:
/// - FlatHeader reads entry and optional size at 0xb2c..0xb60, starts PI at
///   0xb64..0xb88 and jumps through the entry register at 0xaf8.
/// - Alternate6102 copies 0x4c0..0x774 to low memory, programs PI from the
///   header at 0x4c0..0x510 and jumps to the same address at 0x764..0x770.
/// - Both 64-byte stubs at 0x40 program a 1 MiB copy from cartridge offset
///   0x1000 to physical 0x400 and jump to its cached alias at 0x7c.
/// - Alternate6103 differs from 6103 only at 0x63c and 0x648. Both words
///   are NOPs in place of branches past the successful checksum path.
/// All five require the digest of the complete IPL3 including padding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecognizedIpl3 {
    Cic6102Or7101,
    Cic6103Or7103,
    Cic6105Or7105,
    Cic6106Or7106,
    Cic7102,
    Cic6101,
    FlatHeader,
    Alternate6102,
    Alternate6103,
    PiStub,
    PiStubAlt,
}

impl RecognizedIpl3 {
    pub fn from_build(build: Ipl3Build) -> Option<Self> {
        match build {
            Ipl3Build::Cic6102Or7101 => Some(Self::Cic6102Or7101),
            Ipl3Build::Cic6103Or7103 => Some(Self::Cic6103Or7103),
            Ipl3Build::Cic6105Or7105 => Some(Self::Cic6105Or7105),
            Ipl3Build::Cic6106Or7106 => Some(Self::Cic6106Or7106),
            Ipl3Build::Cic6101 => Some(Self::Cic6101),
            Ipl3Build::Cic7102 => Some(Self::Cic7102),
            Ipl3Build::FlatHeader => Some(Self::FlatHeader),
            Ipl3Build::Alternate6102 => Some(Self::Alternate6102),
            Ipl3Build::Alternate6103 => Some(Self::Alternate6103),
            Ipl3Build::PiStub => Some(Self::PiStub),
            Ipl3Build::PiStubAlt => Some(Self::PiStubAlt),
            Ipl3Build::Unrecognized => None,
        }
    }

    pub const fn to_build(self) -> Ipl3Build {
        match self {
            Self::Cic6102Or7101 => Ipl3Build::Cic6102Or7101,
            Self::Cic6103Or7103 => Ipl3Build::Cic6103Or7103,
            Self::Cic6105Or7105 => Ipl3Build::Cic6105Or7105,
            Self::Cic6106Or7106 => Ipl3Build::Cic6106Or7106,
            Self::Cic6101 => Ipl3Build::Cic6101,
            Self::FlatHeader => Ipl3Build::FlatHeader,
            Self::Alternate6102 => Ipl3Build::Alternate6102,
            Self::Alternate6103 => Ipl3Build::Alternate6103,
            Self::PiStub => Ipl3Build::PiStub,
            Self::PiStubAlt => Ipl3Build::PiStubAlt,
            Self::Cic7102 => Ipl3Build::Cic7102,
        }
    }

    pub const fn effective_boot_entry(self, header_entry: u32) -> u32 {
        self.to_build().effective_boot_entry(header_entry)
    }

    pub const fn checked_effective_boot_entry(self, header_entry: u32) -> Option<u32> {
        self.to_build().checked_effective_boot_entry(header_entry)
    }

    pub fn load_delta(self) -> u32 {
        match self {
            Self::FlatHeader
            | Self::Alternate6102
            | Self::PiStub
            | Self::PiStubAlt
            | Self::Cic6102Or7101
            | Self::Cic6105Or7105
            | Self::Cic7102
            | Self::Cic6101 => 0,
            Self::Cic6103Or7103 | Self::Alternate6103 => 0x10_0000,
            Self::Cic6106Or7106 => 0x20_0000,
        }
    }

    fn note(self) -> &'static str {
        match self {
            Self::Cic6102Or7101 => "CIC-6102/7101 IPL3 (loads at header entry)",
            Self::Cic6103Or7103 => "CIC-6103/7103 IPL3 (loads at entry - 0x100000)",
            Self::Cic6105Or7105 => "CIC-6105/7105 IPL3 (loads at header entry)",
            Self::Cic6106Or7106 => "CIC-6106/7106 IPL3 (loads at entry - 0x200000)",
            Self::Alternate6103 => "alternate IPL3 (loads at entry - 0x100000)",
            Self::FlatHeader => "flat IPL3 (header entry and bounded transfer length)",
            Self::Alternate6102 => "alternate IPL3 (header entry, cartridge-backed prefix)",
            Self::PiStub | Self::PiStubAlt => "PI copy stub (fixed load/entry 0x80000400)",
            Self::Cic6101 => "CIC-6101 IPL3 (loads at header entry)",
            Self::Cic7102 => "CIC-7102 IPL3 (hardcoded load/entry 0x80000480)",
        }
    }
}

/// Why boot-bank discovery could not establish a mapping.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BootBankOpenReason {
    TruncatedIpl3 {
        available_bytes: u32,
        required_bytes: u32,
    },
    UnrecognizedIpl3 {
        sha256: String,
    },
    TruncatedBootCopy {
        ipl3: RecognizedIpl3,
        ipl3_sha256: String,
        available_bytes: u32,
        required_bytes: u32,
    },
    InvalidEntrypoint {
        ipl3: RecognizedIpl3,
        ipl3_sha256: String,
        entry_point: u32,
        load_delta: u32,
    },
    InvalidLoadRange {
        ipl3: RecognizedIpl3,
        ipl3_sha256: String,
        va_start: u32,
        byte_length: u32,
    },
}

/// Typed outcome of the IPL3-bound boot-bank proof rule.
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BootBankDiscovery {
    Proven {
        ipl3: RecognizedIpl3,
        ipl3_sha256: String,
        load_delta: u32,
    },
    Open {
        reason: BootBankOpenReason,
    },
}

#[cfg(test)]
pub(crate) fn ipl3_digest_hex(build: Ipl3Build) -> String {
    build
        .sha256()
        .expect("measured build")
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn identify_ipl3(rom_bytes: &[u8]) -> Result<(RecognizedIpl3, String), BootBankOpenReason> {
    use sha2::Digest as _;
    if rom_bytes.len() < IPL3_ROM_END {
        return Err(BootBankOpenReason::TruncatedIpl3 {
            available_bytes: rom_bytes.len().saturating_sub(IPL3_ROM_START) as u32,
            required_bytes: (IPL3_ROM_END - IPL3_ROM_START) as u32,
        });
    }
    let mut hasher = sha2::Sha256::new();
    hasher.update(&rom_bytes[IPL3_ROM_START..IPL3_ROM_END]);
    let digest = format!("{:x}", hasher.finalize());
    RecognizedIpl3::from_build(Ipl3Build::identify(rom_bytes))
        .map(|identity| (identity, digest.clone()))
        .ok_or(BootBankOpenReason::UnrecognizedIpl3 { sha256: digest })
}

/// Discover the boot-copy bank from the ROM header plus the IPL3 blob.
/// A complete, exactly recognized standard IPL3 produces a `Proven` mapping
/// and entry. A truncated or unknown IPL3 records an explicit `Open` bank
/// conclusion and publishes no guessed mapping or entry.
pub fn discover_boot_bank(rom: &NormalizedRom, db: &mut FactDb) -> BootBankDiscovery {
    let (ipl3, ipl3_sha256) = match identify_ipl3(&rom.bytes) {
        Ok(identified) => identified,
        Err(reason) => {
            return record_boot_open(rom, db, reason);
        }
    };
    publish_boot_bank(rom, db, ipl3, ipl3_sha256)
}

#[cfg(test)]
pub(crate) fn publish_test_boot_bank(
    rom: &NormalizedRom,
    db: &mut FactDb,
    ipl3: RecognizedIpl3,
) -> BootBankDiscovery {
    publish_boot_bank(rom, db, ipl3, ipl3_digest_hex(ipl3.to_build()))
}

fn publish_boot_bank(
    rom: &NormalizedRom,
    db: &mut FactDb,
    ipl3: RecognizedIpl3,
    ipl3_sha256: String,
) -> BootBankDiscovery {
    let load_delta = ipl3.load_delta();
    let Some(va_start) = ipl3.checked_effective_boot_entry(rom.header.entry_point) else {
        return record_boot_open(
            rom,
            db,
            BootBankOpenReason::InvalidEntrypoint {
                ipl3,
                ipl3_sha256,
                entry_point: rom.header.entry_point,
                load_delta,
            },
        );
    };
    let rom_start = BOOT_COPY_ROM_START;
    let available = rom.len().saturating_sub(rom_start as usize) as u32;
    // Measured PI programming at IPL3 0xb2c..0xb88. The loader reserves
    // the last 32 KiB of RDRAM and defaults to 1 MiB for an unusable length.
    let transfer = match ipl3 {
        RecognizedIpl3::FlatHeader => {
            let requested = rom.header.crc1;
            let physical = va_start & 0x1fff_ffff;
            if requested != 0 && requested <= 0x007f_8000u32.saturating_sub(physical) {
                requested
            } else {
                BOOT_COPY_SIZE
            }
        }
        _ => BOOT_COPY_SIZE,
    };
    // Only ROM-backed words have physical provenance. The alternate stage
    // also transfers open bus beyond a short cart, never executable ROM.
    let length = if ipl3 == RecognizedIpl3::Alternate6102 {
        transfer.min(available).max(4)
    } else {
        transfer
    };
    let rom_end = rom_start + length;
    if rom.len() < rom_end as usize {
        return record_boot_open(
            rom,
            db,
            BootBankOpenReason::TruncatedBootCopy {
                ipl3,
                ipl3_sha256,
                available_bytes: available,
                required_bytes: length,
            },
        );
    }
    let Some(va_end) = va_start.checked_add(length).filter(|_| {
        va_start.is_multiple_of(4)
            && length >= 4
            && length.is_multiple_of(4)
            && (0x8000_0000..0xc000_0000).contains(&va_start)
            && (va_start & 0x1fff_ffff)
                <= (fn64_runtime::rdram::DEFAULT_RDRAM_SIZE as u32).saturating_sub(transfer)
    }) else {
        return record_boot_open(
            rom,
            db,
            BootBankOpenReason::InvalidLoadRange {
                ipl3,
                ipl3_sha256,
                va_start,
                byte_length: length,
            },
        );
    };

    let mapping = db.insert(Fact::RomMapping {
        bank: BOOT_BANK.to_string(),
        rom_space: RomAddressSpace::Physical,
        rom_start,
        rom_end,
        va_start,
        va_end,
    });
    let evidence = db.insert(Fact::Evidence {
        subject: crate::facts::BankAddr::new(BOOT_BANK, va_start),
        note: format!(
            "IPL3 boot copy: ROM [0x{rom_start:x}, 0x{rom_end:x}) -> VA [0x{va_start:x}, 0x{va_end:x}); \
             {} (SHA-256 {ipl3_sha256})",
            ipl3.note()
        ),
    });

    db.conclude(
        format!("bank:{BOOT_BANK}"),
        ProofState::Proven,
        vec![mapping, evidence],
        "boot_copy_from_header",
    )
    .expect("boot bank is the first conclusion for this subject; cannot violate monotonicity");

    let entry = BankAddr::new(BOOT_BANK, va_start);
    let entry_fact = db.insert(Fact::FunctionEntryClaim {
        target: entry.clone(),
        detector: CandidateDetector::HardwareEntrypoint,
        evidence: FunctionEntryEvidence::RomHeaderEntrypoint,
        proposed_state: ProofState::Proven,
    });
    db.conclude(
        function_entry_subject(&entry),
        ProofState::Proven,
        vec![mapping, evidence, entry_fact],
        "rom_header_entry_after_ipl3_boot_copy",
    )
    .expect("boot entry is the first conclusion for this subject; cannot violate monotonicity");

    BootBankDiscovery::Proven {
        ipl3,
        ipl3_sha256,
        load_delta,
    }
}

fn record_boot_open(
    rom: &NormalizedRom,
    db: &mut FactDb,
    reason: BootBankOpenReason,
) -> BootBankDiscovery {
    let note = match &reason {
        BootBankOpenReason::TruncatedIpl3 {
            available_bytes,
            required_bytes,
        } => format!(
            "boot bank open: IPL3 is truncated ({available_bytes}/{required_bytes} bytes); no load delta inferred"
        ),
        BootBankOpenReason::UnrecognizedIpl3 { sha256 } => format!(
            "boot bank open: IPL3 SHA-256 {sha256} has no admitted relocation behavior; no load delta inferred"
        ),
        BootBankOpenReason::TruncatedBootCopy {
            ipl3,
            ipl3_sha256,
            available_bytes,
            required_bytes,
        } => format!(
            "boot bank open: {} (SHA-256 {ipl3_sha256}) boot-copy source is truncated ({available_bytes}/{required_bytes} bytes); no partial mapping published",
            ipl3.note()
        ),
        BootBankOpenReason::InvalidEntrypoint {
            ipl3,
            ipl3_sha256,
            entry_point,
            load_delta,
        } => format!(
            "boot bank open: header entry 0x{entry_point:08x} cannot apply {} (SHA-256 {ipl3_sha256}) load delta 0x{load_delta:x}; no wrapped mapping published",
            ipl3.note()
        ),
        BootBankOpenReason::InvalidLoadRange {
            ipl3,
            ipl3_sha256,
            va_start,
            byte_length,
        } => format!(
            "boot bank open: {} (SHA-256 {ipl3_sha256}) load range at 0x{va_start:08x} with length 0x{byte_length:x} exceeds the 32-bit address space; no wrapped mapping published",
            ipl3.note()
        ),
    };
    let evidence = db.insert(Fact::Evidence {
        subject: BankAddr::new(BOOT_BANK, rom.header.entry_point),
        note,
    });
    db.conclude(
        format!("bank:{BOOT_BANK}"),
        ProofState::Open,
        vec![evidence],
        "boot_copy_requires_complete_recognized_ipl3",
    )
    .expect("boot bank is the first conclusion for this subject; cannot violate monotonicity");
    BootBankDiscovery::Open { reason }
}

/// One fixed-shape descriptor-table record location, in ROM-record-field
/// order. This module does not scan for a table location by itself --
/// the table's ROM offset and record shape must be supplied by the
/// caller as an explicit, cited claim (e.g. from prior RE, like NW4E's
/// documented table at ROM 0x0539a0), matching the design doc's
/// "overlay descriptor tables" candidate source. Treating an unverified
/// table location as ground truth would violate the "no guessed symbol
/// file" discipline -- so this function accepts the location as an input,
/// records exactly where it came from, and only promotes what parses
/// consistently within it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DescriptorTableShape {
    /// ROM byte offset of the first record.
    pub table_rom_offset: u32,
    /// Number of records to read.
    pub record_count: u32,
    /// Byte stride between records.
    pub record_stride: u32,
    /// Offset within a record of the big-endian u32 ROM start field.
    pub field_rom_start: u32,
    /// Offset within a record of the big-endian u32 ROM end field
    /// (exclusive).
    pub field_rom_end: u32,
    /// Offset within a record of the big-endian u32 destination VA field.
    pub field_vram_dest: u32,
}

/// One parsed descriptor-table record before it is judged consistent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DescriptorRecord {
    pub index: u32,
    pub rom_start: u32,
    pub rom_end: u32,
    pub vram_dest: u32,
}

/// Read `shape`'s records from `rom` and return them in table order,
/// without yet judging validity. Returns `None` for a record if any of
/// its three fields would read out of the normalized ROM's bounds --
/// that is Phase-1-level malformed input, not a per-record proof
/// decision, so it is surfaced to the caller rather than silently
/// dropped.
pub fn read_descriptor_records(
    rom: &NormalizedRom,
    shape: DescriptorTableShape,
) -> Vec<Option<DescriptorRecord>> {
    (0..shape.record_count)
        .map(|i| {
            let base = shape.table_rom_offset + i * shape.record_stride;
            let rom_start = rom.read_u32((base + shape.field_rom_start) as usize)?;
            let rom_end = rom.read_u32((base + shape.field_rom_end) as usize)?;
            let vram_dest = rom.read_u32((base + shape.field_vram_dest) as usize)?;
            Some(DescriptorRecord {
                index: i,
                rom_start,
                rom_end,
                vram_dest,
            })
        })
        .collect()
}

/// Judge each record and, if it passes the bounded self-consistency
/// checks below, add a `RomMapping` fact and a `Proven` conclusion.
/// A record is accepted only if:
///
/// - both ROM fields parsed (in-bounds reads),
/// - `rom_end > rom_start` (non-empty, non-inverted interval),
/// - the ROM interval fits inside the normalized ROM's own bounds,
/// - the implied VA interval is well-formed (`vram_dest` is nonzero and
///   the interval length matches the ROM interval length by construction).
///
/// A record that fails any check is **not** silently dropped: it gets an
/// explicit `Rejected` conclusion citing which check failed, so the
/// unresolved/rejected frontier stays visible per the design doc's
/// classification discipline. Every record present in the table produces
/// exactly one conclusion, accepted or not.
pub fn scan_descriptor_table(
    rom: &NormalizedRom,
    shape: DescriptorTableShape,
    bank_name: impl Fn(u32) -> String,
    db: &mut FactDb,
) -> Vec<String> {
    let records = read_descriptor_records(rom, shape);
    let mut accepted_banks = Vec::new();

    for (i, record) in records.into_iter().enumerate() {
        let idx = i as u32;
        let bank = bank_name(idx);
        let subject = format!("bank:{bank}");

        let Some(rec) = record else {
            db.conclude(
                &subject,
                ProofState::Open,
                vec![],
                "descriptor_table_record_out_of_bounds",
            )
            .expect("first conclusion for this subject");
            continue;
        };

        let rom_len = rom.len() as u32;
        let well_formed = rec.rom_end > rec.rom_start
            && rec.rom_end <= rom_len
            && rec.rom_start <= rom_len
            && rec.vram_dest != 0;

        let evidence = db.insert(Fact::Evidence {
            subject: crate::facts::BankAddr::new(&bank, rec.vram_dest),
            note: format!(
                "descriptor table record {idx} at ROM offset 0x{:x}: rom=[0x{:x},0x{:x}) vram_dest=0x{:x}",
                shape.table_rom_offset + idx * shape.record_stride,
                rec.rom_start,
                rec.rom_end,
                rec.vram_dest
            ),
        });

        if !well_formed {
            db.conclude(
                &subject,
                ProofState::Rejected,
                vec![evidence],
                "descriptor_table_record_malformed",
            )
            .expect("first conclusion for this subject");
            continue;
        }

        let va_start = rec.vram_dest;
        let va_end = va_start + (rec.rom_end - rec.rom_start);
        let mapping = db.insert(Fact::RomMapping {
            bank: bank.clone(),
            rom_space: RomAddressSpace::Physical,
            rom_start: rec.rom_start,
            rom_end: rec.rom_end,
            va_start,
            va_end,
        });
        db.conclude(
            &subject,
            ProofState::Proven,
            vec![mapping, evidence],
            "descriptor_table_self_consistent_record",
        )
        .expect("first conclusion for this subject");
        accepted_banks.push(bank);
    }

    accepted_banks
}

/// Location of a table in either physical cartridge ROM or the VROM
/// namespace resolved by an earlier file-table record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableLocation {
    pub space: RomAddressSpace,
    pub offset: u32,
}

/// Field offsets for the source interval in one table record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRangeFields {
    pub space: RomAddressSpace,
    pub field_start: u32,
    pub field_end: u32,
}

/// Address space named by a table record's destination interval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DestinationSpace {
    PhysicalRom,
    Vram,
}

/// How to obtain a destination interval's exclusive end. `FieldOrSourceLength`
/// models DMA file tables whose zero physical end denotes an uncompressed file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DestinationEnd {
    Field(u32),
    SourceLength,
    FieldOrSourceLength(u32),
}

/// Field offsets for the destination interval in one table record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DestinationRangeFields {
    pub space: DestinationSpace,
    pub field_start: u32,
    pub end: DestinationEnd,
}

/// A configurable table whose records map one ROM/VROM interval to either a
/// physical ROM file or a VRAM load range. The same shape describes OoT-style
/// file tables and overlay tables; a physical-ROM-to-VRAM shape also subsumes
/// the older AKI descriptor-table form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadImageTableShape {
    pub location: TableLocation,
    pub record_count: u32,
    pub record_stride: u32,
    pub source: SourceRangeFields,
    pub destination: DestinationRangeFields,
}

/// Deterministic, serializable bank naming for records in one table. Keeping
/// this as data rather than a function pointer lets the same validated input
/// come from an inferred fact pack or an external ROM-bound manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BankNamePattern {
    pub prefix: String,
    #[serde(default)]
    pub suffix: String,
    #[serde(default)]
    pub index_base: u32,
}

impl BankNamePattern {
    pub fn new(prefix: impl Into<String>, index_base: u32, suffix: impl Into<String>) -> Self {
        Self {
            prefix: prefix.into(),
            suffix: suffix.into(),
            index_base,
        }
    }

    pub fn name(&self, index: u32) -> String {
        format!("{}{}{}", self.prefix, index + self.index_base, self.suffix)
    }
}

/// Explicit per-title data for one mapping table. `bank_name` is required for
/// VRAM destinations and absent for VROM-to-physical file tables.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadImageTableInput {
    pub name: String,
    pub shape: LoadImageTableShape,
    pub bank_name: Option<BankNamePattern>,
}

/// Turn one uniquely admitted ROM-only overlay-table recovery into the same
/// proven bank-qualified load-image representation as an explicitly located
/// descriptor table.
///
/// Recovery is authoritative only when exactly one distinct table survives.
/// Within that table, a record becomes a proven mapping only when its own
/// delta vote is admitted and the inferred VA exactly equals the destination
/// independently parsed from the descriptor record. A delta vote by itself
/// remains candidate evidence; the agreement of two separately derived
/// fields under a unique table admission is the proof rule.
/// Two admitted tables assigning one ROM source to different destinations.
struct DestinationDisagreement {
    source_start: u32,
    source_end: u32,
    first_va: u32,
    second_va: u32,
}

/// The first source interval that two admitted tables place at different VAs,
/// scanned in deterministic order. `None` means every table agrees wherever
/// they overlap, so their records describe one geometry.
///
/// Identical sources must declare identical destinations. Sources that
/// *partially* overlap are a contradiction outright: one ROM byte cannot
/// belong to two differently-based images, and no fragmentation or stride
/// alias produces that shape -- aliases repeat whole records.
fn contradicting_destination(
    admitted: &[&crate::overlay_regions::TableAdmission],
) -> Option<DestinationDisagreement> {
    let mut declared: std::collections::BTreeMap<(u32, u32), u32> =
        std::collections::BTreeMap::new();
    for admission in admitted {
        for record in &admission.table.records {
            match declared.entry((record.rom_start, record.rom_end)) {
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert(record.vram_dest);
                }
                std::collections::btree_map::Entry::Occupied(slot) => {
                    if *slot.get() != record.vram_dest {
                        return Some(DestinationDisagreement {
                            source_start: record.rom_start,
                            source_end: record.rom_end,
                            first_va: *slot.get(),
                            second_va: record.vram_dest,
                        });
                    }
                }
            }
        }
    }

    let mut intervals: Vec<_> = declared
        .iter()
        .map(|((start, end), va)| (*start, *end, *va))
        .collect();
    intervals.sort_unstable();
    for pair in intervals.windows(2) {
        let (start, end, va) = pair[0];
        let (next_start, next_end, next_va) = pair[1];
        if next_start < end {
            return Some(DestinationDisagreement {
                source_start: start.max(next_start),
                source_end: end.min(next_end),
                first_va: va,
                second_va: next_va,
            });
        }
    }
    None
}

/// One deduplicated overlay record plus the table and index it was recovered from.
struct MergedOverlayRecord<'a> {
    record: crate::overlay_regions::CandidateRecord,
    delta_outcome: Option<(u32, u32)>,
    table: &'a crate::overlay_regions::CandidateTable,
    table_record_index: usize,
}

/// Union the admitted tables' records, one entry per distinct source interval,
/// ordered by source so bank indices are deterministic.
///
/// A record resolved by one fragment and left open by another is kept
/// resolved: the outcomes are not in tension once destinations agree, and
/// discarding the resolved one would lose proof that was already earned.
fn merge_admitted_overlay_records<'a>(
    admitted: &[&'a crate::overlay_regions::TableAdmission],
) -> Vec<MergedOverlayRecord<'a>> {
    let mut by_source: std::collections::BTreeMap<(u32, u32), MergedOverlayRecord<'a>> =
        std::collections::BTreeMap::new();
    for admission in admitted {
        for (table_record_index, (record, delta_outcome)) in admission
            .table
            .records
            .iter()
            .zip(&admission.region_deltas)
            .enumerate()
        {
            let key = (record.rom_start, record.rom_end);
            match by_source.entry(key) {
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert(MergedOverlayRecord {
                        record: *record,
                        delta_outcome: *delta_outcome,
                        table: &admission.table,
                        table_record_index,
                    });
                }
                std::collections::btree_map::Entry::Occupied(mut slot) => {
                    if slot.get().delta_outcome.is_none() && delta_outcome.is_some() {
                        slot.insert(MergedOverlayRecord {
                            record: *record,
                            delta_outcome: *delta_outcome,
                            table: &admission.table,
                            table_record_index,
                        });
                    }
                }
            }
        }
    }
    by_source.into_values().collect()
}

/// The load address an overlay image declares in its own header, if it has a
/// recognizable one.
///
/// Some families prefix each loaded image with a fixed header carrying the
/// destination and payload length. That is independent evidence: it lives in
/// the image bytes, not the descriptor table, so it can settle a disagreement
/// between the two that neither side can settle alone.
///
/// Measured on Batman of the Future, whose four overlays each open with
/// `"MWo2"`, an index, load address `0x8022f280`, and a length that matches
/// the descriptor's ROM interval exactly (0x2ad0, 0x11f0, 0x40c0, 0x1840),
/// followed by an ASCII name ("SuitSelect", "StageName", "Option",
/// "DemoPic").
///
/// Deliberately strict, because a false positive here overrides a proven
/// descriptor field: the magic must match, the declared length must equal the
/// record's own ROM length, and the address must be a word-aligned KSEG0
/// address. Anything short of all three returns `None` and leaves the
/// descriptor's own field standing.
fn declared_image_load_address(
    rom: &NormalizedRom,
    rom_start: RomOffset<Physical>,
    byte_len: u32,
) -> Option<u32> {
    let rom_start = rom_start.get();
    /// `"MWo2"`. One family's marker, not a general N64 convention -- adding a
    /// second means adding its own verified constant beside this one.
    const IMAGE_HEADER_MAGIC: u32 = 0x4d57_6f32;
    const HEADER_BYTES: u32 = 0x40;

    if byte_len <= HEADER_BYTES {
        return None;
    }
    let word = |index: u32| -> Option<u32> {
        let offset = rom_start.checked_add(index * 4)? as usize;
        rom.bytes
            .get(offset..offset + 4)
            .map(|bytes| u32::from_be_bytes(bytes.try_into().unwrap()))
    };
    if word(0)? != IMAGE_HEADER_MAGIC {
        return None;
    }
    let declared_load = word(2)?;
    let declared_len = word(3)?;
    if declared_len != byte_len
        || !declared_load.is_multiple_of(4)
        || !(0x8000_0000..0xa000_0000).contains(&declared_load)
    {
        return None;
    }
    Some(declared_load)
}

fn is_boot_ascii_identifier_pointer(
    rom: &NormalizedRom,
    boot_rom_start: u32,
    boot_va_start: u32,
    boot_va_end: u32,
    va: u32,
) -> bool {
    if va < boot_va_start || va >= boot_va_end {
        return false;
    }
    let Some(off) = boot_rom_start.checked_add(va - boot_va_start) else {
        return false;
    };
    let Some(slice) = rom.bytes.get(off as usize..) else {
        return false;
    };
    let max_len = slice.len().min(33);
    let mut len = 0usize;
    while len < max_len {
        let b = slice[len];
        if b == 0 {
            return (2..=32).contains(&len);
        }
        if !(0x21..=0x7e).contains(&b) {
            return false;
        }
        len += 1;
    }
    false
}

/// Verify a chaining named-segment table whose destination column holds ASCII
/// name pointers in resident `boot` rather than load addresses, while `>= 3`
/// distinct records independently win `delta_vote` at one unique non-boot KSEG0
/// shared slot corroborated by clean CFG decode and outgoing `boot` transfers.
fn verified_named_segment_shared_slot(
    rom: &NormalizedRom,
    db: &FactDb,
    admission: &crate::overlay_regions::TableAdmission,
) -> Option<u32> {
    let slot_va = crate::overlay_load_mapping::named_segment_shared_slot_va(admission)?;
    let (boot_rom_start, boot_rom_end, boot_va_start, boot_va_end) =
        db.proven_rom_mappings().into_iter().find_map(|fact| {
            let Fact::RomMapping {
                bank,
                rom_space: RomAddressSpace::Physical,
                rom_start,
                rom_end,
                va_start,
                va_end,
            } = fact
            else {
                return None;
            };
            (bank == BOOT_BANK).then_some((*rom_start, *rom_end, *va_start, *va_end))
        })?;
    let boot_phys = crate::hardware_address::direct_mapped_physical_span(boot_va_start, boot_va_end)?;

    // Every record's raw destination word must be a NUL-terminated ASCII
    // identifier inside resident `boot`, positively proving a name table.
    if !admission.table.records.iter().all(|rec| {
        is_boot_ascii_identifier_pointer(
            rom,
            boot_rom_start,
            boot_va_start,
            boot_va_end,
            rec.vram_dest,
        )
    }) {
        return None;
    }

    let boot_bytes = rom
        .bytes
        .get(boot_rom_start as usize..boot_rom_end as usize)?;
    let entry_point = fn64_runtime::Ipl3Build::identify(&rom.bytes)
        .checked_effective_boot_entry(rom.header.entry_point)?;
    let boot_roots =
        crate::snapshot::derive_boot_authority_roots(boot_bytes, boot_va_start, boot_va_end, entry_point)?;
    let boot_closure =
        crate::resolve::build_cfg_value_set_closed(BOOT_BANK, boot_bytes, boot_va_start, &boot_roots);
    let mut boot_outgoing = std::collections::BTreeSet::new();
    for block in &boot_closure.cfg.blocks {
        match &block.terminator {
            crate::cfg::BlockTerminator::Call { target, .. }
            | crate::cfg::BlockTerminator::Tail { target }
            | crate::cfg::BlockTerminator::UnconditionalBranch { target }
            | crate::cfg::BlockTerminator::Branch { target, .. }
            | crate::cfg::BlockTerminator::BranchLikely { target, .. } => {
                if target.is_multiple_of(4) && !(boot_va_start <= *target && *target < boot_va_end) {
                    boot_outgoing.insert(*target);
                }
            }
            crate::cfg::BlockTerminator::ResolvedIndirect {
                targets,
                via_call: true,
            } => {
                for &target in targets {
                    if target.is_multiple_of(4) && !(boot_va_start <= target && target < boot_va_end) {
                        boot_outgoing.insert(target);
                    }
                }
            }
            _ => {}
        }
    }

    let mut corroborated_records = 0usize;
    let mut any_boot_target_clean = false;
    for (record, delta_outcome) in admission
        .table
        .records
        .iter()
        .zip(&admission.region_deltas)
    {
        let Some((delta, va_start)) = *delta_outcome else {
            continue;
        };
        if va_start != slot_va || record.rom_start.wrapping_add(delta) != slot_va {
            continue;
        }
        let va_end = slot_va.checked_add(record.byte_len())?;
        let ov_phys = crate::hardware_address::direct_mapped_physical_span(slot_va, va_end)?;
        if ov_phys.start < boot_phys.end && boot_phys.start < ov_phys.end {
            return None;
        }
        let bytes = rom
            .bytes
            .get(record.rom_start as usize..record.rom_end as usize)?;
        if crate::overlay_regions::descriptor_mapping_corroborated_probe_allowing_lb_sb_j(
            bytes,
            record.rom_start,
            record.rom_end,
            slot_va,
        )
        .is_err()
        {
            return None;
        }
        corroborated_records += 1;
        for &target in boot_outgoing.range(slot_va..va_end) {
            let closure = crate::resolve::build_cfg_value_set_closed(
                "named_segment_probe",
                bytes,
                slot_va,
                &[target],
            );
            if boot_tail::cfg_blocks_decode_cleanly(&closure.cfg, bytes, slot_va) {
                any_boot_target_clean = true;
                break;
            }
        }
    }
    (corroborated_records >= 3 && any_boot_target_clean).then_some(slot_va)
}

pub fn scan_recovered_overlay_regions(
    rom: &NormalizedRom,
    recovery: &crate::overlay_regions::OverlayRecovery,
    table_name: &str,
    bank_name: &BankNamePattern,
    db: &mut FactDb,
) -> Vec<String> {
    assert!(
        !table_name.trim().is_empty(),
        "recovered overlay table name must not be empty"
    );

    let admitted: Vec<_> = recovery
        .admissions
        .iter()
        .filter(|admission| admission.admitted)
        .collect();
    let table_subject = format!("load-image-table:{table_name}");
    let selection = db.insert(Fact::Evidence {
        subject: BankAddr::new(
            table_name,
            admitted
                .first()
                .map_or(0, |admission| admission.table.table_rom_offset),
        ),
        note: format!(
            "ROM-only descriptor-family recovery: {} distinct candidate table(s), {} admitted by delta_vote",
            recovery.candidate_tables.len(),
            admitted.len()
        ),
    });

    if admitted.is_empty() {
        db.conclude(
            table_subject,
            ProofState::Open,
            vec![selection],
            "recovered_overlay_table_has_no_unique_admission",
        )
        .expect("first conclusion for recovered overlay table");
        return Vec::new();
    }

    // Several admitted tables are not automatically a contradiction. A
    // descriptor array split across ROM, or read at a stride alias (a 0x40
    // stride sees every other 0x20 record), yields fragments of ONE geometry.
    // The contradiction that matters is a source interval assigned two
    // different destinations, because only then do the tables disagree about
    // where bytes land. Measured across the corpus: Paper Mario's 18 admitted
    // tables cover 232 distinct sources with zero contradicting destinations,
    // as do Mario Party's 8 over 94 -- they fragment, they do not disagree.
    if let Some(conflict) = contradicting_destination(&admitted) {
        let note = db.insert(Fact::Evidence {
            subject: BankAddr::new(table_name, conflict.source_start),
            note: format!(
                "recovered overlay tables disagree: ROM [0x{:x},0x{:x}) is declared at both VA 0x{:08x} and 0x{:08x}",
                conflict.source_start, conflict.source_end, conflict.first_va, conflict.second_va,
            ),
        });
        db.conclude(
            table_subject,
            ProofState::Conflict,
            vec![selection, note],
            "recovered_overlay_tables_disagree_on_destination",
        )
        .expect("first conclusion for recovered overlay table");
        return Vec::new();
    }

    for admission in &admitted {
        assert_eq!(
            admission.table.records.len(),
            admission.region_deltas.len(),
            "overlay recovery must report one delta outcome per record"
        );
        assert_eq!(
            admission.mapped_regions as usize,
            admission
                .region_deltas
                .iter()
                .filter(|delta| delta.is_some())
                .count(),
            "overlay recovery mapped_regions must match its delta outcomes"
        );
    }

    // One record per distinct source interval, in deterministic source order.
    // Fragments and stride aliases repeat records; the destination-agreement
    // check above already proved every repeat declares the same VA, so the
    // first occurrence is the whole claim. Keeping the resolved delta means a
    // fragment that mapped a record is not lost to one that left it open.
    let merged = merge_admitted_overlay_records(&admitted);

    // When exactly one chaining table is admitted whose destination column is
    // provably a table of NUL-terminated ASCII segment-name pointers inside
    // resident `boot`, verify whether `delta_vote` independently converged on
    // one unique non-boot KSEG0 shared slot corroborated by clean CFG decode
    // and authoritative outgoing calls from `boot`.
    let named_shared_slot = match admitted.as_slice() {
        [only] => verified_named_segment_shared_slot(rom, db, only),
        _ => None,
    };

    let mut accepted_banks = Vec::new();
    let mut table_evidence = vec![selection];
    for (
        index,
        MergedOverlayRecord {
            record,
            delta_outcome,
            table,
            table_record_index,
        },
    ) in merged.iter().enumerate()
    {
        let (record, delta_outcome) = (record, delta_outcome);
        let index = index as u32;
        let bank = bank_name.name(index);
        let record_subject = load_image_table_record_subject(table_name, index);
        let Some(byte_len) = record.rom_end.checked_sub(record.rom_start) else {
            conclude_record_and_bank(
                db,
                &record_subject,
                Some(&bank),
                ProofState::Rejected,
                vec![selection],
                "recovered_overlay_record_inverted",
            );
            continue;
        };
        let descriptor_source_matches = u32::try_from(*table_record_index)
            .ok()
            .and_then(|record_idx| record_idx.checked_mul(table.record_stride))
            .and_then(|record_delta| table.table_rom_offset.checked_add(record_delta))
            .and_then(|base| {
                let raw_rom_start = rom.read_u32(
                    usize::try_from(base.checked_add(table.field_rom_start)?).ok()?,
                )?;
                let raw_rom_end = rom.read_u32(
                    usize::try_from(base.checked_add(table.field_rom_end)?).ok()?,
                )?;
                let normalized_rom_end = crate::overlay_regions::normalize_record_source_end(
                    raw_rom_start,
                    raw_rom_end,
                    table.source_end_field,
                )?;
                Some(raw_rom_start == record.rom_start && normalized_rom_end == record.rom_end)
            })
            .unwrap_or(false);
        let destination_end = record.vram_dest.checked_add(byte_len);
        let interval_valid = descriptor_source_matches
            && byte_len != 0
            && record.rom_end <= rom.len() as u32
            && record.rom_start.is_multiple_of(4)
            && record.rom_end.is_multiple_of(4)
            && record.vram_dest.is_multiple_of(4)
            && destination_end.is_some();
        let destination_end = destination_end.unwrap_or(record.vram_dest);

        let record_fact = db.insert(Fact::LoadImageTableRecord {
            table: table_name.to_string(),
            bank: Some(bank.clone()),
            table_space: RomAddressSpace::Physical,
            table_offset: table.table_rom_offset,
            index,
            source_space: MappingAddressSpace::PhysicalRom,
            source_start: record.rom_start,
            source_end: record.rom_end,
            destination_space: MappingAddressSpace::Vram,
            destination_start: record.vram_dest,
            destination_end,
        });
        let delta_note = match delta_outcome {
            Some((delta, va_start)) => {
                format!("delta=0x{delta:08x}, inferred VA=0x{va_start:08x}")
            }
            None => "delta_vote remained open".to_string(),
        };
        let provenance = db.insert(Fact::Evidence {
            subject: BankAddr::new(&bank, record.vram_dest),
            note: format!(
                "uniquely admitted ROM-only descriptor table at 0x{:x}, record {table_record_index}: ROM [0x{:x},0x{:x}) (source_end={}) -> normalized descriptor VA 0x{:08x} (field={}); {delta_note}",
                table.table_rom_offset,
                record.rom_start,
                record.rom_end,
                table.source_end_field.label(),
                record.vram_dest,
                table.destination_field.label(),
            ),
        });
        let mut evidence = vec![selection, record_fact, provenance];
        table_evidence.extend([record_fact, provenance]);

        if !interval_valid {
            conclude_record_and_bank(
                db,
                &record_subject,
                Some(&bank),
                ProofState::Rejected,
                evidence,
                "recovered_overlay_record_malformed",
            );
            continue;
        }

        let Some((delta, va_start)) = *delta_outcome else {
            conclude_record_and_bank(
                db,
                &record_subject,
                Some(&bank),
                ProofState::Open,
                evidence,
                "recovered_overlay_record_delta_open",
            );
            continue;
        };
        // The descriptor field the search read may not be the destination at
        // all. `enumerate_family_tables` assumes the AKI layout -- rom_start,
        // rom_end, vram_dest in three adjacent words -- and slides that triple
        // across the record. A family that stores its destination BEFORE
        // rom_start cannot be expressed that way, so the search settles on
        // whichever later word looks destination-like.
        //
        // Batman of the Future is that shape: the search reads word 7
        // (0x8022f2c0) while delta_vote independently infers word 3
        // (0x8022f280), a fixed 0x40 apart. Both are constant across every
        // record, so neither the search nor delta_vote can break the tie
        // alone -- delta_vote derives `delta` to reach its own answer.
        //
        // The loaded image itself breaks it. When the bytes at `rom_start`
        // open with a header declaring their own load address, that is
        // evidence from a third place, and it decides which field was real.
        let header_destination =
            declared_image_load_address(rom, RomOffset::new(record.rom_start), byte_len);
        let destination = match header_destination {
            Some(declared) if declared != record.vram_dest => {
                let note = db.insert(Fact::Evidence {
                    subject: BankAddr::new(&bank, record.rom_start),
                    note: format!(
                        "loaded image at ROM 0x{:x} declares load address 0x{declared:08x} in its own header, overriding the descriptor field's 0x{:08x}",
                        record.rom_start, record.vram_dest,
                    ),
                });
                evidence.push(note);
                declared
            }
            _ => match named_shared_slot {
                Some(slot_va) if va_start == slot_va && record.rom_start.wrapping_add(delta) == slot_va => {
                    let note = db.insert(Fact::Evidence {
                        subject: BankAddr::new(&bank, record.rom_start),
                        note: format!(
                            "chaining named-segment descriptor table carries ASCII name pointers in boot (0x{:08x}); >=3 sibling records independently won delta_vote at unique shared slot 0x{slot_va:08x} corroborated by resident boot outgoing transfers",
                            record.vram_dest,
                        ),
                    });
                    evidence.push(note);
                    slot_va
                }
                _ => record.vram_dest,
            },
        };
        if record.rom_start.wrapping_add(delta) != va_start || va_start != destination {
            conclude_record_and_bank(
                db,
                &record_subject,
                Some(&bank),
                ProofState::Conflict,
                evidence,
                "recovered_overlay_delta_conflicts_with_descriptor_destination",
            );
            continue;
        }
        let destination_end = destination
            .checked_add(byte_len)
            .unwrap_or(destination_end);

        let mapping = db.insert(Fact::RomMapping {
            bank: bank.clone(),
            rom_space: RomAddressSpace::Physical,
            rom_start: record.rom_start,
            rom_end: record.rom_end,
            va_start,
            va_end: destination_end,
        });
        evidence.push(mapping);
        db.conclude(
            &record_subject,
            ProofState::Proven,
            evidence.clone(),
            "unique_recovered_overlay_record_with_matching_delta_and_destination",
        )
        .expect("first conclusion for recovered overlay record");
        db.conclude(
            format!("bank:{bank}"),
            ProofState::Proven,
            evidence,
            "unique_recovered_overlay_record_with_matching_delta_and_destination",
        )
        .expect("first conclusion for recovered overlay bank");
        surface_mapping_conflicts(db, record_fact);
        if db
            .conclusion(&format!("bank:{bank}"))
            .is_some_and(|conclusion| conclusion.state == ProofState::Proven)
        {
            accepted_banks.push(bank);
        }
    }

    db.conclude(
        table_subject,
        ProofState::Proven,
        table_evidence,
        "unique_recovered_overlay_table_admission",
    )
    .expect("first conclusion for recovered overlay table");
    accepted_banks
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializedRomRange {
    pub bytes: Vec<u8>,
    pub backing_evidence: Vec<usize>,
}

/// Errors materializing a physical-ROM or VROM interval, or decoding the
/// Yaz0 stream backing a compressed file.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RomMaterializationError {
    #[error("empty or inverted range [0x{start:x},0x{end:x})")]
    EmptyOrInvertedRange { start: u32, end: u32 },
    #[error(
        "physical ROM range [0x{start:x},0x{end:x}) exceeds normalized ROM length 0x{rom_len:x}"
    )]
    PhysicalRangeExceedsRomLength { start: u32, end: u32, rom_len: usize },
    #[error(
        "VROM range [0x{start:x},0x{end:x}) has {matches} proven physical file mappings; expected exactly one"
    )]
    AmbiguousFileMapping { start: u32, end: u32, matches: usize },
    #[error(
        "file backing [0x{physical_start:x},0x{physical_end:x}) exceeds normalized ROM length 0x{rom_len:x}"
    )]
    FileBackingExceedsRomLength {
        physical_start: u32,
        physical_end: u32,
        rom_len: usize,
    },
    #[error("proven VROM file mapping is inverted")]
    InvertedVromFileMapping,
    #[error("decoded VROM file length exceeds usize")]
    DecodedLengthExceedsUsize,
    #[error(
        "decoded VROM file length {expected_len} exceeds transient limit {max_decoded_vrom_file_bytes}"
    )]
    DecodedLengthExceedsLimit {
        expected_len: usize,
        max_decoded_vrom_file_bytes: usize,
    },
    #[error(
        "non-Yaz0 file backing length 0x{physical_len:x} does not match VROM length 0x{expected_len:x}"
    )]
    NonYaz0LengthMismatch {
        physical_len: usize,
        expected_len: usize,
    },
    #[error("missing or truncated Yaz0 header")]
    Yaz0HeaderMissingOrTruncated,
    #[error(
        "Yaz0 output length 0x{declared:x} does not match expected VROM length 0x{expected_len:x}"
    )]
    Yaz0DeclaredLengthMismatch { declared: usize, expected_len: usize },
    #[error("Yaz0 stream ended before next control byte")]
    Yaz0StreamEndedBeforeControlByte,
    #[error("Yaz0 literal exceeds input")]
    Yaz0LiteralExceedsInput,
    #[error("Yaz0 back-reference exceeds input")]
    Yaz0BackReferenceExceedsInput,
    #[error("Yaz0 back-reference precedes output start")]
    Yaz0BackReferencePrecedesOutputStart,
    #[error("Yaz0 extended length exceeds input")]
    Yaz0ExtendedLengthExceedsInput,
}

/// Materialize a physical-ROM or VROM interval. VROM bytes are accepted only
/// through exactly one proven file-table record; compressed files must carry
/// a valid Yaz0 stream whose declared output length matches that record.
pub fn materialize_rom_range(
    rom: &NormalizedRom,
    db: &FactDb,
    space: RomAddressSpace,
    start: u32,
    end: u32,
) -> Result<MaterializedRomRange, RomMaterializationError> {
    materialize_rom_range_bounded(
        rom,
        db,
        space,
        start,
        end,
        crate::file_table::DEFAULT_MAX_DECODED_VROM_FILE_BYTES,
    )
}

/// Materialize a ROM interval while bounding the complete decoded VROM file
/// that may be allocated to serve a smaller requested slice.
pub fn materialize_rom_range_bounded(
    rom: &NormalizedRom,
    db: &FactDb,
    space: RomAddressSpace,
    start: u32,
    end: u32,
    max_decoded_vrom_file_bytes: usize,
) -> Result<MaterializedRomRange, RomMaterializationError> {
    if end <= start {
        return Err(RomMaterializationError::EmptyOrInvertedRange { start, end });
    }
    if space == RomAddressSpace::Physical {
        let bytes = rom
            .bytes
            .get(start as usize..end as usize)
            .ok_or(RomMaterializationError::PhysicalRangeExceedsRomLength {
                start,
                end,
                rom_len: rom.len(),
            })?
            .to_vec();
        return Ok(MaterializedRomRange {
            bytes,
            backing_evidence: vec![],
        });
    }

    let mut matches = Vec::new();
    for (fact_index, fact) in db.proven_vrom_file_mappings() {
        let Fact::LoadImageTableRecord {
            source_start,
            source_end,
            destination_start,
            destination_end,
            ..
        } = fact
        else {
            unreachable!("proven_vrom_file_mappings returned another fact kind")
        };
        if start >= *source_start && end <= *source_end {
            matches.push((
                fact_index,
                *source_start,
                *source_end,
                *destination_start,
                *destination_end,
            ));
        }
    }
    if matches.len() != 1 {
        return Err(RomMaterializationError::AmbiguousFileMapping {
            start,
            end,
            matches: matches.len(),
        });
    }
    let (fact_index, vrom_start, vrom_end, physical_start, physical_end) = matches[0];
    let physical = rom
        .bytes
        .get(physical_start as usize..physical_end as usize)
        .ok_or(RomMaterializationError::FileBackingExceedsRomLength {
            physical_start,
            physical_end,
            rom_len: rom.len(),
        })?;
    let expected_len = usize::try_from(
        vrom_end
            .checked_sub(vrom_start)
            .ok_or(RomMaterializationError::InvertedVromFileMapping)?,
    )
    .map_err(|_| RomMaterializationError::DecodedLengthExceedsUsize)?;
    if expected_len > max_decoded_vrom_file_bytes {
        return Err(RomMaterializationError::DecodedLengthExceedsLimit {
            expected_len,
            max_decoded_vrom_file_bytes,
        });
    }
    let file = if physical.starts_with(b"Yaz0") {
        decompress_yaz0(physical, expected_len)?
    } else {
        if physical.len() != expected_len {
            return Err(RomMaterializationError::NonYaz0LengthMismatch {
                physical_len: physical.len(),
                expected_len,
            });
        }
        physical.to_vec()
    };
    let relative_start = (start - vrom_start) as usize;
    let relative_end = (end - vrom_start) as usize;
    Ok(MaterializedRomRange {
        bytes: file[relative_start..relative_end].to_vec(),
        backing_evidence: vec![fact_index],
    })
}

/// Scan explicitly supplied table shapes in deterministic dependency order:
/// physical tables first (normally the VROM file table), then tables stored
/// inside VROM files. Every parseable record becomes typed evidence and a
/// proof-state conclusion; malformed, unbacked, or conflicting records remain
/// visible instead of being dropped.
pub fn scan_load_image_tables(
    rom: &NormalizedRom,
    inputs: &[LoadImageTableInput],
    db: &mut FactDb,
) -> Vec<String> {
    scan_load_image_tables_bounded(
        rom,
        inputs,
        db,
        crate::file_table::DEFAULT_MAX_DECODED_VROM_FILE_BYTES,
    )
}

/// Scan load-image tables while bounding every complete decoded VROM file
/// used for a virtual table or load image.
pub fn scan_load_image_tables_bounded(
    rom: &NormalizedRom,
    inputs: &[LoadImageTableInput],
    db: &mut FactDb,
    max_decoded_vrom_file_bytes: usize,
) -> Vec<String> {
    let mut ordered: Vec<_> = inputs.iter().collect();
    ordered.sort_by_key(|input| {
        (
            input.shape.location.space == RomAddressSpace::Virtual,
            input.name.as_str(),
        )
    });
    let mut accepted_banks = Vec::new();

    for input in ordered {
        let shape = input.shape;
        let max_field = [
            shape.source.field_start,
            shape.source.field_end,
            shape.destination.field_start,
            match shape.destination.end {
                DestinationEnd::Field(field) | DestinationEnd::FieldOrSourceLength(field) => field,
                DestinationEnd::SourceLength => shape.destination.field_start,
            },
        ]
        .into_iter()
        .max()
        .unwrap();
        let table_len = shape
            .record_count
            .saturating_sub(1)
            .saturating_mul(shape.record_stride)
            .saturating_add(max_field)
            .saturating_add(4);
        let table_end = shape.location.offset.saturating_add(table_len);
        let table_bytes = match materialize_rom_range_bounded(
            rom,
            db,
            shape.location.space,
            shape.location.offset,
            table_end,
            max_decoded_vrom_file_bytes,
        ) {
            Ok(materialized) => materialized,
            Err(error) => {
                let evidence = db.insert(Fact::Evidence {
                    subject: crate::facts::BankAddr::new(&input.name, shape.location.offset),
                    note: format!("table bytes unavailable: {error}"),
                });
                db.conclude(
                    format!("load-image-table:{}", input.name),
                    ProofState::Open,
                    vec![evidence],
                    "load_image_table_bytes_unavailable",
                )
                .expect("first conclusion for this table");
                continue;
            }
        };

        for index in 0..shape.record_count {
            let record_subject = load_image_table_record_subject(&input.name, index);
            let base = (index * shape.record_stride) as usize;
            let read = |field: u32| -> Option<u32> {
                let start = base.checked_add(field as usize)?;
                let bytes = table_bytes.bytes.get(start..start + 4)?;
                Some(u32::from_be_bytes(bytes.try_into().unwrap()))
            };
            let Some(source_start) = read(shape.source.field_start) else {
                db.conclude(
                    &record_subject,
                    ProofState::Open,
                    table_bytes.backing_evidence.clone(),
                    "load_image_table_record_out_of_bounds",
                )
                .expect("first conclusion for this record");
                continue;
            };
            let Some(source_end) = read(shape.source.field_end) else {
                db.conclude(
                    &record_subject,
                    ProofState::Open,
                    table_bytes.backing_evidence.clone(),
                    "load_image_table_record_out_of_bounds",
                )
                .expect("first conclusion for this record");
                continue;
            };
            let Some(destination_start) = read(shape.destination.field_start) else {
                db.conclude(
                    &record_subject,
                    ProofState::Open,
                    table_bytes.backing_evidence.clone(),
                    "load_image_table_record_out_of_bounds",
                )
                .expect("first conclusion for this record");
                continue;
            };
            let source_len = source_end.saturating_sub(source_start);
            let destination_end = match shape.destination.end {
                DestinationEnd::Field(field) => read(field),
                DestinationEnd::SourceLength => destination_start.checked_add(source_len),
                DestinationEnd::FieldOrSourceLength(field) => read(field).and_then(|value| {
                    if value == 0 {
                        destination_start.checked_add(source_len)
                    } else {
                        Some(value)
                    }
                }),
            };
            let Some(destination_end) = destination_end else {
                db.conclude(
                    &record_subject,
                    ProofState::Open,
                    table_bytes.backing_evidence.clone(),
                    "load_image_table_destination_end_unavailable",
                )
                .expect("first conclusion for this record");
                continue;
            };
            let bank = input.bank_name.as_ref().map(|pattern| pattern.name(index));
            let source_space = match shape.source.space {
                RomAddressSpace::Physical => MappingAddressSpace::PhysicalRom,
                RomAddressSpace::Virtual => MappingAddressSpace::VirtualRom,
            };
            let destination_space = match shape.destination.space {
                DestinationSpace::PhysicalRom => MappingAddressSpace::PhysicalRom,
                DestinationSpace::Vram => MappingAddressSpace::Vram,
            };
            let record = db.insert(Fact::LoadImageTableRecord {
                table: input.name.to_string(),
                bank: bank.clone(),
                table_space: shape.location.space,
                table_offset: shape.location.offset,
                index,
                source_space,
                source_start,
                source_end,
                destination_space,
                destination_start,
                destination_end,
            });
            let mut evidence = table_bytes.backing_evidence.clone();
            evidence.push(record);

            let interval_well_formed = source_end > source_start
                && destination_end > destination_start
                && destination_start != 0;
            if !interval_well_formed {
                conclude_record_and_bank(
                    db,
                    &record_subject,
                    bank.as_deref(),
                    ProofState::Rejected,
                    evidence,
                    "load_image_table_record_malformed",
                );
                continue;
            }

            let destination_len = destination_end - destination_start;
            if shape.destination.space == DestinationSpace::Vram && destination_len < source_len {
                conclude_record_and_bank(
                    db,
                    &record_subject,
                    bank.as_deref(),
                    ProofState::Conflict,
                    evidence,
                    "load_image_destination_shorter_than_source",
                );
                continue;
            }

            let backing: Result<Vec<usize>, String> = match (
                shape.source.space,
                shape.destination.space,
            ) {
                (RomAddressSpace::Virtual, DestinationSpace::PhysicalRom) => {
                    validate_file_record(rom, source_len, destination_start, destination_end)
                        .map(|()| vec![])
                        .map_err(|error| error.to_string())
                }
                (_, DestinationSpace::Vram) => materialize_rom_range_bounded(
                    rom,
                    db,
                    shape.source.space,
                    source_start,
                    source_end,
                    max_decoded_vrom_file_bytes,
                )
                .map(|materialized| materialized.backing_evidence)
                .map_err(|error| error.to_string()),
                (RomAddressSpace::Physical, DestinationSpace::PhysicalRom) => Err(
                    "physical-ROM to physical-ROM table is not a load-image/file mapping".into(),
                ),
            };
            let backing = match backing {
                Ok(backing) => backing,
                Err(error) => {
                    let unavailable = db.insert(Fact::Evidence {
                        subject: crate::facts::BankAddr::new(
                            bank.as_deref().unwrap_or(&input.name),
                            source_start,
                        ),
                        note: format!(
                            "{} record {index} source [0x{source_start:x},0x{source_end:x}) unavailable: {error}",
                            input.name
                        ),
                    });
                    evidence.push(unavailable);
                    conclude_record_and_bank(
                        db,
                        &record_subject,
                        bank.as_deref(),
                        ProofState::Open,
                        evidence,
                        "load_image_source_bytes_unavailable",
                    );
                    continue;
                }
            };
            evidence.extend(backing);

            if shape.destination.space == DestinationSpace::Vram {
                let Some(bank) = bank.clone() else {
                    db.conclude(
                        &record_subject,
                        ProofState::Open,
                        evidence,
                        "load_image_table_missing_bank_namer",
                    )
                    .expect("first conclusion for this record");
                    continue;
                };
                let mapping = db.insert(Fact::RomMapping {
                    bank: bank.clone(),
                    rom_space: shape.source.space,
                    rom_start: source_start,
                    rom_end: source_end,
                    va_start: destination_start,
                    va_end: destination_end,
                });
                evidence.push(mapping);
                db.conclude(
                    &record_subject,
                    ProofState::Proven,
                    evidence.clone(),
                    "load_image_table_self_consistent_record",
                )
                .expect("first conclusion for this record");
                db.conclude(
                    format!("bank:{bank}"),
                    ProofState::Proven,
                    evidence,
                    "load_image_table_self_consistent_record",
                )
                .expect("first conclusion for this bank");
                accepted_banks.push(bank);
            } else {
                db.conclude(
                    &record_subject,
                    ProofState::Proven,
                    evidence,
                    "vrom_file_table_self_consistent_record",
                )
                .expect("first conclusion for this record");
            }

            surface_mapping_conflicts(db, record);
        }
    }

    accepted_banks.retain(|bank| {
        db.conclusion(&format!("bank:{bank}"))
            .is_some_and(|conclusion| conclusion.state == ProofState::Proven)
    });
    accepted_banks
}

fn conclude_record_and_bank(
    db: &mut FactDb,
    record_subject: &str,
    bank: Option<&str>,
    state: ProofState,
    evidence: Vec<usize>,
    rule: &str,
) {
    db.conclude(record_subject, state, evidence.clone(), rule)
        .expect("first conclusion for this record");
    if let Some(bank) = bank {
        db.conclude(format!("bank:{bank}"), state, evidence, rule)
            .expect("first conclusion for this bank");
    }
}

/// Errors validating that a physical file interval is consistent with its
/// declared VROM length, independent of full materialization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FileRecordValidationError {
    #[error("physical file interval is outside normalized ROM")]
    OutsideNormalizedRom,
    #[error("truncated Yaz0 header")]
    TruncatedYaz0Header,
    #[error("Yaz0 declared size does not match VROM interval")]
    Yaz0DeclaredSizeMismatch,
    #[error("uncompressed physical and VROM lengths differ")]
    UncompressedLengthMismatch,
}

fn validate_file_record(
    rom: &NormalizedRom,
    vrom_len: u32,
    physical_start: u32,
    physical_end: u32,
) -> Result<(), FileRecordValidationError> {
    let physical = rom
        .bytes
        .get(physical_start as usize..physical_end as usize)
        .ok_or(FileRecordValidationError::OutsideNormalizedRom)?;
    if physical.starts_with(b"Yaz0") {
        let declared = physical
            .get(4..8)
            .map(|bytes| u32::from_be_bytes(bytes.try_into().unwrap()))
            .ok_or(FileRecordValidationError::TruncatedYaz0Header)?;
        if declared != vrom_len {
            return Err(FileRecordValidationError::Yaz0DeclaredSizeMismatch);
        }
    } else if physical.len() != vrom_len as usize {
        return Err(FileRecordValidationError::UncompressedLengthMismatch);
    }
    Ok(())
}

fn surface_mapping_conflicts(db: &mut FactDb, new_index: usize) {
    let Fact::LoadImageTableRecord {
        table: new_table,
        bank: new_bank,
        index: new_record,
        source_space: new_source_space,
        source_start: new_source_start,
        source_end: new_source_end,
        destination_space: new_destination_space,
        destination_start: new_destination_start,
        destination_end: new_destination_end,
        ..
    } = &db.facts()[new_index]
    else {
        unreachable!()
    };
    let new_values = (
        new_table.clone(),
        new_bank.clone(),
        *new_record,
        *new_source_space,
        *new_source_start,
        *new_source_end,
        *new_destination_space,
        *new_destination_start,
        *new_destination_end,
    );
    let mut conflicts = Vec::new();
    for (old_index, fact) in db.facts()[..new_index].iter().enumerate() {
        let Fact::LoadImageTableRecord {
            table,
            bank,
            index,
            source_space,
            source_start,
            source_end,
            destination_space,
            destination_start,
            destination_end,
            ..
        } = fact
        else {
            continue;
        };
        if !db
            .conclusion(&load_image_table_record_subject(table, *index))
            .is_some_and(|conclusion| {
                matches!(conclusion.state, ProofState::Proven | ProofState::Conflict)
            })
        {
            continue;
        }
        let exact = *source_space == new_values.3
            && *source_start == new_values.4
            && *source_end == new_values.5
            && *destination_space == new_values.6
            && *destination_start == new_values.7
            && *destination_end == new_values.8;
        if exact || *source_space != new_values.3 || *destination_space != new_values.6 {
            continue;
        }
        let source_overlap = *source_start < new_values.5 && new_values.4 < *source_end;
        let destination_overlap =
            *destination_start < new_values.8 && new_values.7 < *destination_end;
        let conflicts_here = if *destination_space == MappingAddressSpace::PhysicalRom {
            source_overlap
        } else {
            source_overlap && destination_overlap
        };
        if conflicts_here {
            conflicts.push((old_index, table.clone(), bank.clone(), *index));
        }
    }

    for (old_index, old_table, old_bank, old_record) in conflicts {
        let evidence = vec![old_index, new_index];
        db.conclude(
            load_image_table_record_subject(&old_table, old_record),
            ProofState::Conflict,
            evidence.clone(),
            "overlapping_load_image_table_records",
        )
        .expect("proven record may transition to conflict");
        db.conclude(
            load_image_table_record_subject(&new_values.0, new_values.2),
            ProofState::Conflict,
            evidence.clone(),
            "overlapping_load_image_table_records",
        )
        .expect("proven record may transition to conflict");
        for bank in [old_bank.as_deref(), new_values.1.as_deref()]
            .into_iter()
            .flatten()
        {
            db.conclude(
                format!("bank:{bank}"),
                ProofState::Conflict,
                evidence.clone(),
                "overlapping_load_image_table_records",
            )
            .expect("proven bank may transition to conflict");
        }
    }
}

/// Decode the bounded Yaz0 stream shape implemented by the allowed
/// N64Recomp-generated `Yaz0_DecompressImpl` C used for the gate profile.
/// Input and output reads are checked here because discovery must surface a
/// malformed backing file rather than inheriting the game's trusted-input
/// assumptions.
fn decompress_yaz0(
    input: &[u8],
    expected_len: usize,
) -> Result<Vec<u8>, RomMaterializationError> {
    if input.len() < 16 || &input[..4] != b"Yaz0" {
        return Err(RomMaterializationError::Yaz0HeaderMissingOrTruncated);
    }
    let declared = u32::from_be_bytes(input[4..8].try_into().unwrap()) as usize;
    if declared != expected_len {
        return Err(RomMaterializationError::Yaz0DeclaredLengthMismatch {
            declared,
            expected_len,
        });
    }
    let mut source = 16usize;
    let mut output = Vec::with_capacity(expected_len);
    let mut control = 0u8;
    let mut bits_left = 0u8;
    while output.len() < expected_len {
        if bits_left == 0 {
            control = *input
                .get(source)
                .ok_or(RomMaterializationError::Yaz0StreamEndedBeforeControlByte)?;
            source += 1;
            bits_left = 8;
        }
        if control & 0x80 != 0 {
            output.push(
                *input
                    .get(source)
                    .ok_or(RomMaterializationError::Yaz0LiteralExceedsInput)?,
            );
            source += 1;
        } else {
            let first = *input
                .get(source)
                .ok_or(RomMaterializationError::Yaz0BackReferenceExceedsInput)?;
            let second = *input
                .get(source + 1)
                .ok_or(RomMaterializationError::Yaz0BackReferenceExceedsInput)?;
            source += 2;
            let distance = (((first & 0x0f) as usize) << 8) | second as usize;
            if distance >= output.len() {
                return Err(RomMaterializationError::Yaz0BackReferencePrecedesOutputStart);
            }
            let mut length = (first >> 4) as usize;
            if length == 0 {
                length = *input
                    .get(source)
                    .ok_or(RomMaterializationError::Yaz0ExtendedLengthExceedsInput)?
                    as usize
                    + 0x12;
                source += 1;
            } else {
                length += 2;
            }
            let copy_start = output.len() - distance - 1;
            for offset in 0..length {
                if output.len() == expected_len {
                    break;
                }
                let byte = output[copy_start + offset];
                output.push(byte);
            }
        }
        control <<= 1;
        bits_left -= 1;
    }
    Ok(output)
}

pub(crate) mod boot_tail;
pub use boot_tail::{
    validate_resident_boot_overwrites, validate_resident_boot_prefix_trim,
    validate_resident_boot_prefix_trim_with_overwrites, validate_static_boot_tail_trim,
    validate_static_boot_tail_trim_with_rom_spans, BootRomSpan, BootTailTrimRefusal, OverlaySlice,
    ResidentBootPrefixCheck,
};

mod boot_pi_dma;
pub(crate) use boot_pi_dma::recover_finite_pi;
pub use boot_pi_dma::{
    diagnose_boot_pi_dma_pairs, scan_boot_pi_dma_banks, scan_boot_pi_dma_banks_with_tail_overlays,
    scan_supplementary_boot_pi_dma_banks, BootPiDmaPairs, BootPiDmaReport, BootPiDmaTailOverlays,
};

mod boot_tlb_alias;
pub use boot_tlb_alias::{scan_boot_tlb_alias_banks, BootTlbAliasReport};

mod request_dma;
pub use request_dma::*;

#[cfg(test)]
mod tests;

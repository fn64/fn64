//! Versioned, content-bound Recompiler Pack for function-independent blocks.
//!
//! The portable pack contains identities, geometry, terminators, and hashes,
//! never ROM words. Materialization re-verifies the normalized ROM, any
//! evaluator receipt, and each block digest before exposing instruction words
//! to a code generator.

use crate::block_proof::{BlockAssessment, InstalledCodeBlock, ReachableCodeBlock};
use crate::cfg::BlockTerminator;
use crate::cfg::WordClass;
use crate::facts::{BankBackingSpanV1, FactDb, RomAddressSpace};
use crate::materialized_image::{
    materialize_backing_span_v1, MaterializedBackingFactsRequirementV1,
    MaterializedBackingSpanCacheV1, MaterializedBackingSpanErrorV1, MaterializedImageErrorV1,
    MaterializedImageLimitsV1,
};
use crate::snapshot::{
    ProgramSnapshotV1, ValidatedComposedSnapshotsV2, PROGRAM_SNAPSHOT_SCHEMA_V6,
};
use crate::NormalizedRom;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

pub const BLOCK_PACK_SCHEMA_V1: u32 = 1;
/// V2 adds a per-block `rom_space`, so a pack can carry VROM (DMA-loaded,
/// possibly compressed) blocks alongside physically-resident ones. A V1 pack
/// deserializes with `rom_space = Physical`, which is exactly what it meant,
/// so existing packs stay readable and keep their meaning.
pub const BLOCK_PACK_SCHEMA_V2: u32 = 2;
/// V3 replaces flat ROM coordinates with a tagged affine-ROM or evaluated
/// output span. No decoded bytes enter the portable wire.
pub const BLOCK_PACK_SCHEMA_V3: u32 = 3;

fn default_rom_space() -> crate::facts::RomAddressSpace {
    crate::facts::RomAddressSpace::Physical
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PackedBlockV1 {
    pub start_va: u32,
    pub end_va: u32,
    pub backing: BankBackingSpanV1,
    pub bytes_sha256: String,
    pub terminator: crate::cfg::BlockTerminator,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PackedBlockV3Wire {
    start_va: u32,
    end_va: u32,
    backing: BankBackingSpanV1,
    bytes_sha256: String,
    terminator: crate::cfg::BlockTerminator,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PackedBlockLegacyWire {
    start_va: u32,
    end_va: u32,
    #[serde(default = "default_rom_space")]
    rom_space: RomAddressSpace,
    rom_start: u32,
    rom_end: u32,
    bytes_sha256: String,
    terminator: crate::cfg::BlockTerminator,
}

impl<'de> Deserialize<'de> for PackedBlockV1 {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wire {
            V3(PackedBlockV3Wire),
            Legacy(PackedBlockLegacyWire),
        }

        Ok(match Wire::deserialize(deserializer)? {
            Wire::V3(wire) => Self {
                start_va: wire.start_va,
                end_va: wire.end_va,
                backing: wire.backing,
                bytes_sha256: wire.bytes_sha256,
                terminator: wire.terminator,
            },
            Wire::Legacy(wire) => Self {
                start_va: wire.start_va,
                end_va: wire.end_va,
                backing: BankBackingSpanV1::RomAffine {
                    rom_space: wire.rom_space,
                    rom_start: wire.rom_start,
                    rom_end: wire.rom_end,
                },
                bytes_sha256: wire.bytes_sha256,
                terminator: wire.terminator,
            },
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackedBankV1 {
    pub bank: String,
    pub bank_id: u64,
    pub blocks: Vec<PackedBlockV1>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlockPackV1 {
    pub schema_version: u32,
    pub normalized_rom_sha256: String,
    pub banks: Vec<PackedBankV1>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializedPackedBlock {
    pub start_va: u32,
    pub words: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializedPackedBank {
    pub bank: String,
    pub bank_id: u64,
    pub blocks: Vec<MaterializedPackedBlock>,
}

/// Measured effect of adding one exact trace generation's executed words to a
/// materialized sparse bank.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObservedExecutionAugmentReport {
    pub observed_words: usize,
    pub required_delay_slot_words: usize,
    pub newly_admitted_words: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{self:?}")]
pub enum ObservedExecutionAugmentError {
    RomIdentityMismatch,
    TraceNotCompleted,
    BankNameMismatch { packed: String, observed: String },
    MappingAddressOverflow,
    ObservedPcOutsideMapping { pc: u32, va_start: u32, va_end: u32 },
    RomWordOutsideImage { pc: u32, rom_offset: u32 },
    ExistingWordMismatch { pc: u32, packed: u32, observed: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{self:?}")]
pub enum BlockPackError {
    UnsupportedSchema {
        expected: u32,
        actual: u32,
    },
    UnsupportedSnapshotSchema {
        expected: u32,
        actual: u32,
    },
    ValidatedSnapshotIndexOutsideComposition {
        index: usize,
        count: usize,
    },
    LegacySchemaVirtualBacking {
        bank: String,
        start_va: u32,
    },
    LegacySchemaMaterializedBacking {
        schema_version: u32,
        bank: String,
        start_va: u32,
    },
    RomIdentityMismatch,
    NoProvenBlocks {
        bank: String,
    },
    NonPhysicalBacking {
        bank: String,
        start_va: u32,
    },
    InvalidGeometry {
        bank: String,
        start_va: u32,
    },
    OverlappingBlocks {
        bank: String,
        left: u32,
        right: u32,
    },
    DuplicateBankId {
        bank: String,
        bank_id: u64,
    },
    RomRangeOutsideImage {
        bank: String,
        rom_start: u32,
        rom_end: u32,
    },
    BackingSpanLimitExceeded {
        bank: String,
        start_va: u32,
        bytes: usize,
        limit: usize,
    },
    BlockDigestMismatch {
        bank: String,
        start_va: u32,
    },
    /// A VROM-backed block cannot be re-verified without the file-table facts
    /// that resolve it. Callers holding a `FactDb` should use
    /// [`materialize_block_pack_with_facts`].
    VromRequiresFacts {
        bank: String,
        start_va: u32,
    },
    MaterializedRequiresFacts {
        bank: String,
        start_va: u32,
    },
    MissingEvaluatedImageReceipt {
        bank: String,
        start_va: u32,
        receipt_sha256: String,
    },
    AmbiguousEvaluatedImageReceipt {
        bank: String,
        start_va: u32,
        receipt_sha256: String,
        count: usize,
    },
    EvaluatedImageRederivation {
        bank: String,
        start_va: u32,
        receipt_sha256: String,
        error: MaterializedImageErrorV1,
    },
}

/// Explicit host policy needed to turn a portable pack into an executable
/// generated-source artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockProgramSourceConfig {
    pub entry: fn64_cpu_runtime::ExecutionKey,
    pub instruction_budget: fn64_cpu_runtime::InstructionBudget,
    pub link_calls: fn64_cpu_runtime_codegen::LinkCallLowering<'static>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BlockProgramSourceError {
    #[error("block pack: {0}")]
    Pack(BlockPackError),
    #[error("materialized bank {bank:?} is invalid: {error}")]
    InvalidBank {
        bank: String,
        error: fn64_cpu_runtime::BankError,
    },
    #[error("block pack repeats executable identity {bank}")]
    DuplicateBankId {
        bank: fn64_cpu_runtime::BankId,
    },
    #[error("declared block-program entry is not admitted: {0}")]
    EntryFault(fn64_cpu_runtime::CpuFault),
    #[error("block program has {count} banks, exceeding the u32 resolver ambiguity wire")]
    TooManyBanks {
        count: usize,
    },
}

impl From<BlockPackError> for BlockProgramSourceError {
    fn from(error: BlockPackError) -> Self {
        Self::Pack(error)
    }
}

/// Emit a diagnostic/interchange pack from an inspectable snapshot.
///
/// This compatibility API does not carry execution authority: callers can
/// construct or deserialize `ProgramSnapshotV1`. Current execution gates must
/// use [`emit_validated_block_pack_v3`], whose opaque composition wrapper can
/// only come from the byte-verifying snapshot pipeline. The historical Rust
/// function name is retained, but a V6 snapshot always emits a V3 pack.
pub fn emit_block_pack_v1(
    snapshot: &ProgramSnapshotV1,
    rom: &NormalizedRom,
) -> Result<BlockPackV1, BlockPackError> {
    let mut cache = MaterializedBackingSpanCacheV1::default();
    emit_block_pack_from_snapshot(snapshot, rom, &mut cache)
}

/// Historical name retained for callers while the pack wire advances to V3.
/// A V6 composition always emits a V3 pack.
pub fn emit_validated_block_pack_v2(
    composition: &ValidatedComposedSnapshotsV2,
    snapshot_index: usize,
    rom: &NormalizedRom,
) -> Result<BlockPackV1, BlockPackError> {
    emit_validated_block_pack_v3(composition, snapshot_index, rom)
}

/// Emit one authoritative V3 pack from an exact member of a move-only,
/// byte-verified composition.
pub fn emit_validated_block_pack_v3(
    composition: &ValidatedComposedSnapshotsV2,
    snapshot_index: usize,
    rom: &NormalizedRom,
) -> Result<BlockPackV1, BlockPackError> {
    let mut cache = MaterializedBackingSpanCacheV1::default();
    emit_validated_block_pack_v3_with_cache(composition, snapshot_index, rom, &mut cache)
}

/// Variant of [`emit_validated_block_pack_v3`] that reuses an operation-local
/// [`MaterializedBackingSpanCacheV1`] across multiple snapshots of one
/// composition without weakening per-snapshot verification.
pub fn emit_validated_block_pack_v3_with_cache(
    composition: &ValidatedComposedSnapshotsV2,
    snapshot_index: usize,
    rom: &NormalizedRom,
    materialized_cache: &mut MaterializedBackingSpanCacheV1,
) -> Result<BlockPackV1, BlockPackError> {
    let snapshot = composition.snapshot(snapshot_index).ok_or(
        BlockPackError::ValidatedSnapshotIndexOutsideComposition {
            index: snapshot_index,
            count: composition.snapshots().len(),
        },
    )?;
    emit_block_pack_from_snapshot(snapshot, rom, materialized_cache)
}

fn emit_block_pack_from_snapshot(
    snapshot: &ProgramSnapshotV1,
    rom: &NormalizedRom,
    materialized_cache: &mut MaterializedBackingSpanCacheV1,
) -> Result<BlockPackV1, BlockPackError> {
    if snapshot.schema_version != PROGRAM_SNAPSHOT_SCHEMA_V6 {
        return Err(BlockPackError::UnsupportedSnapshotSchema {
            expected: PROGRAM_SNAPSHOT_SCHEMA_V6,
            actual: snapshot.schema_version,
        });
    }
    if snapshot.normalized_rom_sha256 != rom.sha256 {
        return Err(BlockPackError::RomIdentityMismatch);
    }
    let mut banks = Vec::with_capacity(snapshot.banks.len());
    let mut bank_ids = BTreeSet::new();
    for bank_snapshot in &snapshot.banks {
        let bank = &bank_snapshot.input.bank;
        // Emission admits both claims. A `Proven` block is reachable from an
        // authoritative root; an `Installed` block is proven-installed code
        // whose entry no proven fact names (an overlay image the descriptor
        // table proves is DMA'd in). Both are byte-identical proven code with
        // a sound terminator and unique proven backing, which is everything
        // emission itself requires -- the distinction is what the metadata
        // claims about reachability, and it is preserved in `block_proof`'s
        // own assessments and counters rather than erased here.
        let mut proven: Vec<&ReachableCodeBlock> = Vec::new();
        let mut installed: Vec<&InstalledCodeBlock> = Vec::new();
        let mut dropped_unpredictable_delay = 0usize;
        for assessment in &bank_snapshot.block_proof.assessments {
            match assessment {
                BlockAssessment::Proven { block } => proven.push(block),
                BlockAssessment::Installed { block, .. } => {
                    if installed_block_has_control_in_delay_slot(
                        block,
                        rom,
                        &snapshot.facts,
                        MaterializedImageLimitsV1::default(),
                        materialized_cache,
                    )? {
                        dropped_unpredictable_delay += 1;
                    } else {
                        installed.push(block);
                    }
                }
                BlockAssessment::Candidate { .. } => {}
            }
        }
        if dropped_unpredictable_delay != 0 {
            eprintln!(
                "block_pack: {bank}: dropped {dropped_unpredictable_delay} installed block(s) with control transfer in delay slot"
            );
        }
        let mut admitted: Vec<PackBlockView<'_>> = proven
            .iter()
            .map(|block| PackBlockView::from(*block))
            .chain(installed.iter().map(|block| PackBlockView::from(*block)))
            .collect();
        // Ascending start; at a shared start prefer the proven claim, then
        // the longest extent. Overlap resolution walks this order and keeps
        // the first block of any overlapping run, so a proven block can never
        // be displaced by a merely-installed one.
        admitted.sort_by_key(|block| {
            (
                block.start_va,
                !block.reachability_proven,
                std::cmp::Reverse(block.end_va),
            )
        });
        let dropped_overlapping = retain_disjoint_blocks(&mut admitted);
        if admitted.is_empty() {
            return Err(BlockPackError::NoProvenBlocks { bank: bank.clone() });
        }
        if dropped_overlapping != 0 {
            // Reported rather than silent: a dropped block is emitted-code
            // coverage this pack does not carry, and a large count would mean
            // the CFG is producing overlapping geometry systematically rather
            // than at a few branch-into-block sites.
            eprintln!(
                "block_pack: {bank}: dropped {dropped_overlapping} overlapping installed block(s)"
            );
        }
        let proven = admitted;
        let geometry = complete_severed_delay_slots(
            &proven,
            &bank_snapshot.closure.cfg.word_class,
            rom,
            &snapshot.facts,
            MaterializedImageLimitsV1::default(),
            materialized_cache,
        )?;
        validate_completed_geometry(bank, &geometry)?;
        let bank_id = stable_bank_id(&snapshot.normalized_rom_sha256, bank);
        if !bank_ids.insert(bank_id) {
            return Err(BlockPackError::DuplicateBankId {
                bank: bank.clone(),
                bank_id,
            });
        }
        let mut blocks = Vec::with_capacity(geometry.len());
        for (block, geom) in proven.iter().zip(&geometry) {
            let bytes = materialize_pack_backing_span(
                rom,
                Some(&snapshot.facts),
                bank,
                geom.start_va,
                geom.end_va,
                &geom.backing,
                MaterializedImageLimitsV1::default(),
                materialized_cache,
            )?;
            blocks.push(PackedBlockV1 {
                start_va: geom.start_va,
                end_va: geom.end_va,
                backing: geom.backing.clone(),
                bytes_sha256: sha256_hex(&bytes),
                terminator: block.terminator.clone(),
            });
        }
        banks.push(PackedBankV1 {
            bank: bank.clone(),
            bank_id,
            blocks,
        });
    }
    banks.sort_by(|left, right| left.bank.cmp(&right.bank));
    Ok(BlockPackV1 {
        schema_version: BLOCK_PACK_SCHEMA_V3,
        normalized_rom_sha256: snapshot.normalized_rom_sha256.clone(),
        banks,
    })
}

/// Materialize a pack whose blocks are all physically resident. VROM and
/// evaluated-image spans require the fact database accepted by discovery.
pub fn materialize_block_pack(
    pack: &BlockPackV1,
    rom: &NormalizedRom,
) -> Result<Vec<MaterializedPackedBank>, BlockPackError> {
    materialize_block_pack_with_facts(pack, rom, None)
}

/// Materialize a pack, resolving each block through its tagged backing.
/// `facts` supplies proven file-table records for VROM and the exact evaluated
/// image receipt for materialized output; physical blocks never consult it.
pub fn materialize_block_pack_with_facts(
    pack: &BlockPackV1,
    rom: &NormalizedRom,
    facts: Option<&crate::facts::FactDb>,
) -> Result<Vec<MaterializedPackedBank>, BlockPackError> {
    if !matches!(
        pack.schema_version,
        BLOCK_PACK_SCHEMA_V1 | BLOCK_PACK_SCHEMA_V2 | BLOCK_PACK_SCHEMA_V3
    ) {
        return Err(BlockPackError::UnsupportedSchema {
            expected: BLOCK_PACK_SCHEMA_V3,
            actual: pack.schema_version,
        });
    }
    if pack.normalized_rom_sha256 != rom.sha256 {
        return Err(BlockPackError::RomIdentityMismatch);
    }
    let mut output = Vec::with_capacity(pack.banks.len());
    let mut bank_ids = BTreeSet::new();
    let mut materialized_cache = MaterializedBackingSpanCacheV1::default();
    for bank in &pack.banks {
        if bank.blocks.is_empty() {
            return Err(BlockPackError::NoProvenBlocks {
                bank: bank.bank.clone(),
            });
        }
        validate_packed_geometry(&bank.bank, &bank.blocks)?;
        if !bank_ids.insert(bank.bank_id) {
            return Err(BlockPackError::DuplicateBankId {
                bank: bank.bank.clone(),
                bank_id: bank.bank_id,
            });
        }
        let mut blocks = Vec::with_capacity(bank.blocks.len());
        for block in &bank.blocks {
            validate_schema_backing(pack.schema_version, &bank.bank, block)?;
            let bytes = materialize_pack_backing_span(
                rom,
                facts,
                &bank.bank,
                block.start_va,
                block.end_va,
                &block.backing,
                MaterializedImageLimitsV1::default(),
                &mut materialized_cache,
            )?;
            if sha256_hex(&bytes) != block.bytes_sha256 {
                return Err(BlockPackError::BlockDigestMismatch {
                    bank: bank.bank.clone(),
                    start_va: block.start_va,
                });
            }
            blocks.push(MaterializedPackedBlock {
                start_va: block.start_va,
                words: bytes
                    .chunks_exact(4)
                    .map(|word| u32::from_be_bytes(word.try_into().unwrap()))
                    .collect(),
            });
        }
        output.push(MaterializedPackedBank {
            bank: bank.bank.clone(),
            bank_id: bank.bank_id,
            blocks,
        });
    }
    Ok(output)
}

fn validate_schema_backing(
    schema_version: u32,
    bank: &str,
    block: &PackedBlockV1,
) -> Result<(), BlockPackError> {
    match (schema_version, &block.backing) {
        (
            BLOCK_PACK_SCHEMA_V1,
            BankBackingSpanV1::RomAffine {
                rom_space: RomAddressSpace::Virtual,
                ..
            },
        ) => Err(BlockPackError::LegacySchemaVirtualBacking {
            bank: bank.to_owned(),
            start_va: block.start_va,
        }),
        (BLOCK_PACK_SCHEMA_V1 | BLOCK_PACK_SCHEMA_V2, BankBackingSpanV1::Materialized { .. }) => {
            Err(BlockPackError::LegacySchemaMaterializedBacking {
                schema_version,
                bank: bank.to_owned(),
                start_va: block.start_va,
            })
        }
        (BLOCK_PACK_SCHEMA_V1 | BLOCK_PACK_SCHEMA_V2 | BLOCK_PACK_SCHEMA_V3, _) => Ok(()),
        _ => unreachable!("pack schema was validated before block backing"),
    }
}

fn materialize_pack_backing_span(
    rom: &NormalizedRom,
    facts: Option<&FactDb>,
    bank: &str,
    start_va: u32,
    end_va: u32,
    backing: &BankBackingSpanV1,
    limits: MaterializedImageLimitsV1,
    materialized_cache: &mut MaterializedBackingSpanCacheV1,
) -> Result<Vec<u8>, BlockPackError> {
    materialize_backing_span_v1(
        rom,
        facts,
        bank,
        start_va,
        end_va,
        backing,
        limits,
        materialized_cache,
    )
    .map_err(|error| match error {
        MaterializedBackingSpanErrorV1::InvalidGeometry => BlockPackError::InvalidGeometry {
            bank: bank.to_owned(),
            start_va,
        },
        MaterializedBackingSpanErrorV1::SpanLimitExceeded { bytes, limit } => {
            BlockPackError::BackingSpanLimitExceeded {
                bank: bank.to_owned(),
                start_va,
                bytes,
                limit,
            }
        }
        MaterializedBackingSpanErrorV1::FactsRequired {
            requirement: MaterializedBackingFactsRequirementV1::VirtualRom,
        } => BlockPackError::VromRequiresFacts {
            bank: bank.to_owned(),
            start_va,
        },
        MaterializedBackingSpanErrorV1::FactsRequired {
            requirement: MaterializedBackingFactsRequirementV1::EvaluatedImage,
        } => BlockPackError::MaterializedRequiresFacts {
            bank: bank.to_owned(),
            start_va,
        },
        MaterializedBackingSpanErrorV1::RomMaterialization {
            rom_start, rom_end, ..
        } => BlockPackError::RomRangeOutsideImage {
            bank: bank.to_owned(),
            rom_start,
            rom_end,
        },
        MaterializedBackingSpanErrorV1::MissingEvaluatedImageReceipt { receipt_sha256 } => {
            BlockPackError::MissingEvaluatedImageReceipt {
                bank: bank.to_owned(),
                start_va,
                receipt_sha256,
            }
        }
        MaterializedBackingSpanErrorV1::AmbiguousEvaluatedImageReceipt {
            receipt_sha256,
            count,
        } => BlockPackError::AmbiguousEvaluatedImageReceipt {
            bank: bank.to_owned(),
            start_va,
            receipt_sha256,
            count,
        },
        MaterializedBackingSpanErrorV1::EvaluatedImageRederivation {
            receipt_sha256,
            error,
        } => BlockPackError::EvaluatedImageRederivation {
            bank: bank.to_owned(),
            start_va,
            receipt_sha256,
            error,
        },
    })
}

/// Union the exact instruction words observed in one trace bank generation
/// into an already materialized sparse bank.
///
/// This is scenario AOT coverage, not function-boundary discovery. Every
/// added word is re-read from the normalized ROM through the supplied affine
/// mapping; an observation outside that mapping traps instead of borrowing a
/// numeric VA from another image generation. Existing proven blocks and
/// observed words are canonicalized into disjoint contiguous spans.
pub fn augment_with_observed_execution(
    bank: &mut MaterializedPackedBank,
    report: &crate::trace::IngestReport,
    rom: &NormalizedRom,
    observed_bank: &str,
    activation: u64,
    rom_start: u32,
    va_start: u32,
    byte_len: u32,
) -> Result<ObservedExecutionAugmentReport, ObservedExecutionAugmentError> {
    if report.header.normalized_rom_sha256.as_str() != rom.sha256 {
        return Err(ObservedExecutionAugmentError::RomIdentityMismatch);
    }
    if report.completion != crate::trace::TraceCompletion::Completed {
        return Err(ObservedExecutionAugmentError::TraceNotCompleted);
    }
    if bank.bank != observed_bank {
        return Err(ObservedExecutionAugmentError::BankNameMismatch {
            packed: bank.bank.clone(),
            observed: observed_bank.to_string(),
        });
    }
    let va_end = va_start
        .checked_add(byte_len)
        .ok_or(ObservedExecutionAugmentError::MappingAddressOverflow)?;
    let mut words = BTreeMap::<u32, u32>::new();
    for block in &bank.blocks {
        for (index, word) in block.words.iter().copied().enumerate() {
            words.insert(
                block.start_va
                    + u32::try_from(index).expect("materialized block index fits u32") * 4,
                word,
            );
        }
    }

    let observed = crate::trace::observed_execution_roots(report, observed_bank, activation);
    let mut required = observed.clone();
    let mut required_delay_slot_words = 0usize;
    for pc in observed.iter().copied() {
        if pc < va_start || pc >= va_end {
            return Err(ObservedExecutionAugmentError::ObservedPcOutsideMapping {
                pc,
                va_start,
                va_end,
            });
        }
        let rom_offset = rom_start
            .checked_add(pc - va_start)
            .ok_or(ObservedExecutionAugmentError::MappingAddressOverflow)?;
        let start = usize::try_from(rom_offset).expect("u32 ROM offset fits usize");
        let bytes = rom
            .bytes
            .get(start..start + 4)
            .ok_or(ObservedExecutionAugmentError::RomWordOutsideImage { pc, rom_offset })?;
        let word = u32::from_be_bytes(bytes.try_into().expect("four-byte ROM word"));
        if fn64_cpu_runtime::decode(word).has_delay_slot() {
            let delay_pc = pc
                .checked_add(4)
                .ok_or(ObservedExecutionAugmentError::MappingAddressOverflow)?;
            if required.insert(delay_pc) {
                required_delay_slot_words += 1;
            }
        }
    }
    let mut newly_admitted_words = 0usize;
    for pc in required.iter().copied() {
        if pc < va_start || pc >= va_end {
            return Err(ObservedExecutionAugmentError::ObservedPcOutsideMapping {
                pc,
                va_start,
                va_end,
            });
        }
        let rom_offset = rom_start
            .checked_add(pc - va_start)
            .ok_or(ObservedExecutionAugmentError::MappingAddressOverflow)?;
        let start = usize::try_from(rom_offset).expect("u32 ROM offset fits usize");
        let bytes = rom
            .bytes
            .get(start..start + 4)
            .ok_or(ObservedExecutionAugmentError::RomWordOutsideImage { pc, rom_offset })?;
        let observed_word = u32::from_be_bytes(bytes.try_into().expect("four-byte ROM word"));
        match words.insert(pc, observed_word) {
            Some(packed) if packed != observed_word => {
                return Err(ObservedExecutionAugmentError::ExistingWordMismatch {
                    pc,
                    packed,
                    observed: observed_word,
                });
            }
            Some(_) => {}
            None => newly_admitted_words += 1,
        }
    }

    let mut blocks = Vec::new();
    for (pc, word) in words {
        match blocks.last_mut() {
            Some(MaterializedPackedBlock {
                start_va,
                words: block_words,
            }) if start_va.checked_add(
                u32::try_from(block_words.len()).expect("block word count fits u32") * 4,
            ) == Some(pc) =>
            {
                block_words.push(word)
            }
            _ => blocks.push(MaterializedPackedBlock {
                start_va: pc,
                words: vec![word],
            }),
        }
    }
    bank.blocks = blocks;
    Ok(ObservedExecutionAugmentReport {
        observed_words: observed.len(),
        required_delay_slot_words,
        newly_admitted_words,
    })
}

/// Emit one deterministic, standalone Rust source module implementing the
/// typed block-program contract consumed by the public boot harness.
///
/// The pack is re-materialized from the supplied normalized ROM before any
/// instruction enters the source. The caller must choose an admitted
/// bank-qualified entry and a valid instruction budget explicitly. Generated
/// registration binds every runner to the artifact identity supplied later by
/// the compiling host; no identity-free registration path is emitted.
pub fn emit_block_program_source(
    pack: &BlockPackV1,
    rom: &NormalizedRom,
    config: BlockProgramSourceConfig,
) -> Result<String, BlockProgramSourceError> {
    emit_block_program_source_with_facts(pack, rom, None, config)
}

/// As [`emit_block_program_source`], with the file-table facts a VROM-backed
/// pack needs to re-verify its blocks.
pub fn emit_block_program_source_with_facts(
    pack: &BlockPackV1,
    rom: &NormalizedRom,
    facts: Option<&crate::facts::FactDb>,
    config: BlockProgramSourceConfig,
) -> Result<String, BlockProgramSourceError> {
    let mut banks = materialize_block_pack_with_facts(pack, rom, facts)?;
    u32::try_from(banks.len())
        .map_err(|_| BlockProgramSourceError::TooManyBanks { count: banks.len() })?;
    for bank in &mut banks {
        bank.blocks.sort_by_key(|block| block.start_va);
    }
    banks.sort_by_key(|bank| bank.bank_id);

    let mut catalog = fn64_cpu_runtime::CodeCatalog::new();
    let mut ids = BTreeSet::new();
    for bank in &banks {
        let id = fn64_cpu_runtime::BankId::new(bank.bank_id);
        if !ids.insert(id) {
            return Err(BlockProgramSourceError::DuplicateBankId { bank: id });
        }
        let code =
            materialized_code_bank(bank).map_err(|error| BlockProgramSourceError::InvalidBank {
                bank: bank.bank.clone(),
                error,
            })?;
        catalog
            .register(code)
            .map_err(|error| BlockProgramSourceError::InvalidBank {
                bank: bank.bank.clone(),
                error,
            })?;
    }
    catalog
        .resolve(config.entry)
        .map_err(BlockProgramSourceError::EntryFault)?;

    let mut source = String::new();
    writeln!(
        source,
        "// Generated by fn64-discover from BlockPackV1. No ROM bytes belong in the repository."
    )
    .unwrap();
    writeln!(
        source,
        "pub const FN64_BLOCK_PROGRAM_SOURCE_SCHEMA: u32 = 1;"
    )
    .unwrap();
    writeln!(
        source,
        "pub const FN64_BLOCK_PACK_ROM_SHA256: &str = {:?};",
        pack.normalized_rom_sha256
    )
    .unwrap();
    let clock = fn64_runtime::TimingRevision::PLAY;
    writeln!(
        source,
        "pub const FN64_BLOCK_PROGRAM_CLOCK: ::fn64_runtime::TimingRevision = ::fn64_runtime::TimingRevision::{clock:?};\n\
         const _: () = assert!(matches!(::fn64_runtime::TimingRevision::PLAY, ::fn64_runtime::TimingRevision::{clock:?}), \
         \"block program was generated for another clock\");"
    )
    .unwrap();
    writeln!(
        source,
        "use fn64_cpu_runtime::{{BankId, BlockExit, BlockProgram, BlockRun, CodeBank, CodeSpan, CpuException, CpuFault, CpuFaultKind, ExecutionKey, GeneratedBankRunner, GuestPc, InstructionBudget, ProgramArtifactIdentity, Rdram, RecompContext}};\n"
    )
    .unwrap();

    for bank in &banks {
        let name = format!("run_bank_{:016x}", bank.bank_id);
        let blocks = bank
            .blocks
            .iter()
            .map(|block| fn64_cpu_runtime_codegen::BankBlockInput {
                vram: block.start_va,
                words: &block.words,
            })
            .collect::<Vec<_>>();
        source.push_str(&fn64_cpu_runtime_codegen::emit_sparse_bank_runner_function(
            &fn64_cpu_runtime_codegen::SparseBankInput {
                name: &name,
                bank: fn64_cpu_runtime::BankId::new(bank.bank_id),
                blocks: &blocks,
                verify_live_words: true,
            },
            config.link_calls,
        ));
        source.push('\n');
    }

    emit_source_catalog_helpers(&mut source, &banks, config);
    emit_source_builder(&mut source, &banks);
    Ok(source)
}

/// Feed a re-verified materialized bank into the sparse arbitrary-PC emitter.
///
/// The adapter deliberately preserves the pack's disjoint spans. It never
/// widens them to one bounding interval, so bytes in code/data gaps cannot be
/// decoded or acquire same-bank transfer authority.
///
/// The caller owns semantic proof for every pinned host destination in
/// `calls`; this adapter only preserves that typed boundary in generated
/// control flow.
///
/// The runner is a compile-and-run probe, whose guest memory need not hold the
/// code. A host that runs a pack against live memory takes
/// [`emit_block_program_source`], whose runners verify each word they run.
pub fn emit_materialized_bank_runner(
    bank: &MaterializedPackedBank,
    name: &str,
    calls: fn64_cpu_runtime_codegen::LinkCallLowering<'_>,
) -> String {
    let blocks: Vec<fn64_cpu_runtime_codegen::BankBlockInput<'_>> = bank
        .blocks
        .iter()
        .map(|block| fn64_cpu_runtime_codegen::BankBlockInput {
            vram: block.start_va,
            words: &block.words,
        })
        .collect();
    fn64_cpu_runtime_codegen::emit_sparse_bank_runner(
        &fn64_cpu_runtime_codegen::SparseBankInput {
            name,
            bank: fn64_cpu_runtime::BankId::new(bank.bank_id),
            blocks: &blocks,
            verify_live_words: false,
        },
        calls,
    )
}

/// Convert a re-verified pack bank into the runtime's owned sparse catalog
/// type without flattening gaps.
pub fn materialized_code_bank(
    bank: &MaterializedPackedBank,
) -> Result<fn64_cpu_runtime::CodeBank, fn64_cpu_runtime::BankError> {
    let id = fn64_cpu_runtime::BankId::new(bank.bank_id);
    let spans = bank
        .blocks
        .iter()
        .map(|block| {
            fn64_cpu_runtime::CodeSpan::new(
                id,
                fn64_cpu_runtime::GuestPc::new(block.start_va),
                block.words.clone(),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    fn64_cpu_runtime::CodeBank::from_spans(id, spans)
}

fn emit_source_catalog_helpers(
    source: &mut String,
    banks: &[MaterializedPackedBank],
    config: BlockProgramSourceConfig,
) {
    writeln!(
        source,
        "const ENTRY_BANK: BankId = BankId::new({:#018X});",
        config.entry.bank.get()
    )
    .unwrap();
    writeln!(
        source,
        "const ENTRY_PC: GuestPc = GuestPc::new({:#010X});",
        config.entry.pc.get()
    )
    .unwrap();
    writeln!(
        source,
        "const INSTRUCTION_BUDGET: u32 = {};",
        config.instruction_budget.get()
    )
    .unwrap();
    writeln!(source, "const BANKS: [BankId; {}] = [", banks.len()).unwrap();
    for bank in banks {
        writeln!(source, "    BankId::new({:#018X}),", bank.bank_id).unwrap();
    }
    writeln!(source, "];\n").unwrap();

    writeln!(
        source,
        "fn bank_admits(bank: BankId, pc: GuestPc) -> bool {{"
    )
    .unwrap();
    writeln!(source, "    let pc = pc.get();").unwrap();
    writeln!(source, "    match bank.get() {{").unwrap();
    for bank in banks {
        write!(source, "        {:#018X} => matches!(pc, ", bank.bank_id).unwrap();
        for (index, block) in bank.blocks.iter().enumerate() {
            if index != 0 {
                source.push_str(" | ");
            }
            let end = block.start_va + block.words.len() as u32 * 4 - 1;
            write!(source, "{:#010X}..={end:#010X}", block.start_va).unwrap();
        }
        writeln!(source, "),").unwrap();
    }
    writeln!(source, "        _ => false,").unwrap();
    writeln!(source, "    }}").unwrap();
    writeln!(source, "}}\n").unwrap();

    writeln!(
        source,
        "fn bank_bounds(bank: BankId) -> Option<(u32, u32)> {{"
    )
    .unwrap();
    writeln!(source, "    match bank.get() {{").unwrap();
    for bank in banks {
        let start = bank
            .blocks
            .first()
            .expect("validated nonempty bank")
            .start_va;
        let last = bank.blocks.last().expect("validated nonempty bank");
        let end = last.start_va + last.words.len() as u32 * 4;
        writeln!(
            source,
            "        {:#018X} => Some(({start:#010X}, {end:#010X})),",
            bank.bank_id
        )
        .unwrap();
    }
    writeln!(source, "        _ => None,").unwrap();
    writeln!(source, "    }}").unwrap();
    writeln!(source, "}}\n").unwrap();

    source.push_str(
        "fn missing_mapping(fault_bank: BankId, target_pc: GuestPc) -> CpuFault {\n\
         \x20   let at = ExecutionKey::new(fault_bank, target_pc);\n\
         \x20   match bank_bounds(fault_bank) {\n\
         \x20       Some((bank_start, bank_end)) => CpuFault {\n\
         \x20           at,\n\
         \x20           kind: CpuFaultKind::UnmappedPc { bank_start, bank_end },\n\
         \x20       },\n\
         \x20       None => CpuFault { at, kind: CpuFaultKind::UnknownBank },\n\
         \x20   }\n\
         }\n\n\
         fn resolve_unique(fault_bank: BankId, target_pc: GuestPc) -> Result<ExecutionKey, CpuFault> {\n\
         \x20   let mut first = None;\n\
         \x20   let mut second = None;\n\
         \x20   let mut candidate_count = 0u32;\n\
         \x20   for bank in BANKS {\n\
         \x20       if bank_admits(bank, target_pc) {\n\
         \x20           candidate_count += 1;\n\
         \x20           if first.is_none() {\n\
         \x20               first = Some(bank);\n\
         \x20           } else if second.is_none() {\n\
         \x20               second = Some(bank);\n\
         \x20           }\n\
         \x20       }\n\
         \x20   }\n\
         \x20   match candidate_count {\n\
         \x20       0 => Err(missing_mapping(fault_bank, target_pc)),\n\
         \x20       1 => Ok(ExecutionKey::new(first.expect(\"one candidate was counted\"), target_pc)),\n\
         \x20       _ => Err(CpuFault {\n\
         \x20           at: ExecutionKey::new(fault_bank, target_pc),\n\
         \x20           kind: CpuFaultKind::AmbiguousPc {\n\
         \x20               first_candidate: first.expect(\"ambiguous lookup has a first candidate\"),\n\
         \x20               second_candidate: second.expect(\"ambiguous lookup has a second candidate\"),\n\
         \x20               candidate_count,\n\
         \x20           },\n\
         \x20       }),\n\
         \x20   }\n\
         }\n\n\
         pub fn entry() -> ExecutionKey {\n\
         \x20   ExecutionKey::new(ENTRY_BANK, ENTRY_PC)\n\
         }\n\n\
         pub fn entry_lookup(target_pc: GuestPc) -> Result<ExecutionKey, CpuFault> {\n\
         \x20   if !target_pc.is_instruction_aligned() {\n\
         \x20       return Err(CpuFault::instruction_address_error(ExecutionKey::new(ENTRY_BANK, target_pc)));\n\
         \x20   }\n\
         \x20   resolve_unique(ENTRY_BANK, target_pc)\n\
         }\n\n\
         pub fn transfer_lookup(source_bank: BankId, target_pc: GuestPc) -> Result<ExecutionKey, CpuFault> {\n\
         \x20   if !target_pc.is_instruction_aligned() {\n\
         \x20       return Err(CpuFault::instruction_address_error(ExecutionKey::new(source_bank, target_pc)));\n\
         \x20   }\n\
         \x20   if bank_admits(source_bank, target_pc) {\n\
         \x20       return Ok(ExecutionKey::new(source_bank, target_pc));\n\
         \x20   }\n\
         \x20   resolve_unique(source_bank, target_pc)\n\
         }\n\n\
         pub fn instruction_budget() -> InstructionBudget {\n\
         \x20   InstructionBudget::new(INSTRUCTION_BUDGET)\n\
         \x20       .expect(\"fn64-discover admitted the generated instruction budget\")\n\
         }\n\n",
    );
}

fn emit_source_builder(source: &mut String, banks: &[MaterializedPackedBank]) {
    source.push_str(
        "pub fn build_block_program(artifact_identity: ProgramArtifactIdentity) -> Result<BlockProgram, String> {\n\
         \x20   let mut program = BlockProgram::new();\n",
    );
    for bank in banks {
        let runner = format!("run_bank_{:016x}", bank.bank_id);
        writeln!(
            source,
            "    let bank = BankId::new({:#018X});",
            bank.bank_id
        )
        .unwrap();
        writeln!(source, "    let spans = vec![").unwrap();
        for block in &bank.blocks {
            writeln!(
                source,
                "        CodeSpan::new(bank, GuestPc::new({:#010X}), vec![",
                block.start_va
            )
            .unwrap();
            for chunk in block.words.chunks(8) {
                source.push_str("            ");
                for word in chunk {
                    write!(source, "{word:#010X}, ").unwrap();
                }
                source.push('\n');
            }
            writeln!(
                source,
                "        ]).map_err(|error| format!(\"construct {{bank}} span: {{error}}\"))?,"
            )
            .unwrap();
        }
        source.push_str(
            "    ];\n\
             \x20   let code = CodeBank::from_spans(bank, spans)\n\
             \x20       .map_err(|error| format!(\"construct {bank}: {error}\"))?;\n",
        );
        writeln!(
            source,
            "    program.register(code, GeneratedBankRunner::new_with_artifact_identity(bank, {runner}, artifact_identity))"
        )
        .unwrap();
        source.push_str("        .map_err(|error| format!(\"register {bank}: {error}\"))?;\n");
    }
    source.push_str("    Ok(program)\n}\n");
}

fn validate_packed_geometry(bank: &str, blocks: &[PackedBlockV1]) -> Result<(), BlockPackError> {
    let mut sorted = blocks.iter().collect::<Vec<_>>();
    sorted.sort_by_key(|block| block.start_va);
    let mut previous_end = None;
    for block in sorted {
        if !block.start_va.is_multiple_of(4)
            || !block.end_va.is_multiple_of(4)
            || block.end_va <= block.start_va
            || !backing_is_word_aligned(&block.backing)
            || backing_len(&block.backing) != block.end_va.checked_sub(block.start_va)
        {
            return Err(BlockPackError::InvalidGeometry {
                bank: bank.into(),
                start_va: block.start_va,
            });
        }
        if let Some(end) = previous_end {
            if block.start_va < end {
                return Err(BlockPackError::OverlappingBlocks {
                    bank: bank.into(),
                    left: end,
                    right: block.start_va,
                });
            }
        }
        previous_end = Some(block.end_va);
    }
    Ok(())
}

/// A proven block's emitted VA/backing extents after delay-slot completion.
/// Byte length is preserved between runtime and typed backing views.
#[derive(Clone)]
struct CompletedGeometry {
    start_va: u32,
    end_va: u32,
    backing: BankBackingSpanV1,
}

/// The block geometry emission consumes, borrowed from either assessment
/// kind.
///
/// `ReachableCodeBlock` additionally carries `authoritative_roots`, which no
/// code on this path reads. Projecting to the shared fields lets an
/// `InstalledCodeBlock` travel the same route without being converted into a
/// `ReachableCodeBlock` -- a conversion that would require inventing
/// reachability roots it does not have.
#[derive(Clone, Copy)]
struct PackBlockView<'a> {
    /// True when the source assessment was `Proven` (authoritative
    /// reachability), false when it was `Installed`. Overlap resolution must
    /// never discard a proven block in favour of a weaker one.
    reachability_proven: bool,
    bank: &'a str,
    start_va: u32,
    end_va: u32,
    backing: &'a BankBackingSpanV1,
    terminator: &'a BlockTerminator,
}

impl<'a> From<&'a ReachableCodeBlock> for PackBlockView<'a> {
    fn from(block: &'a ReachableCodeBlock) -> Self {
        Self {
            reachability_proven: true,
            bank: &block.bank,
            start_va: block.start_va,
            end_va: block.end_va,
            backing: &block.backing,
            terminator: &block.terminator,
        }
    }
}

impl<'a> From<&'a InstalledCodeBlock> for PackBlockView<'a> {
    fn from(block: &'a InstalledCodeBlock) -> Self {
        Self {
            reachability_proven: false,
            bank: &block.bank,
            start_va: block.start_va,
            end_va: block.end_va,
            backing: &block.backing,
            terminator: &block.terminator,
        }
    }
}

/// Drop blocks that overlap an already-retained block, returning how many
/// were dropped. `blocks` must be sorted by `(start_va, Reverse(end_va))`.
///
/// A pack requires disjoint ascending geometry: two blocks covering the same
/// word would emit that word twice and make the dispatcher's routing
/// ambiguous. The broad CFG can produce overlapping blocks where a branch
/// lands one word inside another block, so admitting non-reachability-proven
/// blocks exposes geometry the authoritative-only set never contained
/// (measured: WM2000 `recovered_overlay_0`, 4 overlapping pairs in 5,251
/// admitted spans, e.g. 0x80107554..5c, 0x80107558..60, 0x8010755c..64 --
/// each starting one word into the previous).
///
/// Dropping is the conservative resolution: the retained block's bytes are
/// still byte-identical proven code, and the dropped block's coverage is lost
/// rather than misrepresented. Since the sort puts the longest block first at
/// any shared start, the retained one covers the most bytes.
fn retain_disjoint_blocks(blocks: &mut Vec<PackBlockView<'_>>) -> usize {
    let mut retained: Vec<PackBlockView<'_>> = Vec::with_capacity(blocks.len());
    let mut dropped = 0usize;
    for block in blocks.iter() {
        match retained.last() {
            Some(previous) if block.start_va < previous.end_va => {
                // A proven block outranks an installed one even when the
                // installed block started earlier: reachability evidence is
                // never discarded to keep a weaker claim. Replacing is safe
                // because the sort is ascending by start, so the block two
                // back (if any) already ends at or before this one's start.
                if block.reachability_proven && !previous.reachability_proven {
                    retained.pop();
                    retained.push(*block);
                } else {
                    dropped += 1;
                }
            }
            _ => retained.push(*block),
        }
    }
    *blocks = retained;
    dropped
}

/// Realize the "control transfer and its delay slot are one architecturally
/// inseparable unit" invariant (DISCOVER-DESIGN Phase 4) at emission time.
///
/// `canonicalize_blocks` cuts a block at any later-discovered leader inside it,
/// replacing the terminator with `Fallthrough` and handing the trailing words
/// to the leader's block. When the leader lands *on* a delay slot whose block
/// is later dropped or refused (for example, a contested leader or an
/// `InvalidInstruction` word never classified as `ProvenCode`), the cut strands
/// the control transfer without its architectural delay word. Re-attach
/// exactly that one unadmitted delay-slot word whenever it is either
/// `ProvenCode` or unclassified (`None` / `WordClass::Unknown`) and
/// word-aligned within the bank's unique proven backing span (never folding
/// explicit data blockers such as `WordClass::ProvenData` or
/// `WordClass::Conflict`), while leaving already-complete control-in-delay-slot
/// pairs untouched. The proof state and owner geometry remain unchanged; this
/// only supplies the architectural delay word required for sound emission.
fn complete_severed_delay_slots(
    blocks: &[PackBlockView<'_>],
    word_class: &BTreeMap<u32, WordClass>,
    rom: &NormalizedRom,
    facts: &FactDb,
    limits: MaterializedImageLimitsV1,
    materialized_cache: &mut MaterializedBackingSpanCacheV1,
) -> Result<Vec<CompletedGeometry>, BlockPackError> {
    let admitted: BTreeSet<u32> = blocks
        .iter()
        .flat_map(|block| (block.start_va..block.end_va).step_by(4))
        .collect();
    blocks
        .iter()
        .map(|block| -> Result<CompletedGeometry, BlockPackError> {
            let mut geom = CompletedGeometry {
                start_va: block.start_va,
                end_va: block.end_va,
                backing: block.backing.clone(),
            };
            let delay_slot_va = block.end_va;
            let (prev_word, last_word) =
                materialize_block_tail_words(block, rom, facts, limits, materialized_cache)?;
            let last_word_control = fn64_cpu_runtime::decode(last_word).has_delay_slot();
            // When the preceding word in the same block is already a control
            // transfer, `last_word` sits in its architectural delay slot rather
            // than being a severed control transfer of its own; dense emission
            // already handles it via `in_predecessor_delay_slot`.
            let last_word_in_predecessor_delay_slot =
                prev_word.is_some_and(|word| fn64_cpu_runtime::decode(word).has_delay_slot());
            if last_word_control
                && !last_word_in_predecessor_delay_slot
                && !admitted.contains(&delay_slot_va)
            {
                match word_class.get(&delay_slot_va) {
                    Some(WordClass::ProvenCode) => {
                        geom.end_va = geom.end_va.checked_add(4).ok_or_else(|| {
                            BlockPackError::InvalidGeometry {
                                bank: block.bank.to_string(),
                                start_va: block.start_va,
                            }
                        })?;
                        extend_backing_end(&mut geom.backing, 4).ok_or_else(|| {
                            BlockPackError::InvalidGeometry {
                                bank: block.bank.to_string(),
                                start_va: block.start_va,
                            }
                        })?;
                    }
                    None | Some(WordClass::Unknown) => {
                        if let Some((extended_end_va, extended_backing)) =
                            backed_delay_slot_extension(
                                block,
                                rom,
                                facts,
                                limits,
                                materialized_cache,
                            )
                        {
                            geom.end_va = extended_end_va;
                            geom.backing = extended_backing;
                        }
                    }
                    Some(
                        WordClass::ProvenData
                        | WordClass::Conflict
                        | WordClass::CandidateData
                        | WordClass::CandidateCode,
                    ) => {}
                }
            }
            Ok(geom)
        })
        .collect()
}

fn materialize_block_tail_words(
    block: &PackBlockView<'_>,
    rom: &NormalizedRom,
    facts: &FactDb,
    limits: MaterializedImageLimitsV1,
    materialized_cache: &mut MaterializedBackingSpanCacheV1,
) -> Result<(Option<u32>, u32), BlockPackError> {
    let invalid = || BlockPackError::InvalidGeometry {
        bank: block.bank.to_string(),
        start_va: block.start_va,
    };
    let byte_len = block
        .end_va
        .checked_sub(block.start_va)
        .filter(|&len| len >= 4 && len.is_multiple_of(4))
        .ok_or_else(invalid)?;
    let tail_len = if byte_len >= 8 { 8 } else { 4 };
    let tail_start_va = block.end_va.checked_sub(tail_len).ok_or_else(invalid)?;
    let tail_backing = backing_tail_bytes(block.backing, tail_len).ok_or_else(invalid)?;
    let tail_bytes = materialize_pack_backing_span(
        rom,
        Some(facts),
        block.bank,
        tail_start_va,
        block.end_va,
        &tail_backing,
        limits,
        materialized_cache,
    )?;
    if tail_bytes.len() != tail_len as usize {
        return Err(invalid());
    }
    if tail_len == 8 {
        let prev = u32::from_be_bytes(tail_bytes[0..4].try_into().map_err(|_| invalid())?);
        let last = u32::from_be_bytes(tail_bytes[4..8].try_into().map_err(|_| invalid())?);
        Ok((Some(prev), last))
    } else {
        let last = u32::from_be_bytes(tail_bytes[0..4].try_into().map_err(|_| invalid())?);
        Ok((None, last))
    }
}

/// Resolve and verify the one-word backing extension for a severed control
/// transfer whose delay slot is unclassified (`None` or `WordClass::Unknown`,
/// e.g., an `InvalidInstruction` word truncated into a separate refused block
/// by `canonicalize_blocks`). Callers must never invoke this fallback for
/// explicit data blockers (`WordClass::ProvenData` or `WordClass::Conflict`).
/// Only admits a word strictly inside the bank's unique proven backing image
/// that materializes cleanly.
fn backed_delay_slot_extension(
    block: &PackBlockView<'_>,
    rom: &NormalizedRom,
    facts: &FactDb,
    limits: MaterializedImageLimitsV1,
    materialized_cache: &mut MaterializedBackingSpanCacheV1,
) -> Option<(u32, BankBackingSpanV1)> {
    let delay_slot_va = block.end_va;
    if !delay_slot_va.is_multiple_of(4) {
        return None;
    }
    let extended_end_va = delay_slot_va.checked_add(4)?;
    let mut expected_backing = block.backing.clone();
    extend_backing_end(&mut expected_backing, 4)?;
    let crate::facts::BankBackingSpanResolutionV1::Unique(resolved_backing) =
        facts.resolve_proven_bank_backing_span(block.bank, block.start_va, extended_end_va)
    else {
        return None;
    };
    if resolved_backing != expected_backing {
        return None;
    }
    let delay_backing = backing_last_word(&resolved_backing)?;
    let delay_bytes = materialize_pack_backing_span(
        rom,
        Some(facts),
        block.bank,
        delay_slot_va,
        extended_end_va,
        &delay_backing,
        limits,
        materialized_cache,
    )
    .ok()?;
    (delay_bytes.len() == 4).then_some((extended_end_va, resolved_backing))
}

fn validate_completed_geometry(
    bank: &str,
    blocks: &[CompletedGeometry],
) -> Result<(), BlockPackError> {
    let mut previous_end = None;
    for block in blocks {
        if !block.start_va.is_multiple_of(4)
            || !block.end_va.is_multiple_of(4)
            || block.end_va <= block.start_va
            || !backing_is_word_aligned(&block.backing)
            || backing_len(&block.backing) != block.end_va.checked_sub(block.start_va)
        {
            return Err(BlockPackError::InvalidGeometry {
                bank: bank.into(),
                start_va: block.start_va,
            });
        }
        if let Some(end) = previous_end {
            if block.start_va < end {
                return Err(BlockPackError::OverlappingBlocks {
                    bank: bank.into(),
                    left: end,
                    right: block.start_va,
                });
            }
        }
        previous_end = Some(block.end_va);
    }
    Ok(())
}

fn backing_len(backing: &BankBackingSpanV1) -> Option<u32> {
    match backing {
        BankBackingSpanV1::RomAffine {
            rom_start, rom_end, ..
        } => rom_end.checked_sub(*rom_start),
        BankBackingSpanV1::Materialized {
            output_start,
            output_end,
            ..
        } => output_end.checked_sub(*output_start),
    }
}

fn backing_is_word_aligned(backing: &BankBackingSpanV1) -> bool {
    match backing {
        BankBackingSpanV1::RomAffine {
            rom_start, rom_end, ..
        } => rom_start.is_multiple_of(4) && rom_end.is_multiple_of(4),
        BankBackingSpanV1::Materialized {
            output_start,
            output_end,
            ..
        } => output_start.is_multiple_of(4) && output_end.is_multiple_of(4),
    }
}

fn has_architectural_delay_slot(terminator: &BlockTerminator) -> bool {
    matches!(
        terminator,
        BlockTerminator::Tail { .. }
            | BlockTerminator::Call { .. }
            | BlockTerminator::Return
            | BlockTerminator::Indirect { .. }
            | BlockTerminator::ResolvedIndirect { .. }
            | BlockTerminator::UnconditionalBranch { .. }
            | BlockTerminator::UntakenBranch { .. }
            | BlockTerminator::Branch { .. }
            | BlockTerminator::BranchLikely { .. }
    )
}

/// Detect an `Installed` block whose delay-slot control transfer places another
/// control transfer in its architectural delay slot (VR4300 UNPREDICTABLE).
///
/// `cfg::validate_delay_slot` now terminates prohibited control-in-delay-slot
/// pairs as `BlockTerminator::ProhibitedDelaySlot` across both authoritative
/// and candidate CFG descent; this check remains as a defense-in-depth guard
/// for pre-constructed `Installed` blocks.
fn installed_block_has_control_in_delay_slot(
    block: &InstalledCodeBlock,
    rom: &NormalizedRom,
    facts: &FactDb,
    limits: MaterializedImageLimitsV1,
    materialized_cache: &mut MaterializedBackingSpanCacheV1,
) -> Result<bool, BlockPackError> {
    if !has_architectural_delay_slot(&block.terminator) {
        return Ok(false);
    }
    let Some(byte_len) = block.end_va.checked_sub(block.start_va) else {
        return Ok(false);
    };
    if byte_len < 8 {
        return Ok(false);
    }
    let Some(pair_start_va) = block.end_va.checked_sub(8) else {
        return Ok(false);
    };
    let Some(pair_backing) = backing_tail_bytes(&block.backing, 8) else {
        return Ok(false);
    };
    let pair_bytes = materialize_pack_backing_span(
        rom,
        Some(facts),
        &block.bank,
        pair_start_va,
        block.end_va,
        &pair_backing,
        limits,
        materialized_cache,
    )?;
    let pair: [u8; 8] = match pair_bytes.try_into() {
        Ok(pair) => pair,
        Err(_) => return Ok(false),
    };
    let control_word = u32::from_be_bytes(pair[0..4].try_into().unwrap());
    let delay_word = u32::from_be_bytes(pair[4..8].try_into().unwrap());
    Ok(fn64_cpu_runtime::decode(control_word).has_delay_slot()
        && fn64_cpu_runtime::decode(delay_word).is_prohibited_in_delay_slot())
}

fn backing_last_word(backing: &BankBackingSpanV1) -> Option<BankBackingSpanV1> {
    backing_tail_bytes(backing, 4)
}

fn backing_tail_bytes(backing: &BankBackingSpanV1, bytes: u32) -> Option<BankBackingSpanV1> {
    match backing {
        BankBackingSpanV1::RomAffine {
            rom_space,
            rom_start,
            rom_end,
        } => Some(BankBackingSpanV1::RomAffine {
            rom_space: *rom_space,
            rom_start: rom_end
                .checked_sub(bytes)
                .filter(|start| start >= rom_start)?,
            rom_end: *rom_end,
        }),
        BankBackingSpanV1::Materialized {
            receipt_sha256,
            output_start,
            output_end,
        } => Some(BankBackingSpanV1::Materialized {
            receipt_sha256: receipt_sha256.clone(),
            output_start: output_end
                .checked_sub(bytes)
                .filter(|start| start >= output_start)?,
            output_end: *output_end,
        }),
    }
}

fn extend_backing_end(backing: &mut BankBackingSpanV1, bytes: u32) -> Option<()> {
    match backing {
        BankBackingSpanV1::RomAffine { rom_end, .. } => *rom_end = rom_end.checked_add(bytes)?,
        BankBackingSpanV1::Materialized { output_end, .. } => {
            *output_end = output_end.checked_add(bytes)?
        }
    }
    Some(())
}

fn stable_bank_id(rom_sha256: &str, bank: &str) -> u64 {
    let digest = Sha256::digest(format!("fn64:block-pack:v1:{rom_sha256}:{bank}").as_bytes());
    u64::from_be_bytes(digest[..8].try_into().unwrap())
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests;

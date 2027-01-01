//! ROM-bound catalog geometry for offline diagnostics.
//!
//! This derives topology only. It never claims that a generation was active.

use crate::boot_capture::{BootCaptureBankV1, MAX_BOOT_CAPTURE_RDRAM_BYTES};
use crate::dense_aot_pack::{
    build_dense_aot_pack_v1, DenseAotGenerationInput, DenseAotGenerationV1, DenseAotPackV1,
    DENSE_AOT_PACK_SCHEMA_V1,
};
use crate::evaluated_overlay::EvaluatedOverlayV1;
use crate::hardware_address::direct_mapped_physical_span;
use crate::overlay_recipe::{OverlayLoadRecipeV1, OVERLAY_RECIPE_SCHEMA_V1};
use crate::NormalizedRom;
use fn64_cpu_runtime::{
    decode, BackedGenerationCatalogEvidenceV1, BackedPrecompiledGenerationCatalogV1, Instruction,
    BACKED_GENERATION_CATALOG_EVIDENCE_SCHEMA_V1,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

pub const GENERATION_TOPOLOGY_SCHEMA_V1: &str = "fn64.generation-topology.v1";
pub const CATALOG_BOUND_EXACT_TRANSFER_SCHEMA_V1: &str = "fn64.catalog-bound-exact-transfer.v1";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExactTransferKindV1 {
    Call,
    Jump,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ExactTransferRequestV1 {
    pub source_bank: String,
    pub source_pc: u32,
    pub kind: ExactTransferKindV1,
    pub target_pc: u32,
}

/// Move-only authority for one exact cross-generation transfer. Its fields are
/// private so diagnostic geometry or a serialized runtime observation cannot
/// be promoted into composition authority.
#[derive(Debug)]
pub struct CatalogBoundExactTransferV1 {
    schema: &'static str,
    normalized_rom_sha256: String,
    dense_pack_sha256: [u8; 32],
    topology_sha256: String,
    catalog_definition_sha256: [u8; 32],
    source_generation: u64,
    source_bank: String,
    source_pc: u32,
    kind: ExactTransferKindV1,
    target_pc: u32,
    target_generation: u64,
    target_bank: String,
}

impl CatalogBoundExactTransferV1 {
    pub(crate) fn exact_edge(&self) -> (&str, u32, ExactTransferKindV1, u32) {
        (&self.source_bank, self.source_pc, self.kind, self.target_pc)
    }

    pub(crate) fn selected_target(&self) -> (&str, u64) {
        (&self.target_bank, self.target_generation)
    }

    pub(crate) fn normalized_rom_sha256(&self) -> &str {
        &self.normalized_rom_sha256
    }

    pub(crate) fn matches_composition_identity(
        &self,
        normalized_rom_sha256: &str,
        dense_pack_sha256: [u8; 32],
        topology: &GenerationTopologyV1,
        catalog_definition_sha256: [u8; 32],
    ) -> bool {
        let source_matches = topology.generations.iter().any(|generation| {
            generation.generation_id == self.source_generation
                && generation.materialized_bank == self.source_bank
                && generation.image_start <= self.source_pc
                && self.source_pc < generation.image_end
        }) || (self.source_generation == 0
            && topology.immutable_prefix.bank == self.source_bank
            && topology.immutable_prefix.va_start <= self.source_pc
            && self.source_pc < topology.immutable_prefix.va_end
            && topology
                .evaluated
                .iter()
                .any(|stage| stage.caller == self.source_bank && stage.bank == self.target_bank));
        let target_matches = topology.generations.iter().any(|generation| {
            generation.generation_id == self.target_generation
                && generation.materialized_bank == self.target_bank
                && generation.image_start <= self.target_pc
                && self.target_pc < generation.image_end
        });
        self.schema == CATALOG_BOUND_EXACT_TRANSFER_SCHEMA_V1
            && self.normalized_rom_sha256 == normalized_rom_sha256
            && self.dense_pack_sha256 == dense_pack_sha256
            && self.topology_sha256 == topology.topology_sha256
            && self.catalog_definition_sha256 == catalog_definition_sha256
            && source_matches
            && target_matches
    }

    pub fn target_bank(&self) -> &str {
        &self.target_bank
    }

    pub fn target_generation(&self) -> u64 {
        self.target_generation
    }
}

#[derive(Debug)]
pub enum CatalogBoundExactTransferResolutionV1 {
    Authorized(CatalogBoundExactTransferV1),
    Guarded(GuardedTransfersV1),
    ActivationMiss {
        request: ExactTransferRequestV1,
        excluded_generations: Vec<u64>,
    },
    Ambiguous {
        request: ExactTransferRequestV1,
        compatible_generations: Vec<u64>,
    },
}

/// Conditional reachability only. A member alone cannot select a live bank.
#[derive(Debug)]
pub struct GuardedTransfersV1(pub(crate) Vec<CatalogBoundExactTransferV1>);

/// Validator-owned binding between immutable discovery inputs and one real
/// runtime generation catalog.
///
/// The context can only be constructed from
/// [`BackedPrecompiledGenerationCatalogV1`], so a caller-authored evidence
/// snapshot or digest cannot enter the generic transfer sweep. Runtime active
/// segments remain observational and are excluded from the bound definition.
pub struct ValidatedCatalogBoundExactTransferContextV1<'a> {
    rom: &'a NormalizedRom,
    dense_pack: &'a DenseAotPackV1,
    topology: &'a GenerationTopologyV1,
    captured_banks: &'a [BootCaptureBankV1],
    catalog: BackedGenerationCatalogEvidenceV1,
    catalog_definition_sha256: [u8; 32],
}

impl ValidatedCatalogBoundExactTransferContextV1<'_> {
    pub fn verify(
        &self,
        request: ExactTransferRequestV1,
    ) -> Result<CatalogBoundExactTransferResolutionV1, CatalogBoundExactTransferErrorV1> {
        verify_catalog_bound_exact_transfer_prevalidated_v1(
            self.rom,
            self.dense_pack,
            self.topology,
            self.captured_banks,
            &self.catalog,
            self.catalog_definition_sha256,
            request,
        )
    }

    pub(crate) fn catalog_definition_sha256(&self) -> [u8; 32] {
        self.catalog_definition_sha256
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid catalog-bound exact transfer: {self:?}")]
pub enum CatalogBoundExactTransferErrorV1 {
    RomIdentityMismatch,
    TopologyIdentityMismatch,
    DensePackMismatch,
    CatalogSchema,
    CatalogDefinitionDigestMismatch,
    CatalogTopologyMismatch,
    SourceNotExactlyOneGeneration { count: usize },
    SourceBackingIncomplete,
    SourceSiteOutsideImage,
    MissingDelayWord,
    TransferEncodingMismatch,
    ControlOrDelayMayWriteMemory { pc: u32 },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ImmutableExecutablePrefixV1 {
    pub bank: String,
    pub va_start: u32,
    pub va_end: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogGenerationRoleV1 {
    ResidentTail,
    Overlay,
    BootCapture,
    EvaluatedOverlay,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CatalogGenerationGeometryV1 {
    pub role: CatalogGenerationRoleV1,
    pub name: String,
    /// Snapshot/materialization bank whose bytes this generation selects.
    pub materialized_bank: String,
    pub generation_id: u64,
    pub image_start: u32,
    pub image_end: u32,
    pub invalidation_start: u32,
    pub invalidation_end: u32,
    pub image_sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GenerationTopologyV1 {
    pub schema: String,
    pub normalized_rom_sha256: String,
    /// Digest of this diagnostic topology definition. This is not the runtime
    /// catalog's canonical-definition digest until a later binding validates
    /// the two artifacts against each other.
    pub topology_sha256: String,
    pub immutable_prefix: ImmutableExecutablePrefixV1,
    pub generations: Vec<CatalogGenerationGeometryV1>,
    #[serde(skip)]
    pub(crate) evaluated: Vec<EvaluatedOverlayV1>,
}

/// Why an executable span outside the topology cannot be treated as resident.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResidentSpanConflictV1<'a> {
    NotDirectMapped,
    AliasesGeneration(&'a CatalogGenerationGeometryV1),
    AliasesAdmittedOverlay(&'a OverlayLoadRecipeV1),
}

/// Every admitted overlay recipe can be loaded at runtime, including those
/// the topology leaves out because discovery never proved their bank, so a
/// resident span must also be disjoint from each recipe's
/// `[load_start, bss_end)` arena.
pub fn admitted_overlay_span_conflict_v1(
    recipes: &[OverlayLoadRecipeV1],
    va_start: u32,
    va_end: u32,
) -> Option<ResidentSpanConflictV1<'_>> {
    let Some(span) = direct_mapped_physical_span(va_start, va_end) else {
        return Some(ResidentSpanConflictV1::NotDirectMapped);
    };
    recipes
        .iter()
        .find(|recipe| {
            direct_mapped_physical_span(recipe.load_start, recipe.bss_end)
                .is_none_or(|arena| arena.start < span.end && span.start < arena.end)
        })
        .map(ResidentSpanConflictV1::AliasesAdmittedOverlay)
}

impl GenerationTopologyV1 {
    fn executable_end(&self, generation: &CatalogGenerationGeometryV1) -> u32 {
        if generation.role != CatalogGenerationRoleV1::EvaluatedOverlay {
            return generation.image_end;
        }
        self.evaluated
            .iter()
            .find(|s| s.bank == generation.materialized_bank)
            .map_or(generation.image_end, |s| s.text_end)
    }

    /// A span the topology does not own (e.g. a boot-capture bank) composes as
    /// resident only if no generation activation can write over it: its
    /// physical bytes must be disjoint from every generation's invalidation
    /// interval. Compared physically so KSEG0/KSEG1 aliases cannot slip past.
    pub fn resident_span_conflict_v1(
        &self,
        va_start: u32,
        va_end: u32,
    ) -> Option<ResidentSpanConflictV1<'_>> {
        let Some(span) = direct_mapped_physical_span(va_start, va_end) else {
            return Some(ResidentSpanConflictV1::NotDirectMapped);
        };
        self.generations
            .iter()
            .find(|generation| {
                let arena = if generation.role == CatalogGenerationRoleV1::EvaluatedOverlay {
                    self.evaluated
                        .iter()
                        .find(|stage| stage.bank == generation.materialized_bank)
                        .and_then(|stage| stage.physical_span())
                } else {
                    direct_mapped_physical_span(
                        generation.invalidation_start,
                        generation.invalidation_end,
                    )
                };
                arena.is_none_or(|arena| arena.start < span.end && span.start < arena.end)
            })
            .map(ResidentSpanConflictV1::AliasesGeneration)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct CatalogActiveSegmentV1 {
    pub start: u32,
    pub end: u32,
    pub generation_id: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct CatalogGeometryStateV1 {
    pub active_segments: Vec<CatalogActiveSegmentV1>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GenerationGeometryStateSpaceV1 {
    pub topology_sha256: String,
    pub states: Vec<CatalogGeometryStateV1>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GenerationGeometryStateSpaceLimits {
    pub max_states: usize,
}

impl Default for GenerationGeometryStateSpaceLimits {
    fn default() -> Self {
        Self { max_states: 65_536 }
    }
}

/// Diagnostic geometry closure. It describes states permitted by interval
/// splitting alone, not states proven reachable by guest execution or writes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GenerationGeometryAnalysisV1 {
    topology: GenerationTopologyV1,
    state_space: GenerationGeometryStateSpaceV1,
}

impl GenerationGeometryAnalysisV1 {
    pub fn topology(&self) -> &GenerationTopologyV1 {
        &self.topology
    }

    pub fn state_space(&self) -> &GenerationGeometryStateSpaceV1 {
        &self.state_space
    }

    /// A diagnostic negative filter only. `true` means interval geometry does
    /// not rule coexistence out; it is not activation or reachability proof.
    pub fn pcs_may_coexist_by_geometry_v1(
        &self,
        source_bank: &str,
        source_pc: u32,
        target_bank: &str,
        target_pc: u32,
    ) -> bool {
        self.state_space.states.iter().any(|state| {
            state_owns(&self.topology, state, source_bank, source_pc)
                && state_owns(&self.topology, state, target_bank, target_pc)
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid generation topology: {self:?}")]
pub enum GenerationTopologyError {
    DensePackSchema,
    RomIdentityMismatch,
    NoResidentGeneration,
    NoOverlayGenerations,
    ResidentBankMismatch,
    DensePackMismatch,
    OverlayCountMismatch { dense: usize, recipes: usize },
    DuplicateName { name: String },
    DuplicateGenerationId { generation_id: u64 },
    InvalidDigest { field: &'static str },
    InvalidResidentSplit,
    ResidentAliasConflict { index: usize },
    ResidentTailOutsideRom,
    OverlayRecipeMismatch { index: usize },
    InvalidBootCaptureBank { index: usize },
    InvalidEvaluatedOverlay { index: usize },
    StateLimitExceeded { states: usize, limit: usize },
}

/// Deterministic, domain-separated generation ID for a boot-capture bank.
pub fn boot_capture_generation_id_v1(rom_sha256: &str, bank: &BootCaptureBankV1) -> u64 {
    let mut digest = Sha256::new();
    digest.update(b"fn64:boot-capture-generation:v1:");
    digest.update((rom_sha256.len() as u64).to_be_bytes());
    digest.update(rom_sha256.as_bytes());
    digest.update((bank.bank.len() as u64).to_be_bytes());
    digest.update(bank.bank.as_bytes());
    digest.update(bank.generation.to_be_bytes());
    for value in [bank.va_start, bank.va_end, bank.physical_start] {
        digest.update(value.to_be_bytes());
    }
    digest.update(bank.bytes_sha256.as_bytes());
    u64::from_be_bytes(digest.finalize()[..8].try_into().unwrap())
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Exact resident-tail identity rule used by the selected build. The caller
/// supplies the domain so game-specific historical domains remain explicit.
pub fn resident_tail_generation_id_v1(
    identity_domain: &[u8],
    rom_sha256: &str,
    image_start: u32,
    image_end: u32,
    invalidation_start: u32,
    invalidation_end: u32,
    image_sha256: [u8; 32],
) -> u64 {
    let mut digest = Sha256::new();
    digest.update(identity_domain);
    digest.update((rom_sha256.len() as u64).to_be_bytes());
    digest.update(rom_sha256.as_bytes());
    for value in [image_start, image_end, invalidation_start, invalidation_end] {
        digest.update(value.to_be_bytes());
    }
    digest.update(image_sha256);
    u64::from_be_bytes(digest.finalize()[..8].try_into().unwrap())
}

fn overlay_matches(generation: &DenseAotGenerationV1, recipe: &OverlayLoadRecipeV1) -> bool {
    // A generation may cover only the TEXT extent rather than the whole loaded
    // image: the data section is mutable, and a generation digested over it
    // cannot survive the guest writing its own data. So the ROM span and load
    // end are bounded by the recipe rather than equal to it, while the section
    // boundaries below still have to agree exactly -- those are what identify
    // WHICH overlay this is.
    recipe.schema == OVERLAY_RECIPE_SCHEMA_V1
        && generation.source_rom_start == recipe.rom_start
        && generation.load_start == recipe.load_start
        && generation.load_end == recipe.text_end
        && generation.load_start < generation.load_end
        && generation.source_rom_end.checked_sub(generation.source_rom_start)
            == recipe.text_end.checked_sub(recipe.load_start)
        && generation.text_start == recipe.text_start
        && generation.text_end == recipe.text_end
        && generation.data_start == recipe.data_start
        && generation.data_end == recipe.data_end
        && generation.bss_start == recipe.bss_start
        && generation.bss_end == recipe.bss_end
        // The generation digests its text extent, so the recipe's
        // whole-image digest no longer identifies it.
        && generation.loaded_sha256 == recipe.text_sha256
}

fn topology_sha256(
    rom_sha256: &str,
    prefix: &ImmutableExecutablePrefixV1,
    generations: &[CatalogGenerationGeometryV1],
) -> String {
    let mut digest = Sha256::new();
    digest.update(b"fn64:generation-topology-catalog:v1:");
    digest.update((rom_sha256.len() as u64).to_be_bytes());
    digest.update(rom_sha256.as_bytes());
    digest.update((prefix.bank.len() as u64).to_be_bytes());
    digest.update(prefix.bank.as_bytes());
    digest.update(prefix.va_start.to_be_bytes());
    digest.update(prefix.va_end.to_be_bytes());
    for generation in generations {
        digest.update([match generation.role {
            CatalogGenerationRoleV1::ResidentTail => 0,
            CatalogGenerationRoleV1::Overlay => 1,
            CatalogGenerationRoleV1::BootCapture => 2,
            CatalogGenerationRoleV1::EvaluatedOverlay => 3,
        }]);
        digest.update((generation.name.len() as u64).to_be_bytes());
        digest.update(generation.name.as_bytes());
        digest.update((generation.materialized_bank.len() as u64).to_be_bytes());
        digest.update(generation.materialized_bank.as_bytes());
        digest.update(generation.generation_id.to_be_bytes());
        for value in [
            generation.image_start,
            generation.image_end,
            generation.invalidation_start,
            generation.invalidation_end,
        ] {
            digest.update(value.to_be_bytes());
        }
        digest.update(generation.image_sha256.as_bytes());
    }
    format!("{:x}", digest.finalize())
}

/// Validate and derive the immutable prefix, resident tail, and overlay
/// generation catalog from two independently produced ROM-bound inputs.
pub fn build_generation_topology_v1(
    rom: &NormalizedRom,
    dense_pack: &DenseAotPackV1,
    resident_bank: &str,
    resident_tail_identity_domain: &[u8],
    recipes: &[OverlayLoadRecipeV1],
) -> Result<GenerationTopologyV1, GenerationTopologyError> {
    build_generation_topology_with_boot_captures_v1(
        rom,
        dense_pack,
        resident_bank,
        resident_tail_identity_domain,
        recipes,
        &[],
    )
}

/// Validate and derive the immutable prefix, resident tail, overlay
/// generations, and generational boot-capture banks into one unified
/// ROM-bound [`GenerationTopologyV1`].
pub fn build_generation_topology_with_boot_captures_v1(
    rom: &NormalizedRom,
    dense_pack: &DenseAotPackV1,
    resident_bank: &str,
    resident_tail_identity_domain: &[u8],
    recipes: &[OverlayLoadRecipeV1],
    captured_banks: &[BootCaptureBankV1],
) -> Result<GenerationTopologyV1, GenerationTopologyError> {
    build_generation_topology_with_evaluated_overlays_v1(
        rom,
        dense_pack,
        resident_bank,
        resident_tail_identity_domain,
        recipes,
        captured_banks,
        &[],
    )
}

pub fn build_generation_topology_with_evaluated_overlays_v1(
    rom: &NormalizedRom,
    dense_pack: &DenseAotPackV1,
    resident_bank: &str,
    resident_tail_identity_domain: &[u8],
    recipes: &[OverlayLoadRecipeV1],
    captured_banks: &[BootCaptureBankV1],
    evaluated: &[EvaluatedOverlayV1],
) -> Result<GenerationTopologyV1, GenerationTopologyError> {
    if dense_pack.schema != DENSE_AOT_PACK_SCHEMA_V1 {
        return Err(GenerationTopologyError::DensePackSchema);
    }
    if dense_pack.normalized_rom_sha256 != rom.sha256 {
        return Err(GenerationTopologyError::RomIdentityMismatch);
    }
    if !valid_sha256(&rom.sha256) {
        return Err(GenerationTopologyError::InvalidDigest { field: "rom" });
    }
    let (resident, overlays) = dense_pack
        .generations
        .split_first()
        .ok_or(GenerationTopologyError::NoResidentGeneration)?;
    if overlays.len() != recipes.len() {
        return Err(GenerationTopologyError::OverlayCountMismatch {
            dense: overlays.len(),
            recipes: recipes.len(),
        });
    }
    if overlays.is_empty() && captured_banks.is_empty() && evaluated.is_empty() {
        return Err(GenerationTopologyError::NoOverlayGenerations);
    }
    if resident.name != resident_bank {
        return Err(GenerationTopologyError::ResidentBankMismatch);
    }
    if !valid_sha256(&resident.loaded_sha256) {
        return Err(GenerationTopologyError::InvalidDigest { field: "resident" });
    }
    let resident_physical = direct_mapped_physical_span(resident.load_start, resident.load_end)
        .ok_or(GenerationTopologyError::InvalidResidentSplit)?;
    let mut split = resident.load_end;
    let mut invalidation_end = resident.load_start;
    let mut generations = Vec::with_capacity(overlays.len() + captured_banks.len() + 1);
    for (index, (generation, recipe)) in overlays.iter().zip(recipes).enumerate() {
        if !overlay_matches(generation, recipe) {
            return Err(GenerationTopologyError::OverlayRecipeMismatch { index });
        }
        if !valid_sha256(&generation.loaded_sha256) {
            return Err(GenerationTopologyError::InvalidDigest { field: "overlay" });
        }
        let overlay_physical = direct_mapped_physical_span(recipe.load_start, recipe.bss_end)
            .ok_or(GenerationTopologyError::InvalidResidentSplit)?;
        if overlay_physical.start < resident_physical.end
            && resident_physical.start < overlay_physical.end
        {
            // The topology represents one resident VA interval. A second alias
            // of its physical bytes would need explicit alias-aware ownership.
            if recipe.load_start >= resident.load_end || recipe.bss_end <= resident.load_start {
                return Err(GenerationTopologyError::ResidentAliasConflict { index });
            }
            split = split.min(recipe.load_start.max(resident.load_start));
            invalidation_end = invalidation_end.max(recipe.bss_end);
        }
        generations.push(CatalogGenerationGeometryV1 {
            role: CatalogGenerationRoleV1::Overlay,
            name: generation.name.clone(),
            materialized_bank: generation.name.clone(),
            generation_id: generation.bank_id,
            image_start: generation.load_start,
            image_end: generation.load_end,
            invalidation_start: generation.load_start,
            invalidation_end: generation.bss_end,
            image_sha256: generation.loaded_sha256.clone(),
        });
    }
    for (index, bank) in captured_banks.iter().enumerate() {
        let Some(byte_len) = bank.va_end.checked_sub(bank.va_start) else {
            return Err(GenerationTopologyError::InvalidBootCaptureBank { index });
        };
        if bank.bank.trim().is_empty()
            || bank.bank == resident_bank
            || byte_len == 0
            || !bank.va_start.is_multiple_of(4)
            || !bank.va_end.is_multiple_of(4)
            || !bank.physical_start.is_multiple_of(4)
            || usize::try_from(byte_len).ok() != Some(bank.bytes.len())
        {
            return Err(GenerationTopologyError::InvalidBootCaptureBank { index });
        }
        if !valid_sha256(&bank.bytes_sha256)
            || format!("{:x}", Sha256::digest(&bank.bytes)) != bank.bytes_sha256
        {
            return Err(GenerationTopologyError::InvalidDigest {
                field: "boot_capture",
            });
        }
        let Some(physical_end) = bank.physical_start.checked_add(byte_len) else {
            return Err(GenerationTopologyError::InvalidBootCaptureBank { index });
        };
        if physical_end > MAX_BOOT_CAPTURE_RDRAM_BYTES {
            return Err(GenerationTopologyError::InvalidBootCaptureBank { index });
        }
        if bank.physical_start < resident_physical.end && resident_physical.start < physical_end {
            return Err(GenerationTopologyError::ResidentAliasConflict {
                index: overlays.len() + index,
            });
        }
        generations.push(CatalogGenerationGeometryV1 {
            role: CatalogGenerationRoleV1::BootCapture,
            name: bank.bank.clone(),
            materialized_bank: bank.bank.clone(),
            generation_id: boot_capture_generation_id_v1(&rom.sha256, bank),
            image_start: bank.va_start,
            image_end: bank.va_end,
            invalidation_start: bank.va_start,
            invalidation_end: bank.va_end,
            image_sha256: bank.bytes_sha256.clone(),
        });
    }
    for (index, stage) in evaluated.iter().enumerate() {
        let invalid = GenerationTopologyError::InvalidEvaluatedOverlay { index };
        let span = stage.physical_span().ok_or(invalid.clone())?;
        if span.start < resident_physical.end && resident_physical.start < span.end {
            return Err(GenerationTopologyError::ResidentAliasConflict {
                index: overlays.len() + captured_banks.len() + index,
            });
        }
        let captures_disjoint = captured_banks.iter().all(|bank| {
            bank.va_end
                .checked_sub(bank.va_start)
                .and_then(|len| bank.physical_start.checked_add(len))
                .is_some_and(|cap_end| span.end <= bank.physical_start || cap_end <= span.start)
        });
        let caller_overlay_ok = matches!(
            stage.image.receipt().evaluator,
            crate::facts::MaterializationEvaluatorV1::OverlayBssSelfMaterializeV1 { .. }
        ) && overlays.iter().zip(recipes).any(|(caller, caller_recipe)| {
            caller.name == stage.caller
                && caller.loaded_sha256 == stage.caller_digest
                && stage.start >= caller_recipe.bss_start
                && stage.bss_end <= caller_recipe.bss_end
                && (stage.bss_end <= caller_recipe.text_start
                    || stage.start >= caller_recipe.text_end)
        }) && overlays.iter().all(|other| {
            direct_mapped_physical_span(other.load_start, other.load_end)
                .is_some_and(|other_text| span.end <= other_text.start || other_text.end <= span.start)
        });
        let caller_boot_stage2_alias_ok = matches!(
            stage.image.receipt().evaluator,
            crate::facts::MaterializationEvaluatorV1::BootStage2SelfMaterializeV1 {
                output_phys_start: Some(_),
                ..
            }
        ) && overlays.is_empty()
            && evaluated[..index].iter().any(|caller| {
                caller.bank == stage.caller
                    && format!("{:x}", Sha256::digest(caller.input().bytes)) == stage.caller_digest
                    && matches!(
                        caller.image.receipt().evaluator,
                        crate::facts::MaterializationEvaluatorV1::BootStage2SelfMaterializeV1 {
                            output_phys_start: None,
                            ..
                        }
                    )
                    && caller.physical_span() == Some(span.clone())
                    && (stage.bss_end <= caller.start || caller.bss_end <= stage.start)
            });
        let caller_ok = if stage.caller == resident_bank {
            overlays.is_empty() && resident.loaded_sha256 == stage.caller_digest && captures_disjoint
        } else if caller_overlay_ok || caller_boot_stage2_alias_ok {
            captures_disjoint
        } else {
            overlays.is_empty()
                && captures_disjoint
                && captured_banks.iter().any(|caller| {
                    caller.bank == stage.caller && caller.bytes_sha256 == stage.caller_digest
                })
        };
        if !caller_ok
            || crate::materialized_image::rederive_materialized_image_v1(
                rom,
                &crate::FactDb::new(),
                stage.image.receipt(),
                Default::default(),
            )
            .as_ref()
                != Ok(&stage.image)
        {
            return Err(invalid);
        }
        // A shorter live digest could also match the prefix of a longer load.
        let text = stage.input().bytes;
        if evaluated[..index].iter().any(|other| {
            let prior = other.input().bytes;
            other.start == stage.start && (text.starts_with(prior) || prior.starts_with(text))
        }) {
            return Err(invalid);
        }
        let receipt = stage.image.receipt();
        let mut digest = Sha256::new();
        digest.update(b"fn64:evaluated-overlay:v1:");
        digest.update(rom.sha256.as_bytes());
        digest.update(crate::facts::evaluated_image_receipt_sha256_v1(receipt));
        for va in [stage.start, stage.text_end, stage.bss_end] {
            digest.update(va.to_be_bytes());
        }
        generations.push(CatalogGenerationGeometryV1 {
            role: CatalogGenerationRoleV1::EvaluatedOverlay,
            name: stage.bank.clone(),
            materialized_bank: stage.bank.clone(),
            generation_id: u64::from_be_bytes(digest.finalize()[..8].try_into().unwrap()),
            image_start: stage.start,
            image_end: stage.text_end,
            invalidation_start: stage.start,
            invalidation_end: stage.bss_end,
            image_sha256: format!("{:x}", Sha256::digest(text)),
        });
    }
    // Only writes intersecting the resident image contribute to its tail.
    // A disjoint slot cannot extend that tail or require an empty generation.
    if split < resident.load_end {
        let tail_image_end = resident.load_end.min(invalidation_end);
        let tail_rom_start = resident
            .source_rom_start
            .checked_add(split - resident.load_start)
            .ok_or(GenerationTopologyError::ResidentTailOutsideRom)?;
        let tail_rom_end = tail_rom_start
            .checked_add(tail_image_end - split)
            .filter(|end| *end <= resident.source_rom_end)
            .ok_or(GenerationTopologyError::ResidentTailOutsideRom)?;
        let tail_bytes = rom
            .bytes
            .get(tail_rom_start as usize..tail_rom_end as usize)
            .ok_or(GenerationTopologyError::ResidentTailOutsideRom)?;
        let digest = Sha256::digest(tail_bytes);
        generations.push(CatalogGenerationGeometryV1 {
            role: CatalogGenerationRoleV1::ResidentTail,
            name: format!("{resident_bank}:resident_tail"),
            materialized_bank: resident_bank.to_owned(),
            generation_id: resident_tail_generation_id_v1(
                resident_tail_identity_domain,
                &rom.sha256,
                split,
                tail_image_end,
                split,
                invalidation_end,
                digest.into(),
            ),
            image_start: split,
            image_end: tail_image_end,
            invalidation_start: split,
            invalidation_end,
            image_sha256: format!("{digest:x}"),
        });
    }
    let mut expected_inputs = vec![DenseAotGenerationInput {
        name: resident_bank,
        source_rom_start: resident.source_rom_start,
        source_rom_end: resident.source_rom_end,
        load_start: resident.load_start,
        text_start: resident.text_start,
        text_end: resident.text_end,
        data_start: resident.data_start,
        data_end: resident.data_end,
        bss_start: resident.bss_start,
        bss_end: resident.bss_end,
    }];
    expected_inputs.extend(overlays.iter().zip(recipes).map(|(generation, recipe)| {
        DenseAotGenerationInput::from((generation.name.as_str(), recipe))
    }));
    let expected_pack = build_dense_aot_pack_v1(rom, &expected_inputs)
        .map_err(|_| GenerationTopologyError::DensePackMismatch)?;
    if &expected_pack != dense_pack {
        return Err(GenerationTopologyError::DensePackMismatch);
    }
    generations.sort_by_key(|generation| {
        (
            generation.role,
            generation.generation_id,
            generation.name.clone(),
        )
    });
    let mut names = BTreeSet::new();
    let mut ids = BTreeSet::new();
    for generation in &generations {
        if !names.insert(generation.name.clone()) {
            return Err(GenerationTopologyError::DuplicateName {
                name: generation.name.clone(),
            });
        }
        if !ids.insert(generation.generation_id) {
            return Err(GenerationTopologyError::DuplicateGenerationId {
                generation_id: generation.generation_id,
            });
        }
    }
    let immutable_prefix = ImmutableExecutablePrefixV1 {
        bank: resident_bank.to_owned(),
        va_start: resident.load_start,
        va_end: split,
    };
    Ok(GenerationTopologyV1 {
        schema: GENERATION_TOPOLOGY_SCHEMA_V1.to_owned(),
        normalized_rom_sha256: rom.sha256.clone(),
        topology_sha256: topology_sha256(&rom.sha256, &immutable_prefix, &generations),
        immutable_prefix,
        evaluated: evaluated.to_vec(),
        generations,
    })
}

fn activate(
    topology: &GenerationTopologyV1,
    state: &CatalogGeometryStateV1,
    generation: &CatalogGenerationGeometryV1,
) -> CatalogGeometryStateV1 {
    let mut segments = Vec::with_capacity(state.active_segments.len() + 2);
    for active in &state.active_segments {
        if active.end <= generation.invalidation_start
            || active.start >= generation.invalidation_end
        {
            segments.push(*active);
            continue;
        }
        if active.start < generation.invalidation_start {
            segments.push(CatalogActiveSegmentV1 {
                start: active.start,
                end: generation.invalidation_start,
                generation_id: active.generation_id,
            });
        }
        if active.end > generation.invalidation_end {
            segments.push(CatalogActiveSegmentV1 {
                start: generation.invalidation_end,
                end: active.end,
                generation_id: active.generation_id,
            });
        }
    }
    segments.push(CatalogActiveSegmentV1 {
        start: generation.image_start,
        end: topology.executable_end(generation),
        generation_id: generation.generation_id,
    });
    segments.sort_unstable();
    CatalogGeometryStateV1 {
        active_segments: segments,
    }
}

/// Enumerate geometry-possible interval states from the resident layout
/// before overlays activate. Geometry alone does not prove runtime reachability.
fn enumerate_geometry_states_v1(
    topology: &GenerationTopologyV1,
    limits: GenerationGeometryStateSpaceLimits,
) -> Result<GenerationGeometryStateSpaceV1, GenerationTopologyError> {
    let initial = CatalogGeometryStateV1 {
        active_segments: topology
            .generations
            .iter()
            .filter(|generation| generation.role == CatalogGenerationRoleV1::ResidentTail)
            .map(|generation| CatalogActiveSegmentV1 {
                start: generation.image_start,
                end: generation.image_end,
                generation_id: generation.generation_id,
            })
            .collect(),
    };
    if limits.max_states == 0 {
        return Err(GenerationTopologyError::StateLimitExceeded {
            states: 1,
            limit: 0,
        });
    }
    let mut seen = BTreeSet::from([initial.clone()]);
    let mut pending = std::collections::VecDeque::from([initial]);
    while let Some(state) = pending.pop_front() {
        for generation in &topology.generations {
            let next = activate(topology, &state, generation);
            if seen.insert(next.clone()) {
                if seen.len() > limits.max_states {
                    return Err(GenerationTopologyError::StateLimitExceeded {
                        states: seen.len(),
                        limit: limits.max_states,
                    });
                }
                pending.push_back(next);
            }
        }
    }
    Ok(GenerationGeometryStateSpaceV1 {
        topology_sha256: topology.topology_sha256.clone(),
        states: seen.into_iter().collect(),
    })
}

fn state_owns(
    topology: &GenerationTopologyV1,
    state: &CatalogGeometryStateV1,
    bank: &str,
    pc: u32,
) -> bool {
    if topology.immutable_prefix.bank == bank
        && topology.immutable_prefix.va_start <= pc
        && pc < topology.immutable_prefix.va_end
    {
        return true;
    }
    state.active_segments.iter().any(|segment| {
        segment.start <= pc
            && pc < segment.end
            && topology.generations.iter().any(|generation| {
                generation.generation_id == segment.generation_id
                    && generation.materialized_bank == bank
                    && generation.image_start <= pc
                    && pc < generation.image_end
            })
    })
}

/// Rebuild the ROM-bound topology and its bounded geometry-only state space.
pub fn build_generation_geometry_analysis_v1(
    rom: &NormalizedRom,
    dense_pack: &DenseAotPackV1,
    resident_bank: &str,
    resident_tail_identity_domain: &[u8],
    recipes: &[OverlayLoadRecipeV1],
    limits: GenerationGeometryStateSpaceLimits,
) -> Result<GenerationGeometryAnalysisV1, GenerationTopologyError> {
    let topology = build_generation_topology_v1(
        rom,
        dense_pack,
        resident_bank,
        resident_tail_identity_domain,
        recipes,
    )?;
    let state_space = enumerate_geometry_states_v1(&topology, limits)?;
    Ok(GenerationGeometryAnalysisV1 {
        topology,
        state_space,
    })
}

pub fn dense_aot_pack_sha256_v1(pack: &DenseAotPackV1) -> [u8; 32] {
    let bytes = serde_json::to_vec(pack).expect("dense AOT pack serialization is infallible");
    let mut digest = Sha256::new();
    digest.update(b"fn64:dense-aot-pack-canonical:v1:");
    digest.update((bytes.len() as u64).to_be_bytes());
    digest.update(bytes);
    digest.finalize().into()
}

fn catalog_definition_sha256_v1(evidence: &BackedGenerationCatalogEvidenceV1) -> [u8; 32] {
    fn update_len(digest: &mut Sha256, len: usize) {
        digest.update((len as u64).to_be_bytes());
    }
    let mut digest = Sha256::new();
    let schema = BACKED_GENERATION_CATALOG_EVIDENCE_SCHEMA_V1.as_bytes();
    update_len(&mut digest, schema.len());
    digest.update(schema);
    update_len(&mut digest, evidence.generations.len());
    for generation in &evidence.generations {
        digest.update(generation.generation.get().to_be_bytes());
        digest.update(generation.image_start.get().to_be_bytes());
        digest.update(generation.image_end.get().to_be_bytes());
        digest.update(generation.invalidation_start.get().to_be_bytes());
        digest.update(generation.invalidation_end.get().to_be_bytes());
        digest.update(generation.expected_sha256);
        update_len(&mut digest, generation.shards.len());
        for shard in &generation.shards {
            digest.update(shard.bank().get().to_be_bytes());
            digest.update(shard.start().get().to_be_bytes());
            digest.update(shard.end().get().to_be_bytes());
        }
    }
    update_len(&mut digest, evidence.backings.len());
    for backing in &evidence.backings {
        digest.update(backing.generation.get().to_be_bytes());
        update_len(&mut digest, backing.spans.len());
        for span in &backing.spans {
            digest.update(span.virtual_start().get().to_be_bytes());
            digest.update(span.physical_start().to_be_bytes());
            digest.update(span.byte_len().to_be_bytes());
        }
    }
    digest.finalize().into()
}

fn parse_sha256(value: &str) -> Option<[u8; 32]> {
    if !valid_sha256(value) {
        return None;
    }
    let mut result = [0; 32];
    for (index, byte) in result.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(result)
}

fn generation_bytes<'a>(
    rom: &'a NormalizedRom,
    dense_pack: &DenseAotPackV1,
    topology: &'a GenerationTopologyV1,
    captured_banks: &'a [BootCaptureBankV1],
    generation: &CatalogGenerationGeometryV1,
) -> Option<&'a [u8]> {
    if topology.normalized_rom_sha256 != rom.sha256 {
        return None;
    }
    let bytes = if generation.role == CatalogGenerationRoleV1::EvaluatedOverlay {
        topology
            .evaluated
            .iter()
            .find(|e| e.bank == generation.materialized_bank)?
            .input()
            .bytes
    } else if generation.role == CatalogGenerationRoleV1::BootCapture {
        let mut matches = captured_banks
            .iter()
            .filter(|bank| bank.bank == generation.materialized_bank);
        let bank = matches.next()?;
        if matches.next().is_some()
            || bank.va_start != generation.image_start
            || bank.va_end != generation.image_end
        {
            return None;
        }
        bank.bytes.as_slice()
    } else {
        let dense = if generation.role == CatalogGenerationRoleV1::ResidentTail {
            dense_pack.generations.first()?
        } else {
            dense_pack
                .generations
                .iter()
                .find(|dense| dense.name == generation.materialized_bank)?
        };
        let offset = generation.image_start.checked_sub(dense.load_start)?;
        let rom_start = dense.source_rom_start.checked_add(offset)?;
        let byte_len = generation.image_end.checked_sub(generation.image_start)?;
        let rom_end = rom_start.checked_add(byte_len)?;
        rom.bytes.get(rom_start as usize..rom_end as usize)?
    };
    (Sha256::digest(bytes).as_slice() == parse_sha256(&generation.image_sha256)?.as_slice())
        .then_some(bytes)
}

fn backing_physical_at(
    evidence: &BackedGenerationCatalogEvidenceV1,
    generation_id: u64,
    va: u32,
) -> Option<u32> {
    evidence
        .backings
        .iter()
        .find(|backing| backing.generation.get() == generation_id)?
        .spans
        .iter()
        .find_map(|span| {
            let start = span.virtual_start().get();
            let end = start.checked_add(span.byte_len())?;
            (start <= va && va < end).then(|| span.physical_start() + (va - start))
        })
}

fn backing_covers_invalidation(
    evidence: &BackedGenerationCatalogEvidenceV1,
    generation: &CatalogGenerationGeometryV1,
) -> bool {
    let Some(backing) = evidence
        .backings
        .iter()
        .find(|backing| backing.generation.get() == generation.generation_id)
    else {
        return false;
    };
    let mut cursor = generation.invalidation_start;
    for span in &backing.spans {
        if span.virtual_start().get() != cursor {
            return false;
        }
        let Some(end) = cursor.checked_add(span.byte_len()) else {
            return false;
        };
        cursor = end;
    }
    cursor == generation.invalidation_end
}

fn topology_matches_dense_and_catalog(
    rom: &NormalizedRom,
    dense_pack: &DenseAotPackV1,
    topology: &GenerationTopologyV1,
    captured_banks: &[BootCaptureBankV1],
    catalog: &BackedGenerationCatalogEvidenceV1,
) -> bool {
    if topology.schema != GENERATION_TOPOLOGY_SCHEMA_V1
        || topology.normalized_rom_sha256 != rom.sha256
        || dense_pack.schema != DENSE_AOT_PACK_SCHEMA_V1
        || dense_pack.normalized_rom_sha256 != rom.sha256
        || topology.topology_sha256
            != topology_sha256(
                &topology.normalized_rom_sha256,
                &topology.immutable_prefix,
                &topology.generations,
            )
        || catalog.schema != BACKED_GENERATION_CATALOG_EVIDENCE_SCHEMA_V1
        || topology.generations.len() != catalog.generations.len()
        || topology.generations.len() != catalog.backings.len()
    {
        return false;
    }
    topology.generations.iter().all(|generation| {
        let Some(runtime) = catalog
            .generations
            .iter()
            .find(|runtime| runtime.generation.get() == generation.generation_id)
        else {
            return false;
        };
        if !topology.evaluated.is_empty() {
            let physical = match generation.role {
                CatalogGenerationRoleV1::EvaluatedOverlay => {
                    let Some(stage) = topology
                        .evaluated
                        .iter()
                        .find(|e| e.bank == generation.materialized_bank)
                    else {
                        return false;
                    };
                    let Some(span) = stage.physical_span() else {
                        return false;
                    };
                    span.start
                }
                CatalogGenerationRoleV1::Overlay | CatalogGenerationRoleV1::ResidentTail => {
                    generation.invalidation_start & 0x1fff_ffff
                }
                CatalogGenerationRoleV1::BootCapture => {
                    let Some(bank) = captured_banks
                        .iter()
                        .find(|b| b.bank == generation.materialized_bank)
                    else {
                        return false;
                    };
                    if boot_capture_generation_id_v1(&rom.sha256, bank) != generation.generation_id
                    {
                        return false;
                    }
                    bank.physical_start
                }
            };
            let Some(backing) = catalog
                .backings
                .iter()
                .find(|b| b.generation == runtime.generation)
            else {
                return false;
            };
            if backing.spans.len() != 1
                || backing.spans[0].physical_start() != physical
                || runtime
                    .shards
                    .last()
                    .map(|s| s.end().get().min(generation.image_end))
                    != Some(topology.executable_end(generation))
            {
                return false;
            }
        }
        runtime.image_start.get() == generation.image_start
            && runtime.image_end.get() == generation.image_end
            && runtime.invalidation_start.get() == generation.invalidation_start
            && runtime.invalidation_end.get() == generation.invalidation_end
            && Some(runtime.expected_sha256) == parse_sha256(&generation.image_sha256)
            && generation_bytes(rom, dense_pack, topology, captured_banks, generation).is_some()
            && backing_covers_invalidation(catalog, generation)
    })
}

fn instruction_may_write_memory(instruction: Instruction) -> bool {
    matches!(
        instruction,
        Instruction::Sb { .. }
            | Instruction::Sh { .. }
            | Instruction::Sw { .. }
            | Instruction::Swl { .. }
            | Instruction::Swr { .. }
            | Instruction::Sd { .. }
            | Instruction::Sdl { .. }
            | Instruction::Sdr { .. }
            | Instruction::Sc { .. }
            | Instruction::Scd { .. }
            | Instruction::Swc1 { .. }
            | Instruction::Sdc1 { .. }
            | Instruction::Unknown { .. }
            | Instruction::ReservedCop0 { .. }
            | Instruction::ReservedCop1 { .. }
    )
}

fn direct_transfer_matches(word: u32, pc: u32, request: &ExactTransferRequestV1) -> bool {
    let opcode = word >> 26;
    let kind_matches = match request.kind {
        ExactTransferKindV1::Call => opcode == 3,
        ExactTransferKindV1::Jump => opcode == 2,
    };
    let target = (pc.wrapping_add(4) & 0xf000_0000) | ((word & 0x03ff_ffff) << 2);
    kind_matches && target == request.target_pc
}

fn generations_conflict_on_physical_byte(
    rom: &NormalizedRom,
    dense_pack: &DenseAotPackV1,
    topology: &GenerationTopologyV1,
    captured_banks: &[BootCaptureBankV1],
    catalog: &BackedGenerationCatalogEvidenceV1,
    source: &CatalogGenerationGeometryV1,
    target: &CatalogGenerationGeometryV1,
) -> bool {
    if source.generation_id == target.generation_id {
        return false;
    }
    let Some(source_bytes) = generation_bytes(rom, dense_pack, topology, captured_banks, source)
    else {
        return false;
    };
    let Some(target_bytes) = generation_bytes(rom, dense_pack, topology, captured_banks, target)
    else {
        return false;
    };
    let source_physical = source_bytes
        .iter()
        .enumerate()
        .filter_map(|(offset, byte)| {
            let va = source
                .image_start
                .checked_add(u32::try_from(offset).ok()?)?;
            Some((
                backing_physical_at(catalog, source.generation_id, va)?,
                *byte,
            ))
        })
        .collect::<BTreeMap<_, _>>();
    target_bytes.iter().enumerate().any(|(offset, byte)| {
        let Some(va) = target
            .image_start
            .checked_add(u32::try_from(offset).ok().unwrap_or(u32::MAX))
        else {
            return false;
        };
        let Some(physical) = backing_physical_at(catalog, target.generation_id, va) else {
            return false;
        };
        source_physical
            .get(&physical)
            .is_some_and(|source_byte| source_byte != byte)
    })
}

/// Verify one direct transfer against the immutable ROM, dense pack, topology,
/// and backed runtime catalog definition. Runtime activation observations and
/// geometry-state enumeration are intentionally absent from this constructor.
pub fn validate_catalog_bound_exact_transfer_context_v1<'a>(
    rom: &'a NormalizedRom,
    dense_pack: &'a DenseAotPackV1,
    topology: &'a GenerationTopologyV1,
    catalog: &BackedPrecompiledGenerationCatalogV1,
) -> Result<ValidatedCatalogBoundExactTransferContextV1<'a>, CatalogBoundExactTransferErrorV1> {
    validate_catalog_bound_exact_transfer_context_with_boot_captures_v1(
        rom,
        dense_pack,
        topology,
        catalog,
        &[],
    )
}

/// Variant of [`validate_catalog_bound_exact_transfer_context_v1`] that also
/// supplies validated generational boot-capture banks for `BootCapture`
/// generations in `topology`.
pub fn validate_catalog_bound_exact_transfer_context_with_boot_captures_v1<'a>(
    rom: &'a NormalizedRom,
    dense_pack: &'a DenseAotPackV1,
    topology: &'a GenerationTopologyV1,
    catalog: &BackedPrecompiledGenerationCatalogV1,
    captured_banks: &'a [BootCaptureBankV1],
) -> Result<ValidatedCatalogBoundExactTransferContextV1<'a>, CatalogBoundExactTransferErrorV1> {
    let evidence = catalog.evidence_snapshot();
    let definition = catalog.canonical_definition_sha256();
    validate_catalog_bound_exact_transfer_inputs_v1(
        rom,
        dense_pack,
        topology,
        captured_banks,
        &evidence,
        definition,
    )?;
    Ok(ValidatedCatalogBoundExactTransferContextV1 {
        rom,
        dense_pack,
        topology,
        captured_banks,
        catalog: evidence,
        catalog_definition_sha256: definition,
    })
}

// Evidence-only fixtures may exercise the verifier's classification rules, but
// production capability minting must enter through
// `validate_catalog_bound_exact_transfer_context_v1` and therefore a real
// `BackedPrecompiledGenerationCatalogV1`. Keeping this wrapper test-only makes
// a caller-authored evidence snapshot structurally unable to mint authority.
#[cfg(test)]
fn verify_catalog_bound_exact_transfer_v1(
    rom: &NormalizedRom,
    dense_pack: &DenseAotPackV1,
    topology: &GenerationTopologyV1,
    catalog: &BackedGenerationCatalogEvidenceV1,
    catalog_definition_sha256: [u8; 32],
    request: ExactTransferRequestV1,
) -> Result<CatalogBoundExactTransferResolutionV1, CatalogBoundExactTransferErrorV1> {
    validate_catalog_bound_exact_transfer_inputs_v1(
        rom,
        dense_pack,
        topology,
        &[],
        catalog,
        catalog_definition_sha256,
    )?;
    verify_catalog_bound_exact_transfer_prevalidated_v1(
        rom,
        dense_pack,
        topology,
        &[],
        catalog,
        catalog_definition_sha256,
        request,
    )
}

fn validate_catalog_bound_exact_transfer_inputs_v1(
    rom: &NormalizedRom,
    dense_pack: &DenseAotPackV1,
    topology: &GenerationTopologyV1,
    captured_banks: &[BootCaptureBankV1],
    catalog: &BackedGenerationCatalogEvidenceV1,
    catalog_definition_sha256: [u8; 32],
) -> Result<(), CatalogBoundExactTransferErrorV1> {
    if dense_pack.normalized_rom_sha256 != rom.sha256
        || topology.normalized_rom_sha256 != rom.sha256
    {
        return Err(CatalogBoundExactTransferErrorV1::RomIdentityMismatch);
    }
    if topology.topology_sha256
        != topology_sha256(
            &topology.normalized_rom_sha256,
            &topology.immutable_prefix,
            &topology.generations,
        )
    {
        return Err(CatalogBoundExactTransferErrorV1::TopologyIdentityMismatch);
    }
    if dense_pack.schema != DENSE_AOT_PACK_SCHEMA_V1 {
        return Err(CatalogBoundExactTransferErrorV1::DensePackMismatch);
    }
    if catalog.schema != BACKED_GENERATION_CATALOG_EVIDENCE_SCHEMA_V1 {
        return Err(CatalogBoundExactTransferErrorV1::CatalogSchema);
    }
    if catalog_definition_sha256_v1(catalog) != catalog_definition_sha256 {
        return Err(CatalogBoundExactTransferErrorV1::CatalogDefinitionDigestMismatch);
    }
    if !topology_matches_dense_and_catalog(rom, dense_pack, topology, captured_banks, catalog) {
        return Err(CatalogBoundExactTransferErrorV1::CatalogTopologyMismatch);
    }
    Ok(())
}

fn evaluated_target_is_delay_slot(stage: &EvaluatedOverlayV1, target_pc: u32) -> bool {
    let Some(offset) = target_pc.checked_sub(stage.start) else {
        return false;
    };
    if offset < 4 || !offset.is_multiple_of(4) {
        return false;
    }
    let prev_off = (offset - 4) as usize;
    let Some(prev_bytes) = stage.input().bytes.get(prev_off..prev_off + 4) else {
        return false;
    };
    let prev_word = u32::from_be_bytes([
        prev_bytes[0],
        prev_bytes[1],
        prev_bytes[2],
        prev_bytes[3],
    ]);
    decode(prev_word).has_delay_slot()
}

fn verify_catalog_bound_exact_transfer_prevalidated_v1(
    rom: &NormalizedRom,
    dense_pack: &DenseAotPackV1,
    topology: &GenerationTopologyV1,
    captured_banks: &[BootCaptureBankV1],
    catalog: &BackedGenerationCatalogEvidenceV1,
    catalog_definition_sha256: [u8; 32],
    request: ExactTransferRequestV1,
) -> Result<CatalogBoundExactTransferResolutionV1, CatalogBoundExactTransferErrorV1> {
    let targets_evaluated = topology
        .evaluated
        .iter()
        .any(|e| e.start <= request.target_pc && request.target_pc < e.bss_end);
    if targets_evaluated
        && request.source_bank == topology.immutable_prefix.bank
        && topology.immutable_prefix.va_start <= request.source_pc
        && request.source_pc < topology.immutable_prefix.va_end
        && topology
            .evaluated
            .iter()
            .any(|e| e.caller == topology.immutable_prefix.bank)
    {
        let resident = dense_pack
            .generations
            .first()
            .ok_or(CatalogBoundExactTransferErrorV1::DensePackMismatch)?;
        if resident.name != topology.immutable_prefix.bank
            || resident.load_start != topology.immutable_prefix.va_start
            || resident.load_end < topology.immutable_prefix.va_end
        {
            return Err(CatalogBoundExactTransferErrorV1::DensePackMismatch);
        }
        let resident_bytes = rom
            .bytes
            .get(resident.source_rom_start as usize..resident.source_rom_end as usize)
            .ok_or(CatalogBoundExactTransferErrorV1::SourceSiteOutsideImage)?;
        if Sha256::digest(resident_bytes).as_slice()
            != parse_sha256(&resident.loaded_sha256)
                .ok_or(CatalogBoundExactTransferErrorV1::DensePackMismatch)?
                .as_slice()
        {
            return Err(CatalogBoundExactTransferErrorV1::DensePackMismatch);
        }
        let offset = usize::try_from(request.source_pc - resident.load_start)
            .map_err(|_| CatalogBoundExactTransferErrorV1::SourceSiteOutsideImage)?;
        let control = resident_bytes
            .get(offset..offset + 4)
            .ok_or(CatalogBoundExactTransferErrorV1::SourceSiteOutsideImage)?;
        let delay = resident_bytes
            .get(offset + 4..offset + 8)
            .ok_or(CatalogBoundExactTransferErrorV1::MissingDelayWord)?;
        let control = u32::from_be_bytes([control[0], control[1], control[2], control[3]]);
        let delay = u32::from_be_bytes([delay[0], delay[1], delay[2], delay[3]]);
        let is_boot_stage2_transfer = topology.evaluated.iter().any(|stage| {
            stage.caller == resident.name
                && stage.caller_digest == resident.loaded_sha256
                && matches!(
                    stage.image.receipt().evaluator,
                    crate::facts::MaterializationEvaluatorV1::BootStage2SelfMaterializeV1 {
                        transfer_pc,
                        target_va,
                        ..
                    } if transfer_pc == request.source_pc && target_va == request.target_pc
                )
        });
        let control_ok = direct_transfer_matches(control, request.source_pc, &request)
            || (is_boot_stage2_transfer
                && match request.kind {
                    ExactTransferKindV1::Call => matches!(decode(control), Instruction::Jalr { .. }),
                    ExactTransferKindV1::Jump => matches!(decode(control), Instruction::Jr { .. }),
                });
        if !control_ok {
            return Err(CatalogBoundExactTransferErrorV1::TransferEncodingMismatch);
        }
        // Guarded calls from the immutable resident prefix always emit
        // `BlockExit::ResolveCall` wrapped in `finalize_executable_write_exit`,
        // so any delay-slot store commits and triggers write-watch invalidation
        // before the runtime catalog verifies the live `.text` SHA-256. Still
        // reject prohibited, unknown, or reserved delay-slot instructions.
        let decoded_delay = decode(delay);
        if decoded_delay.is_prohibited_in_delay_slot()
            || matches!(
                decoded_delay,
                Instruction::Unknown { .. }
                    | Instruction::ReservedCop0 { .. }
                    | Instruction::ReservedCop1 { .. }
            )
        {
            return Err(CatalogBoundExactTransferErrorV1::ControlOrDelayMayWriteMemory {
                pc: request.source_pc + 4,
            });
        }
        let mut members = Vec::new();
        for stage in &topology.evaluated {
            if request.target_pc < stage.start
                || request.target_pc >= stage.text_end
                || evaluated_target_is_delay_slot(stage, request.target_pc)
            {
                continue;
            }
            let kind_ok = match &stage.image.receipt().evaluator {
                crate::facts::MaterializationEvaluatorV1::BootStage2SelfMaterializeV1 {
                    transfer_pc,
                    target_va,
                    ..
                } => {
                    *transfer_pc == request.source_pc
                        && *target_va == request.target_pc
                        && matches!(
                            request.kind,
                            ExactTransferKindV1::Call | ExactTransferKindV1::Jump
                        )
                }
                _ => request.kind == ExactTransferKindV1::Call,
            };
            if stage.caller != resident.name
                || stage.caller_digest != resident.loaded_sha256
                || !kind_ok
            {
                continue;
            }
            let target = topology
                .generations
                .iter()
                .find(|g| {
                    g.role == CatalogGenerationRoleV1::EvaluatedOverlay
                        && g.materialized_bank == stage.bank
                })
                .ok_or(CatalogBoundExactTransferErrorV1::CatalogTopologyMismatch)?;
            members.push(CatalogBoundExactTransferV1 {
                schema: CATALOG_BOUND_EXACT_TRANSFER_SCHEMA_V1,
                normalized_rom_sha256: rom.sha256.clone(),
                dense_pack_sha256: dense_aot_pack_sha256_v1(dense_pack),
                topology_sha256: topology.topology_sha256.clone(),
                catalog_definition_sha256,
                source_generation: 0,
                source_bank: request.source_bank.clone(),
                source_pc: request.source_pc,
                kind: request.kind,
                target_pc: request.target_pc,
                target_generation: target.generation_id,
                target_bank: target.materialized_bank.clone(),
            });
        }
        return Ok(if members.is_empty() {
            CatalogBoundExactTransferResolutionV1::ActivationMiss {
                request,
                excluded_generations: vec![],
            }
        } else {
            CatalogBoundExactTransferResolutionV1::Guarded(GuardedTransfersV1(members))
        });
    }

    let source_generations = topology
        .generations
        .iter()
        .filter(|generation| {
            generation.materialized_bank == request.source_bank
                && generation.image_start <= request.source_pc
                && request.source_pc < topology.executable_end(generation)
        })
        .collect::<Vec<_>>();
    let [source] = source_generations.as_slice() else {
        return Err(
            CatalogBoundExactTransferErrorV1::SourceNotExactlyOneGeneration {
                count: source_generations.len(),
            },
        );
    };
    if !backing_covers_invalidation(catalog, source) {
        return Err(CatalogBoundExactTransferErrorV1::SourceBackingIncomplete);
    }
    let source_bytes = generation_bytes(rom, dense_pack, topology, captured_banks, source)
        .ok_or(CatalogBoundExactTransferErrorV1::SourceSiteOutsideImage)?;
    let offset = usize::try_from(request.source_pc - source.image_start)
        .map_err(|_| CatalogBoundExactTransferErrorV1::SourceSiteOutsideImage)?;
    let control = source_bytes
        .get(offset..offset + 4)
        .ok_or(CatalogBoundExactTransferErrorV1::SourceSiteOutsideImage)?;
    let delay = source_bytes
        .get(offset + 4..offset + 8)
        .ok_or(CatalogBoundExactTransferErrorV1::MissingDelayWord)?;
    let control = u32::from_be_bytes(control.try_into().unwrap());
    let delay = u32::from_be_bytes(delay.try_into().unwrap());
    let is_overlay_self_materialize_call = targets_evaluated
        && source.role == CatalogGenerationRoleV1::Overlay
        && request.kind == ExactTransferKindV1::Call
        && topology.evaluated.iter().any(|stage| {
            stage.caller == source.materialized_bank
                && stage.caller_digest == source.image_sha256
                && matches!(
                    stage.image.receipt().evaluator,
                    crate::facts::MaterializationEvaluatorV1::OverlayBssSelfMaterializeV1 {
                        transfer_pc,
                        output_va_start,
                        ..
                    } if transfer_pc == request.source_pc && output_va_start == request.target_pc
                )
        });
    let is_boot_stage2_alias_transfer = targets_evaluated
        && source.role == CatalogGenerationRoleV1::EvaluatedOverlay
        && topology.evaluated.iter().any(|stage| {
            stage.caller == source.materialized_bank
                && stage.caller_digest == source.image_sha256
                && stage.start <= request.target_pc
                && request.target_pc < stage.text_end
                && matches!(
                    stage.image.receipt().evaluator,
                    crate::facts::MaterializationEvaluatorV1::BootStage2SelfMaterializeV1 {
                        output_phys_start: Some(_),
                        ..
                    }
                )
        });
    if is_overlay_self_materialize_call || is_boot_stage2_alias_transfer {
        let control_ok = direct_transfer_matches(control, request.source_pc, &request)
            || match request.kind {
                ExactTransferKindV1::Call => matches!(decode(control), Instruction::Jalr { .. }),
                ExactTransferKindV1::Jump => matches!(decode(control), Instruction::Jr { .. }),
            };
        if !control_ok {
            return Err(CatalogBoundExactTransferErrorV1::TransferEncodingMismatch);
        }
        let decoded_delay = decode(delay);
        if decoded_delay.is_prohibited_in_delay_slot()
            || matches!(
                decoded_delay,
                Instruction::Unknown { .. }
                    | Instruction::ReservedCop0 { .. }
                    | Instruction::ReservedCop1 { .. }
            )
        {
            return Err(CatalogBoundExactTransferErrorV1::ControlOrDelayMayWriteMemory {
                pc: request.source_pc + 4,
            });
        }
    } else {
        if !direct_transfer_matches(control, request.source_pc, &request) {
            return Err(CatalogBoundExactTransferErrorV1::TransferEncodingMismatch);
        }
        for (pc, word) in [(request.source_pc, control), (request.source_pc + 4, delay)] {
            if instruction_may_write_memory(decode(word)) {
                return Err(CatalogBoundExactTransferErrorV1::ControlOrDelayMayWriteMemory { pc });
            }
        }
    }

    let capability = |target: &CatalogGenerationGeometryV1| CatalogBoundExactTransferV1 {
        schema: CATALOG_BOUND_EXACT_TRANSFER_SCHEMA_V1,
        normalized_rom_sha256: rom.sha256.clone(),
        dense_pack_sha256: dense_aot_pack_sha256_v1(dense_pack),
        topology_sha256: topology.topology_sha256.clone(),
        catalog_definition_sha256,
        source_generation: source.generation_id,
        source_bank: request.source_bank.clone(),
        source_pc: request.source_pc,
        kind: request.kind,
        target_pc: request.target_pc,
        target_generation: target.generation_id,
        target_bank: target.materialized_bank.clone(),
    };
    if targets_evaluated {
        let mut members = Vec::new();
        for stage in &topology.evaluated {
            if request.target_pc < stage.start
                || request.target_pc >= stage.text_end
                || evaluated_target_is_delay_slot(stage, request.target_pc)
            {
                continue;
            }
            let role_ok = match source.role {
                CatalogGenerationRoleV1::BootCapture => request.kind == ExactTransferKindV1::Call,
                CatalogGenerationRoleV1::Overlay => {
                    request.kind == ExactTransferKindV1::Call
                        && matches!(
                            stage.image.receipt().evaluator,
                            crate::facts::MaterializationEvaluatorV1::OverlayBssSelfMaterializeV1 {
                                transfer_pc,
                                output_va_start,
                                ..
                            } if transfer_pc == request.source_pc && output_va_start == request.target_pc
                        )
                }
                CatalogGenerationRoleV1::EvaluatedOverlay => {
                    matches!(
                        request.kind,
                        ExactTransferKindV1::Call | ExactTransferKindV1::Jump
                    ) && matches!(
                        stage.image.receipt().evaluator,
                        crate::facts::MaterializationEvaluatorV1::BootStage2SelfMaterializeV1 {
                            output_phys_start: Some(_),
                            ..
                        }
                    )
                }
                CatalogGenerationRoleV1::ResidentTail => false,
            };
            if !role_ok
                || stage.caller != source.materialized_bank
                || stage.caller_digest != source.image_sha256
            {
                continue;
            }
            let target = topology
                .generations
                .iter()
                .find(|g| {
                    g.role == CatalogGenerationRoleV1::EvaluatedOverlay
                        && g.materialized_bank == stage.bank
                })
                .ok_or(CatalogBoundExactTransferErrorV1::CatalogTopologyMismatch)?;
            members.push(capability(target));
        }
        return Ok(if members.is_empty() {
            CatalogBoundExactTransferResolutionV1::ActivationMiss {
                request,
                excluded_generations: vec![],
            }
        } else {
            CatalogBoundExactTransferResolutionV1::Guarded(GuardedTransfersV1(members))
        });
    }
    let targets = topology
        .generations
        .iter()
        .filter(|generation| {
            generation.image_start <= request.target_pc && request.target_pc < generation.image_end
        })
        .collect::<Vec<_>>();
    let mut excluded_generations = Vec::new();
    let mut compatible = Vec::new();
    for target in targets {
        if generations_conflict_on_physical_byte(
            rom,
            dense_pack,
            topology,
            captured_banks,
            catalog,
            source,
            target,
        ) {
            excluded_generations.push(target.generation_id);
        } else {
            compatible.push(target);
        }
    }
    excluded_generations.sort_unstable();
    compatible.sort_by_key(|generation| generation.generation_id);
    match compatible.as_slice() {
        [target] => Ok(CatalogBoundExactTransferResolutionV1::Authorized(
            capability(target),
        )),
        [] => Ok(CatalogBoundExactTransferResolutionV1::ActivationMiss {
            request,
            excluded_generations,
        }),
        many => Ok(CatalogBoundExactTransferResolutionV1::Ambiguous {
            request,
            compatible_generations: many
                .iter()
                .map(|generation| generation.generation_id)
                .collect(),
        }),
    }
}

#[cfg(test)]
mod tests;

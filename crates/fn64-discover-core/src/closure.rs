//! Execution-closure scoreboard: a pure MEASUREMENT layer over the facts an
//! already-composed [`ProgramSnapshotV1`] carries.
//!
//! The full-game gate (DISCOVER-PLAN, UNIVERSAL-RUNTIME-PLAN) is "zero
//! `unsupported` execution destinations": every reachable CPU transfer
//! destination must be classifiable as `exact_aot`, `block_aot`,
//! `dynamic_mips`, or `unsupported`. This module counts that classification
//! per ROM (across all composed banks). Source edges are projected from the
//! final broad CFG only when the authority-rooted closure retained by
//! [`crate::snapshot`] contains the exact same source, destination, and edge
//! kind, or when a consecutive plain fallthrough is wholly inside one
//! authority block's ordinary prefix. The broader exploratory closure can
//! therefore supply final block boundaries without manufacturing executable
//! reachability. This module never runs discovery, mutates a fact, or promotes
//! anything.
//!
//! # Honest scope
//!
//! This is a STATIC reachability scoreboard from PROVEN roots. It measures
//! what discovery has closed, not what a live run touches. A destination that
//! is only reachable at runtime (through mutable memory / arguments) surfaces
//! here as an OPEN indirect site (counted `dynamic_mips`) or is simply never
//! reached — it does not become `unsupported` merely by being invisible to a
//! static pass. The number to drive to zero is `unsupported`: a CONCRETE,
//! statically-resolved transfer whose destination lands in data or outside
//! every known mapping. The historical `dynamic_mips` bucket combines open
//! and bounded sites with concrete destinations that lack code proof. Only
//! execution can establish whether any of them reached an interpreter.

use crate::block_proof::{BlockAssessment, BlockProofBlocker};
use crate::cfg::{BasicBlock, BlockTerminator, WordClass};
use crate::hardware_address::direct_mapped_physical_address;
use crate::owner_proof::OwnerAssessment;
use crate::resolve::{IndirectProofState, IndirectResolutionKind};
use crate::snapshot::{
    BankSnapshotV1, OwnerBlockerKind, ProgramSnapshotV1, ProvenPhysicalRdramExtentV1,
};
pub use crate::guarded_unmapped_exit::{
    guarded_unmapped_exits_v1, BankCodeView, GuardedUnmappedExitV1,
};
use fn64_cpu_runtime::{CpuRunCounts, CpuRunMode, CpuRunReceipt, UnbackedFetchRegion};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// The four classes a reachable CPU transfer destination can land in, in
/// order of decreasing recompilation strength.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DestinationClass {
    /// Inside a proven exact-owner function: recompiled ahead-of-time, exact.
    ExactAot,
    /// A proven executable block (reached-proven-code) not inside an exact
    /// owner: still recompilable ahead-of-time at block granularity.
    BlockAot,
    /// A reachable computed/indirect transfer whose targets are not statically
    /// admitted as code — an OPEN or merely BOUNDED indirect site — or a
    /// concrete destination that lacks static code proof (mapped but unproven,
    /// VR4300 low-memory exception vector `pa < 0x200`, or direct KSEG0/KSEG1
    /// physical alias onto already-proven non-data RDRAM). Generated code emits
    /// `ResolveTransfer` / `ResolveCall`; live execution requires a
    /// `dynamic-mapped-runtime` or `dev-interpreter` build, otherwise runtime
    /// dispatch accounts an unsupported destination, and strict production
    /// rejects any dynamic entries.
    DynamicMips,
    /// A reachable transfer whose destination cannot be classified at all:
    /// it lands outside every known mapping or in proven data.
    /// THIS is the release-blocker count that must reach zero.
    Unsupported,
}

impl DestinationClass {
    pub const ALL: [DestinationClass; 4] = [
        DestinationClass::ExactAot,
        DestinationClass::BlockAot,
        DestinationClass::DynamicMips,
        DestinationClass::Unsupported,
    ];

    pub fn label(self) -> &'static str {
        match self {
            DestinationClass::ExactAot => "exact_aot",
            DestinationClass::BlockAot => "block_aot",
            DestinationClass::DynamicMips => "dynamic_mips",
            DestinationClass::Unsupported => "unsupported",
        }
    }
}

/// Why a destination fell in the class it did — kept for auditing the scores,
/// never collapsed into the headline count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DestinationReason {
    /// A concrete destination VA inside a proven exact owner.
    InExactOwner,
    /// A concrete destination VA covered by a proven executable block.
    InProvenBlock,
    /// An OPEN indirect site (`jr`/`jalr` whose targets discovery did not
    /// close).
    OpenIndirectSite,
    /// A BOUNDED-but-not-exhaustive indirect resolution: a finite over-set
    /// exists but was not admitted to CFG closure.
    BoundedIndirectSite,
    /// A concrete destination VA that is mapped in some bank but whose word is
    /// not proven code (mapped-but-not-proven-executable). The word was never
    /// proven either way -- unknown, or only a candidate.
    MappedNotProvenCode,
    /// A concrete destination VA the CFG PROVED is code, which block proof
    /// nonetheless declined to admit as a block.
    ///
    /// This separates a block-admission refusal from an unknown word.
    ProvenCodeNoOwner,
    /// A concrete unmapped direct KSEG0/KSEG1 destination in the VR4300
    /// low-memory exception vector region (`pa < 0x200`: TLB/XTLB/Cache/General
    /// vectors, excluding `0x300..0x400` OS boot globals). Routes through
    /// runtime transfer resolution rather than a fabricated trap stub.
    LowMemExceptionVector,
    /// A concrete unmapped direct KSEG0/KSEG1 destination whose physical RDRAM
    /// address is already backed by a proven bank under another virtual alias
    /// (for example a KUSEG TLB mapping) and whose aliased word is not proven
    /// data or conflict. Routes through runtime transfer resolution rather
    /// than a fabricated trap stub.
    MappedPhysicalAlias,
    /// A concrete destination VA that lands on proven data.
    IntoProvenData,
    /// A concrete destination VA outside every known bank mapping.
    OutsideAllMappings,
}

/// Hardware domain of an unsupported, unmapped CPU destination. The physical
/// address identifies a device or RAM bank independently of its loaded bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnmappedHardwareDomain {
    ExpansionPakRdram,
    RspDmem,
    RspImem,
}

/// Exclusive end of the VR4300 low-memory exception vector region
/// (`[0x0000_0000, 0x0000_0200)`: `0x000` TLB Refill, `0x080` XTLB Refill,
/// `0x100` Cache Error, `0x180` General Exception; excludes `0x300..0x400`
/// OS boot globals data; VR4300 User's Manual ch. 6).
const LOW_MEM_EXCEPTION_VECTOR_END: u32 = 0x200;

impl DestinationReason {
    pub const ALL: [Self; 10] = [
        Self::InExactOwner,
        Self::InProvenBlock,
        Self::OpenIndirectSite,
        Self::BoundedIndirectSite,
        Self::MappedNotProvenCode,
        Self::ProvenCodeNoOwner,
        Self::LowMemExceptionVector,
        Self::MappedPhysicalAlias,
        Self::IntoProvenData,
        Self::OutsideAllMappings,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::InExactOwner => "in_exact_owner",
            Self::InProvenBlock => "in_proven_block",
            Self::OpenIndirectSite => "open_indirect_site",
            Self::BoundedIndirectSite => "bounded_indirect_site",
            Self::MappedNotProvenCode => "mapped_not_proven_code",
            Self::ProvenCodeNoOwner => "proven_code_no_owner",
            Self::LowMemExceptionVector => "low_mem_exception_vector",
            Self::MappedPhysicalAlias => "mapped_physical_alias",
            Self::IntoProvenData => "into_proven_data",
            Self::OutsideAllMappings => "outside_all_mappings",
        }
    }

    /// Refine the address-level diagnostic while preserving the receipt's
    /// `outside_all_mappings` bucket and the unsupported gate verdict.
    pub fn unmapped_hardware_domain(self, va: u32) -> Option<UnmappedHardwareDomain> {
        if self != Self::OutsideAllMappings {
            return None;
        }
        // Programming Cautions (12), Capacity of the RDRAM; libultra rcp.h,
        // SP Memory. KSEG0 and KSEG1 aliases select the same physical memory.
        match direct_mapped_physical_address(va)? {
            0x0040_0000..=0x007f_ffff => Some(UnmappedHardwareDomain::ExpansionPakRdram),
            0x0400_0000..=0x0400_0fff => Some(UnmappedHardwareDomain::RspDmem),
            0x0400_1000..=0x0400_1fff => Some(UnmappedHardwareDomain::RspImem),
            _ => None,
        }
    }

    pub const fn class(self) -> DestinationClass {
        match self {
            DestinationReason::InExactOwner => DestinationClass::ExactAot,
            DestinationReason::InProvenBlock => DestinationClass::BlockAot,
            DestinationReason::OpenIndirectSite
            | DestinationReason::BoundedIndirectSite
            | DestinationReason::MappedNotProvenCode
            | DestinationReason::ProvenCodeNoOwner
            | DestinationReason::LowMemExceptionVector
            | DestinationReason::MappedPhysicalAlias => DestinationClass::DynamicMips,
            DestinationReason::IntoProvenData | DestinationReason::OutsideAllMappings => {
                DestinationClass::Unsupported
            }
        }
    }
}

/// A per-class count of destinations plus the bytes they cover. Bytes are the
/// covered instruction-word bytes for concrete destinations (4 per aligned
/// word slot uniquely counted) and are zero for indirect SITES, which have no
/// single destination address.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClassTally {
    pub destinations: u64,
    pub bytes: u64,
}

/// The scoreboard for one ROM: the per-class tallies, the reason histogram,
/// and the two headline numbers (`unsupported` — the release blocker — and
/// `dynamic_mips` for static proof gaps).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClosureScoreboard {
    pub total_destinations: u64,
    pub per_class: BTreeMap<String, ClassTally>,
    pub per_reason: BTreeMap<String, u64>,
    pub unsupported: u64,
    pub dynamic_mips: u64,
}

impl ClosureScoreboard {
    pub fn tally(&self, class: DestinationClass) -> ClassTally {
        self.per_class
            .get(class.label())
            .copied()
            .unwrap_or_default()
    }

    pub fn reason_count(&self, reason: DestinationReason) -> u64 {
        self.per_reason
            .get(reason.label())
            .copied()
            .unwrap_or_default()
    }
}

/// A concrete destination VA plus how it was classified. Kept so a grader can
/// hold out the ROM dump and check that no `exact_aot`/`block_aot` destination
/// lands where the dump says "data".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClassifiedDestination {
    pub va: u32,
    pub reason: DestinationReason,
}

impl ClassifiedDestination {
    pub fn class(&self) -> DestinationClass {
        self.reason.class()
    }
}

/// Unsupported destinations that compile to an `UnbackedTransferTarget`
/// fault. The scoreboard still counts them `outside_all_mappings`; the AOT
/// gate subtracts them from its blocking count (DISCOVER-PLAN, "Transfers
/// into memory that holds no code").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UnbackedTargetStubs {
    pub no_device: u64,
    pub absent_device: u64,
}

impl UnbackedTargetStubs {
    pub fn total(self) -> u64 {
        self.no_device + self.absent_device
    }
}

pub fn unbacked_target_stubs(audit: &[UnsupportedDestinationAuditV1]) -> UnbackedTargetStubs {
    let mut stubs = UnbackedTargetStubs::default();
    for destination in audit {
        match destination.trap_stub_region() {
            Some(UnbackedFetchRegion::NoDevice) => stubs.no_device += 1,
            Some(UnbackedFetchRegion::AbsentDevice) => stubs.absent_device += 1,
            None => {}
        }
    }
    stubs
}

/// The concrete control-transfer shape that introduced an unsupported target.
///
/// This is diagnostic provenance, not a new execution authority. In
/// particular, a direct call still needs an exact host-catalog or guest-code
/// owner before a consumer may treat it as executable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConcreteTransferKind {
    Tail,
    Call,
    CallContinuation,
    BranchTaken { link: bool },
    BranchFallthrough { link: bool },
    BranchLikelyTaken { link: bool },
    BranchLikelyFallthrough { link: bool },
    ResolvedIndirectJump,
    ResolvedIndirectCall,
    ResolvedIndirectCallContinuation,
    OpenIndirectCallContinuation,
    PlainFallthrough,
    DelayEntryContinuation,
    RanOffEndFallthrough,
}

impl ConcreteTransferKind {
    /// A jump, call or taken branch whose target is an immediate, which
    /// generated code transfers to (or faults at) without runtime resolution.
    pub fn names_static_target(self) -> bool {
        matches!(
            self,
            Self::Tail | Self::Call | Self::BranchTaken { .. } | Self::BranchLikelyTaken { .. }
        )
    }
}

/// One concrete successor emitted by a CFG terminator.
///
/// This is the single edge denominator shared by the scoreboard, classified
/// destination list, and retained unsupported audit. `source_site_va` names
/// the control word for delayed transfers and the final ordinary word for a
/// plain or ran-off-end fallthrough.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConcreteSuccessor {
    pub destination_va: u32,
    pub source_site_va: u32,
    pub kind: ConcreteTransferKind,
}

/// One authority-projected CFG edge contributing to a retained concrete
/// destination classification.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct IncomingTransferV1 {
    pub bank: String,
    pub block_start_va: u32,
    pub block_end_va: u32,
    /// Control word for a delayed transfer, or final ordinary word for a
    /// plain or ran-off-end fallthrough.
    pub source_site_va: u32,
    pub kind: ConcreteTransferKind,
}

/// Address-level evidence for one unsupported concrete destination.
///
/// The historical scoreboard retained only a bounded printed VA list. This
/// shape lets an opt-in gate artifact preserve every incoming edge so a later
/// mapping investigation does not need the ROM merely to recover the original
/// punch list. It intentionally carries no constructor that can promote a
/// destination: host targets, exception-vector images, resident/overlay load
/// mappings, and runtime TLB mappings remain separate typed authorities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsupportedDestinationAuditV1 {
    pub destination_va: u32,
    pub reason: DestinationReason,
    pub incoming: Vec<IncomingTransferV1>,
}

impl UnsupportedDestinationAuditV1 {
    /// The region of an `outside_all_mappings` target that holds no code,
    /// when every incoming edge names it statically, so the generated
    /// transfer faults there. A resolved indirect edge reaches the runtime
    /// resolver instead, and keeps the target unsupported.
    pub fn trap_stub_region(&self) -> Option<UnbackedFetchRegion> {
        if self.reason != DestinationReason::OutsideAllMappings || self.incoming.is_empty() {
            return None;
        }
        let region = UnbackedFetchRegion::classify(self.destination_va)?;
        self.incoming
            .iter()
            .all(|edge| edge.kind.names_static_target())
            .then_some(region)
    }
}

/// Block-proof refusal relevant to one retained dynamic concrete destination.
///
/// Only blocker kinds are retained: blocker payloads may contain decoded ROM
/// words, which do not belong in this path-free measurement artifact.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DynamicBlockProofV1 {
    pub bank: String,
    pub block_start_va: u32,
    pub block_end_va: u32,
    pub blocker_kinds: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DynamicOwnerAssessmentStateV1 {
    Candidate,
    Ambiguous,
}

/// Owner-proof refusal attached through the candidate block's partition
/// claimant, again reduced to non-ROM-bearing blocker kinds.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DynamicOwnerProofV1 {
    pub bank: String,
    pub entry_va: u32,
    pub state: DynamicOwnerAssessmentStateV1,
    pub proposed_va_end: Option<u32>,
    pub blocker_kinds: Vec<OwnerBlockerKind>,
}

/// Exact retained evidence for one concrete `dynamic_mips` destination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DynamicConcreteDestinationAuditV1 {
    pub destination_va: u32,
    pub reason: DestinationReason,
    pub incoming: Vec<IncomingTransferV1>,
    pub block_proof: Vec<DynamicBlockProofV1>,
    pub owner_proof: Vec<DynamicOwnerProofV1>,
}

/// Exact retained evidence for one bounded/open indirect site.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DynamicIndirectSiteAuditV1 {
    pub bank: String,
    pub site_pc: u32,
    pub via_call: bool,
    pub state: IndirectProofState,
    pub kind: Option<IndirectResolutionKind>,
    pub targets: Vec<u32>,
    pub memory_sources: Vec<u32>,
}

/// A proven exact-owner extent, denormalized from the composed snapshot for
/// fast point classification.
#[derive(Clone, Copy)]
struct OwnerExtent {
    start: u32,
    end: u32,
}

/// A proven executable block extent.
#[derive(Clone, Copy)]
struct BlockExtent {
    start: u32,
    end: u32,
}

/// One proven bank image's VA interval, for "is this address mapped at all"
/// tests independent of its affine or evaluator-produced backing and of
/// proof-of-code.
#[derive(Clone, Copy)]
struct MappedVaRange {
    start: u32,
    end: u32,
}

/// The union of proof geometry across every composed bank of one ROM. A
/// destination is classified against the WHOLE program, because a cross-bank
/// call lands in a sibling bank's owner, not the caller's.
struct ProgramGeometry {
    owners: Vec<OwnerExtent>,
    blocks: Vec<BlockExtent>,
    mapped: Vec<MappedVaRange>,
    physical_rdram: Vec<ProvenPhysicalRdramExtentV1>,
    /// VA -> word classification, unioned across banks. Absent == never
    /// visited by any traversal (equivalent to `Unknown`).
    word_class: BTreeMap<u32, WordClass>,
    /// Bank-scoped VA -> word classification, used when verifying that a
    /// direct physical alias does not target `ProvenData` or `Conflict` inside
    /// its owning proven bank.
    bank_word_class: BTreeMap<String, BTreeMap<u32, WordClass>>,
}

impl ProgramGeometry {
    fn from_snapshots(snapshots: &[ProgramSnapshotV1]) -> Self {
        let mut owners = Vec::new();
        let mut blocks = Vec::new();
        let mut mapped = Vec::new();
        let mut physical_rdram = Vec::new();
        let mut word_class: BTreeMap<u32, WordClass> = BTreeMap::new();
        let mut bank_word_class: BTreeMap<String, BTreeMap<u32, WordClass>> = BTreeMap::new();

        for snapshot in snapshots {
            for image in snapshot.facts.proven_bank_images() {
                mapped.push(MappedVaRange {
                    start: image.va_start,
                    end: image.va_end,
                });
            }
            physical_rdram.extend(snapshot.proven_physical_rdram_extents());
            for bank in &snapshot.banks {
                for assessment in &bank.owner_proof.assessments {
                    if let OwnerAssessment::Proven { owner } = assessment {
                        owners.push(OwnerExtent {
                            start: owner.entry.pc,
                            end: owner.va_end,
                        });
                    }
                }
                for assessment in &bank.block_proof.assessments {
                    if let BlockAssessment::Proven { block } = assessment {
                        blocks.push(BlockExtent {
                            start: block.start_va,
                            end: block.end_va,
                        });
                    }
                }
                let bank_classes = bank_word_class.entry(bank.input.bank.clone()).or_default();
                for (&va, &class) in &bank.closure.cfg.word_class {
                    let entry = word_class.entry(va).or_insert(WordClass::Unknown);
                    *entry = entry.merge(class);
                    let bank_entry = bank_classes.entry(va).or_insert(WordClass::Unknown);
                    *bank_entry = bank_entry.merge(class);
                }
            }
        }
        owners.sort_by_key(|extent| extent.start);
        blocks.sort_by_key(|extent| extent.start);
        mapped.sort_by_key(|range| range.start);
        physical_rdram.sort_unstable();
        physical_rdram.dedup();
        Self {
            owners,
            blocks,
            mapped,
            physical_rdram,
            word_class,
            bank_word_class,
        }
    }

    fn in_owner(&self, va: u32) -> bool {
        self.owners
            .iter()
            .any(|extent| va >= extent.start && va < extent.end)
    }

    fn in_block(&self, va: u32) -> bool {
        self.blocks
            .iter()
            .any(|extent| va >= extent.start && va < extent.end)
    }

    fn is_mapped(&self, va: u32) -> bool {
        self.mapped
            .iter()
            .any(|range| va >= range.start && va < range.end)
    }

    fn aliased_word_class(
        &self,
        extent: &ProvenPhysicalRdramExtentV1,
        alias_va: u32,
    ) -> Option<WordClass> {
        if let Some(bank_classes) = self.bank_word_class.get(&extent.bank) {
            bank_classes.get(&alias_va).copied()
        } else {
            self.word_class.get(&alias_va).copied()
        }
    }

    /// Classify a direct KSEG0/KSEG1 physical address against proven bank
    /// physical RDRAM extents. Preserves the hard `IntoProvenData` blocker if
    /// ANY matching owning bank classifies the aliased word as proven data or
    /// conflict.
    fn classify_physical_alias(&self, pa: u32) -> Option<DestinationReason> {
        let mut matched = false;
        for extent in &self.physical_rdram {
            let Some(alias_va) = extent.alias_va(pa) else {
                continue;
            };
            matched = true;
            if matches!(
                self.aliased_word_class(extent, alias_va),
                Some(WordClass::ProvenData) | Some(WordClass::Conflict)
            ) {
                return Some(DestinationReason::IntoProvenData);
            }
        }
        matched.then_some(DestinationReason::MappedPhysicalAlias)
    }

    /// Classify one CONCRETE destination VA (a target with a known address).
    fn classify_concrete(&self, va: u32) -> DestinationReason {
        if self.in_owner(va) {
            return DestinationReason::InExactOwner;
        }
        if self.in_block(va) {
            return DestinationReason::InProvenBlock;
        }
        if !self.is_mapped(va) {
            if let Some(pa) = direct_mapped_physical_address(va) {
                if pa < LOW_MEM_EXCEPTION_VECTOR_END {
                    return DestinationReason::LowMemExceptionVector;
                }
                if let Some(reason) = self.classify_physical_alias(pa) {
                    return reason;
                }
            }
            return DestinationReason::OutsideAllMappings;
        }
        // Mapped, but not inside a proven owner or block. Consult the unioned
        // word class: proven data is a hard blocker; anything not proven code
        // remains a static proof gap.
        match self.word_class.get(&va).copied() {
            Some(WordClass::ProvenData) | Some(WordClass::Conflict) => {
                DestinationReason::IntoProvenData
            }
            Some(WordClass::ProvenCode) => DestinationReason::ProvenCodeNoOwner,
            _ => DestinationReason::MappedNotProvenCode,
        }
    }
}

/// Enumerate every concrete successor represented by one CFG terminator.
///
/// Open indirect targets are intentionally absent because no concrete VA is
/// known, but an indirect call's concrete return continuation is retained.
/// Delayed call/branch continuations are equally real successors and must not
/// disappear merely because they are commonly the next block in address
/// order. The composer has already validated block geometry; malformed blocks
/// never reach closure measurement.
pub fn concrete_successors(block: &BasicBlock) -> Vec<ConcreteSuccessor> {
    let delayed = || {
        block
            .end_va
            .checked_sub(8)
            .expect("delayed transfer block includes control and delay words")
    };
    let ordinary = || {
        block
            .end_va
            .checked_sub(4)
            .expect("plain fallthrough block includes one ordinary word")
    };
    let successor = |destination_va, source_site_va, kind| ConcreteSuccessor {
        destination_va,
        source_site_va,
        kind,
    };

    match &block.terminator {
        BlockTerminator::Tail { target } => {
            vec![successor(*target, delayed(), ConcreteTransferKind::Tail)]
        }
        BlockTerminator::UnconditionalBranch { target } => vec![successor(
            *target,
            delayed(),
            ConcreteTransferKind::BranchTaken { link: false },
        )],
        BlockTerminator::UntakenBranch {
            fallthrough,
            likely,
            link,
        } => vec![successor(
            *fallthrough,
            delayed(),
            if *likely {
                ConcreteTransferKind::BranchLikelyFallthrough { link: *link }
            } else {
                ConcreteTransferKind::BranchFallthrough { link: *link }
            },
        )],
        BlockTerminator::Call { target, next } => vec![
            successor(*target, delayed(), ConcreteTransferKind::Call),
            successor(*next, delayed(), ConcreteTransferKind::CallContinuation),
        ],
        BlockTerminator::Branch {
            target,
            fallthrough,
            link,
        } => vec![
            successor(
                *target,
                delayed(),
                ConcreteTransferKind::BranchTaken { link: *link },
            ),
            successor(
                *fallthrough,
                delayed(),
                ConcreteTransferKind::BranchFallthrough { link: *link },
            ),
        ],
        BlockTerminator::BranchLikely {
            target,
            fallthrough,
            link,
        } => vec![
            successor(
                *target,
                delayed(),
                ConcreteTransferKind::BranchLikelyTaken { link: *link },
            ),
            successor(
                *fallthrough,
                delayed(),
                ConcreteTransferKind::BranchLikelyFallthrough { link: *link },
            ),
        ],
        BlockTerminator::ResolvedIndirect { targets, via_call } => {
            let mut successors = targets
                .iter()
                .copied()
                .map(|target| {
                    successor(
                        target,
                        delayed(),
                        if *via_call {
                            ConcreteTransferKind::ResolvedIndirectCall
                        } else {
                            ConcreteTransferKind::ResolvedIndirectJump
                        },
                    )
                })
                .collect::<Vec<_>>();
            if *via_call {
                successors.push(successor(
                    block.end_va,
                    delayed(),
                    ConcreteTransferKind::ResolvedIndirectCallContinuation,
                ));
            }
            successors
        }
        BlockTerminator::Indirect { via_call: true } => vec![successor(
            block.end_va,
            delayed(),
            ConcreteTransferKind::OpenIndirectCallContinuation,
        )],
        BlockTerminator::Fallthrough { next } => vec![successor(
            *next,
            ordinary(),
            ConcreteTransferKind::PlainFallthrough,
        )],
        BlockTerminator::RanOffEnd => vec![successor(
            block.end_va,
            ordinary(),
            ConcreteTransferKind::RanOffEndFallthrough,
        )],
        BlockTerminator::Indirect { via_call: false }
        | BlockTerminator::Return
        | BlockTerminator::Eret
        | BlockTerminator::Trap
        | BlockTerminator::InvalidInstruction { .. }
        | BlockTerminator::MissingDelaySlot { .. }
        | BlockTerminator::ProhibitedDelaySlot { .. }
        | BlockTerminator::DataFence { .. }
        | BlockTerminator::SelfReferentialBranch { .. } => Vec::new(),
    }
}

fn ordinary_prefix_end(block: &BasicBlock) -> u32 {
    match &block.terminator {
        BlockTerminator::Tail { .. }
        | BlockTerminator::UnconditionalBranch { .. }
        | BlockTerminator::UntakenBranch { .. }
        | BlockTerminator::Call { .. }
        | BlockTerminator::Branch { .. }
        | BlockTerminator::BranchLikely { .. }
        | BlockTerminator::Return
        | BlockTerminator::Indirect { .. }
        | BlockTerminator::ResolvedIndirect { .. } => block.end_va.saturating_sub(8),
        BlockTerminator::Fallthrough { .. } | BlockTerminator::Eret | BlockTerminator::Trap => {
            block.end_va.saturating_sub(4)
        }
        BlockTerminator::InvalidInstruction { pc, .. }
        | BlockTerminator::MissingDelaySlot { control_pc: pc }
        | BlockTerminator::ProhibitedDelaySlot { control_pc: pc, .. } => *pc,
        BlockTerminator::RanOffEnd
        | BlockTerminator::DataFence { .. }
        | BlockTerminator::SelfReferentialBranch { .. } => block.end_va,
    }
}

fn is_compatible_internal_plain_fallthrough(
    authority_blocks: &[BasicBlock],
    authority_prefix_max_end: &[u32],
    successor: ConcreteSuccessor,
) -> bool {
    if successor.kind != ConcreteTransferKind::PlainFallthrough
        || successor.source_site_va.checked_add(4) != Some(successor.destination_va)
    {
        return false;
    }
    let hi = authority_blocks
        .partition_point(|authority| authority.start_va <= successor.source_site_va);
    for idx in (0..hi).rev() {
        if authority_prefix_max_end[idx] <= successor.destination_va {
            break;
        }
        let authority = &authority_blocks[idx];
        if authority.start_va <= successor.source_site_va
            && successor.source_site_va < ordinary_prefix_end(authority)
            && successor.destination_va < authority.end_va
        {
            return true;
        }
    }
    false
}

/// Project final CFG successors through authority at their exact source site.
///
/// Traversal hints may split or otherwise refine the broad CFG's block shape,
/// so enumerating the separately-built authority CFG can lose a modeled edge
/// at such a boundary. Conversely, enumerating every broad block lets a
/// candidate root manufacture execution. Source reachability alone is not
/// enough: a candidate split can attach a different terminator to the same
/// word. Retain a broad edge only when the authority CFG contains the exact
/// `(source site, destination, kind)` edge, except that an ordinary consecutive
/// fallthrough may refine the interior prefix of one authority block. That
/// compatibility never crosses the authority block's terminal/control boundary.
fn authority_projected_successors(bank: &BankSnapshotV1) -> Vec<(&BasicBlock, ConcreteSuccessor)> {
    let authority_blocks = bank.authority_closure.cfg.blocks.as_slice();
    let mut authority_prefix_max_end = Vec::with_capacity(authority_blocks.len());
    let mut running_max_end = 0u32;
    for block in authority_blocks {
        running_max_end = running_max_end.max(block.end_va);
        authority_prefix_max_end.push(running_max_end);
    }
    let authority_successors = bank
        .authority_closure
        .cfg
        .blocks
        .iter()
        .flat_map(|block| concrete_successors(block))
        .map(|successor| {
            (
                successor.source_site_va,
                successor.destination_va,
                successor.kind,
            )
        })
        .collect::<BTreeSet<_>>();
    let mut projected = bank
        .closure
        .cfg
        .blocks
        .iter()
        .flat_map(|block| {
            let authority_prefix_max_end = &authority_prefix_max_end;
            concrete_successors(block)
                .into_iter()
                .filter(|successor| {
                    authority_successors.contains(&(
                        successor.source_site_va,
                        successor.destination_va,
                        successor.kind,
                    )) || is_compatible_internal_plain_fallthrough(
                        authority_blocks,
                        authority_prefix_max_end,
                        *successor,
                    )
                })
                .map(move |successor| (block, successor))
        })
        .collect::<Vec<_>>();
    if !bank.closure.cfg.plain_delay_entry_aliases.is_empty() {
        let authority_aliases: BTreeSet<(u32, u32, u32)> = bank
            .authority_closure
            .cfg
            .plain_delay_entry_aliases
            .iter()
            .map(|alias| (alias.entry_va, alias.control_pc, alias.continuation_va))
            .collect();
        let mut blocks_by_end: BTreeMap<u32, Vec<&BasicBlock>> = BTreeMap::new();
        for block in &bank.closure.cfg.blocks {
            blocks_by_end.entry(block.end_va).or_default().push(block);
        }
        for alias in &bank.closure.cfg.plain_delay_entry_aliases {
            if !authority_aliases.contains(&(
                alias.entry_va,
                alias.control_pc,
                alias.continuation_va,
            )) {
                continue;
            }
            // bounded-n: blocks sharing one exact `end_va` (typically 1-2).
            let Some(&predecessor) = blocks_by_end
                .get(&alias.continuation_va)
                .and_then(|blocks| {
                    blocks
                        .iter()
                        .find(|block| block.start_va <= alias.control_pc)
                })
            else {
                continue;
            };
            projected.push((
                predecessor,
                ConcreteSuccessor {
                    destination_va: alias.continuation_va,
                    source_site_va: alias.entry_va,
                    kind: ConcreteTransferKind::DelayEntryContinuation,
                },
            ));
        }
    }
    projected
}

/// Enumerate every reachable CPU transfer destination across all composed
/// banks of one ROM and classify each. Concrete successors (taken targets,
/// direct and indirect-call continuations, branch fallthroughs, and ordinary
/// fallthroughs) are deduplicated by VA so a hot function reached a thousand
/// times counts once. OPEN and BOUNDED indirect SITES are counted per site
/// (each is a distinct place the CPU can leave statically closed code) and
/// carry no single VA.
pub fn scoreboard(snapshots: &[ProgramSnapshotV1]) -> ClosureScoreboard {
    static_cpu_closure(snapshots).scoreboard
}

/// Extra edge counts live outside the retained closure audit wire format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StaticCpuClosure {
    pub scoreboard: ClosureScoreboard,
    pub open_indirect_sites: u64,
    pub bounded_indirect_sites: u64,
    /// Authority-projected jump/call edges to proven code, excluding continuations.
    pub verified_indirect_edges: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CpuGateError {
    #[error("executed {0} development interpreter entries")]
    Interpreter(u64),
    #[error("executed {0} dynamic mapped entries")]
    DynamicMapped(u64),
    #[error("diagnostic CPU build")]
    DiagnosticBuild,
    #[error("{0} unsupported static destinations")]
    StaticUnsupported(u64),
    #[error("{0} unsupported runtime destinations")]
    RuntimeUnsupported(u64),
    #[error("{0} generation misses")]
    GenerationMiss(u64),
    #[error("{0} entries lack runner artifact identity")]
    UnidentifiedRunner(u64),
    #[error("no verified AOT execution")]
    NoExecution,
}

impl StaticCpuClosure {
    /// Grade one measured CPU run. A caller must separately verify the
    /// scenario reached its intended endpoint and belongs to this program.
    pub fn require_strict_production(&self, run: &CpuRunReceipt) -> Result<(), CpuGateError> {
        self.check_counts(run.mode(), run.counts())
    }

    fn check_counts(&self, mode: CpuRunMode, counts: &CpuRunCounts) -> Result<(), CpuGateError> {
        use CpuGateError::*;
        if counts.dev_interpreter_entries != 0 {
            return Err(Interpreter(counts.dev_interpreter_entries));
        }
        if counts.dynamic_mapped_entries != 0 {
            return Err(DynamicMapped(counts.dynamic_mapped_entries));
        }
        if mode != CpuRunMode::StrictProduction {
            return Err(DiagnosticBuild);
        }
        if self.scoreboard.unsupported != 0 {
            return Err(StaticUnsupported(self.scoreboard.unsupported));
        }
        let unsupported = counts.unsupported_destinations + counts.declined_turns;
        if unsupported != 0 {
            return Err(RuntimeUnsupported(unsupported));
        }
        if counts.generation_misses != 0 {
            return Err(GenerationMiss(counts.generation_misses));
        }
        if counts.unidentified_runner_entries != 0 {
            return Err(UnidentifiedRunner(counts.unidentified_runner_entries));
        }
        if counts.verified_aot_entries == 0 {
            return Err(NoExecution);
        }
        Ok(())
    }
}

pub fn static_cpu_closure(snapshots: &[ProgramSnapshotV1]) -> StaticCpuClosure {
    let mut verified_indirect_edges = 0;
    let geometry = ProgramGeometry::from_snapshots(snapshots);

    // Concrete destination VAs, deduplicated, mapped to their classification.
    let mut concrete: BTreeMap<u32, DestinationReason> = BTreeMap::new();
    let record = |va: u32, geometry: &ProgramGeometry, concrete: &mut BTreeMap<u32, _>| {
        concrete
            .entry(va)
            .or_insert_with(|| geometry.classify_concrete(va));
    };

    // Per-class tallies; indirect sites are appended after concrete VAs.
    let mut per_reason: BTreeMap<DestinationReason, u64> = DestinationReason::ALL
        .into_iter()
        .map(|reason| (reason, 0))
        .collect();

    for snapshot in snapshots {
        for bank in &snapshot.banks {
            for (_, successor) in authority_projected_successors(bank) {
                record(successor.destination_va, &geometry, &mut concrete);
                if matches!(
                    successor.kind,
                    ConcreteTransferKind::ResolvedIndirectJump
                        | ConcreteTransferKind::ResolvedIndirectCall
                ) && matches!(
                    concrete[&successor.destination_va].class(),
                    DestinationClass::ExactAot | DestinationClass::BlockAot
                ) {
                    verified_indirect_edges += 1;
                }
            }
            // Indirect SITES: one entry per site. Exhaustive resolutions are
            // already reflected as concrete `ResolvedIndirect` targets above,
            // so only Open/Bounded sites are counted here.
            for resolution in &bank.authority_closure.indirect {
                use crate::resolve::IndirectProofState;
                match resolution.state {
                    IndirectProofState::Exhaustive => {}
                    IndirectProofState::Open => {
                        *per_reason
                            .entry(DestinationReason::OpenIndirectSite)
                            .or_default() += 1;
                    }
                    IndirectProofState::Bounded => {
                        *per_reason
                            .entry(DestinationReason::BoundedIndirectSite)
                            .or_default() += 1;
                    }
                }
            }
        }
    }

    // Fold the concrete VAs into the reason histogram.
    for reason in concrete.values() {
        *per_reason.entry(*reason).or_default() += 1;
    }

    // Build the class tallies. Concrete destinations contribute 4 bytes each
    // (one aligned instruction word slot); indirect sites contribute no bytes.
    let mut per_class: BTreeMap<DestinationClass, ClassTally> = DestinationClass::ALL
        .into_iter()
        .map(|class| (class, ClassTally::default()))
        .collect();
    for (va, reason) in &concrete {
        let _ = va;
        let entry = per_class.entry(reason.class()).or_default();
        entry.destinations += 1;
        entry.bytes += 4;
    }
    for (reason, count) in &per_reason {
        // Indirect sites (no concrete VA) still add to the destination count
        // of their class but not to bytes.
        if matches!(
            reason,
            DestinationReason::OpenIndirectSite | DestinationReason::BoundedIndirectSite
        ) {
            let entry = per_class.entry(reason.class()).or_default();
            entry.destinations += count;
        }
    }

    let total_destinations = per_class.values().map(|tally| tally.destinations).sum();
    let unsupported = per_class
        .get(&DestinationClass::Unsupported)
        .map(|tally| tally.destinations)
        .unwrap_or(0);
    let dynamic_mips = per_class
        .get(&DestinationClass::DynamicMips)
        .map(|tally| tally.destinations)
        .unwrap_or(0);

    let scoreboard = ClosureScoreboard {
        total_destinations,
        per_class: per_class
            .into_iter()
            .map(|(class, tally)| (class.label().to_string(), tally))
            .collect(),
        per_reason: per_reason
            .into_iter()
            .map(|(reason, count)| (reason.label().to_string(), count))
            .collect(),
        unsupported,
        dynamic_mips,
    };
    StaticCpuClosure {
        open_indirect_sites: scoreboard.reason_count(DestinationReason::OpenIndirectSite),
        bounded_indirect_sites: scoreboard.reason_count(DestinationReason::BoundedIndirectSite),
        verified_indirect_edges,
        scoreboard,
    }
}

/// Enumerate the concrete classified destinations (VA + reason), sorted by VA.
/// Grading uses this to hold out the ROM dump and reject any `exact_aot`/
/// `block_aot` destination the dump calls data.
pub fn classified_destinations(snapshots: &[ProgramSnapshotV1]) -> Vec<ClassifiedDestination> {
    let geometry = ProgramGeometry::from_snapshots(snapshots);
    let mut concrete: BTreeMap<u32, DestinationReason> = BTreeMap::new();
    for snapshot in snapshots {
        for bank in &snapshot.banks {
            for (_, successor) in authority_projected_successors(bank) {
                concrete
                    .entry(successor.destination_va)
                    .or_insert_with(|| geometry.classify_concrete(successor.destination_va));
            }
        }
    }
    concrete
        .into_iter()
        .map(|(va, reason)| ClassifiedDestination { va, reason })
        .collect()
}

/// Retain every concrete destination currently assigned to `dynamic_mips`,
/// including its authoritative incoming edges and the block/owner refusal
/// kinds that cover the destination. No decoded words or ROM bytes enter the
/// result.
pub fn dynamic_concrete_destination_audit_v1(
    snapshots: &[ProgramSnapshotV1],
) -> Vec<DynamicConcreteDestinationAuditV1> {
    let geometry = ProgramGeometry::from_snapshots(snapshots);
    let mut incoming = BTreeMap::<u32, Vec<IncomingTransferV1>>::new();
    for snapshot in snapshots {
        for bank in &snapshot.banks {
            for (block, successor) in authority_projected_successors(bank) {
                if geometry.classify_concrete(successor.destination_va).class()
                    != DestinationClass::DynamicMips
                {
                    continue;
                }
                incoming
                    .entry(successor.destination_va)
                    .or_default()
                    .push(IncomingTransferV1 {
                        bank: bank.input.bank.clone(),
                        block_start_va: block.start_va,
                        block_end_va: block.end_va,
                        source_site_va: successor.source_site_va,
                        kind: successor.kind,
                    });
            }
        }
    }

    incoming
        .into_iter()
        .map(|(destination_va, mut incoming)| {
            incoming.sort_unstable();
            incoming.dedup();
            let mut block_proof = Vec::new();
            let mut owner_proof = Vec::new();
            for snapshot in snapshots {
                for bank in &snapshot.banks {
                    for assessment in &bank.block_proof.assessments {
                        let BlockAssessment::Candidate {
                            start_va,
                            end_va,
                            blockers,
                        } = assessment
                        else {
                            continue;
                        };
                        if destination_va < *start_va || destination_va >= *end_va {
                            continue;
                        }
                        let blocker_kinds = blockers
                            .iter()
                            .map(BlockProofBlocker::kind)
                            .map(str::to_owned)
                            .collect::<BTreeSet<_>>();
                        block_proof.push(DynamicBlockProofV1 {
                            bank: bank.input.bank.clone(),
                            block_start_va: *start_va,
                            block_end_va: *end_va,
                            blocker_kinds: blocker_kinds.into_iter().collect(),
                        });

                        let mut claimant_roots = bank
                            .partition
                            .owners
                            .iter()
                            .filter(|owner| owner.block_starts.contains(start_va))
                            .map(|owner| owner.root_va)
                            .collect::<BTreeSet<_>>();
                        claimant_roots.extend(
                            bank.partition
                                .ambiguous
                                .iter()
                                .filter(|block| block.block_start == *start_va)
                                .flat_map(|block| block.claimants.iter().copied()),
                        );
                        for assessment in &bank.owner_proof.assessments {
                            if !claimant_roots.contains(&assessment.entry().pc) {
                                continue;
                            }
                            let (state, frontier) = match assessment {
                                OwnerAssessment::Candidate { frontier } => {
                                    (DynamicOwnerAssessmentStateV1::Candidate, frontier)
                                }
                                OwnerAssessment::Ambiguous { frontier } => {
                                    (DynamicOwnerAssessmentStateV1::Ambiguous, frontier)
                                }
                                OwnerAssessment::Proven { .. } => continue,
                            };
                            let blocker_kinds = frontier
                                .blockers
                                .iter()
                                .map(OwnerBlockerKind::from)
                                .collect::<BTreeSet<_>>();
                            owner_proof.push(DynamicOwnerProofV1 {
                                bank: bank.input.bank.clone(),
                                entry_va: frontier.entry.pc,
                                state,
                                proposed_va_end: frontier.proposed_va_end,
                                blocker_kinds: blocker_kinds.into_iter().collect(),
                            });
                        }
                    }
                }
            }
            block_proof.sort_unstable();
            block_proof.dedup();
            owner_proof.sort_unstable();
            owner_proof.dedup();
            DynamicConcreteDestinationAuditV1 {
                destination_va,
                reason: geometry.classify_concrete(destination_va),
                incoming,
                block_proof,
                owner_proof,
            }
        })
        .collect()
}

/// Retain every open or bounded authority-reachable indirect site.
/// Canonicalize target and memory-source sets without consulting bank bytes.
pub fn dynamic_indirect_site_audit_v1(
    snapshots: &[ProgramSnapshotV1],
) -> Vec<DynamicIndirectSiteAuditV1> {
    let mut sites = snapshots
        .iter()
        .flat_map(|snapshot| &snapshot.banks)
        .flat_map(|bank| {
            bank.authority_closure
                .indirect
                .iter()
                .filter(|resolution| resolution.state != IndirectProofState::Exhaustive)
                .map(|resolution| {
                    let mut targets = resolution.targets.clone();
                    targets.sort_unstable();
                    targets.dedup();
                    let mut memory_sources = resolution.memory_sources.clone();
                    memory_sources.sort_unstable();
                    memory_sources.dedup();
                    DynamicIndirectSiteAuditV1 {
                        bank: bank.input.bank.clone(),
                        site_pc: resolution.site_pc,
                        via_call: resolution.via_call,
                        state: resolution.state,
                        kind: resolution.kind,
                        targets,
                        memory_sources,
                    }
                })
        })
        .collect::<Vec<_>>();
    // Do not deduplicate: the scoreboard counts one record per bank/site
    // resolution, and this list preserves that exact denominator.
    sites.sort_by(|left, right| {
        (left.bank.as_str(), left.site_pc, left.via_call).cmp(&(
            right.bank.as_str(),
            right.site_pc,
            right.via_call,
        ))
    });
    sites
}

/// Retain every CFG edge that contributed to an unsupported concrete target.
///
/// Results are canonical: destinations sort by VA and incoming edges sort by
/// bank/source/kind with exact duplicates removed. The classification is the
/// same whole-program [`ProgramGeometry`] used by [`scoreboard`], so this
/// diagnostic cannot drift into an independent definition of `unsupported`.
pub fn unsupported_destination_audit_v1(
    snapshots: &[ProgramSnapshotV1],
) -> Vec<UnsupportedDestinationAuditV1> {
    let geometry = ProgramGeometry::from_snapshots(snapshots);
    let mut incoming = BTreeMap::<u32, Vec<IncomingTransferV1>>::new();

    for snapshot in snapshots {
        for bank in &snapshot.banks {
            for (block, successor) in authority_projected_successors(bank) {
                let destination_va = successor.destination_va;
                if geometry.classify_concrete(destination_va).class()
                    != DestinationClass::Unsupported
                {
                    continue;
                }
                incoming
                    .entry(destination_va)
                    .or_default()
                    .push(IncomingTransferV1 {
                        bank: bank.input.bank.clone(),
                        block_start_va: block.start_va,
                        block_end_va: block.end_va,
                        source_site_va: successor.source_site_va,
                        kind: successor.kind,
                    });
            }
        }
    }

    incoming
        .into_iter()
        .map(|(destination_va, mut incoming)| {
            incoming.sort_unstable();
            incoming.dedup();
            UnsupportedDestinationAuditV1 {
                destination_va,
                reason: geometry.classify_concrete(destination_va),
                incoming,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facts::{
        executable_range_subject, function_entry_subject, BankAddr, CandidateDetector,
        EvaluatedImageReceiptV1, Fact, FunctionEntryEvidence, MaterializationEvaluatorV1,
        MaterializedImageSourceV1, MaterializedImageSuffixV1, ProloguePattern, ProofState,
        RomAddressSpace,
    };
    use crate::normalize;
    use crate::snapshot::{compose_materialized_bank_v1, MaterializedBankInput};
    use crate::{FactDb, NormalizedRom};

    const BASE: u32 = 0x8000_0000;
    const ROM_START: u32 = 0x1000;
    const NOP: u32 = 0;
    const JR_RA: u32 = 0x03e0_0008;

    fn asm(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|word| word.to_be_bytes()).collect()
    }

    fn rom_with_bank(bank: &[u8]) -> NormalizedRom {
        rom_with_bank_at(BASE, bank)
    }

    fn rom_with_bank_at(base: u32, bank: &[u8]) -> NormalizedRom {
        let mut bytes = vec![0u8; ROM_START as usize + bank.len()];
        bytes[0..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
        bytes[8..12].copy_from_slice(&base.to_be_bytes());
        bytes[ROM_START as usize..].copy_from_slice(bank);
        normalize(&bytes).unwrap()
    }

    fn evaluated_receipt(output_len: u32) -> EvaluatedImageReceiptV1 {
        EvaluatedImageReceiptV1 {
            evaluator: MaterializationEvaluatorV1::HeaderedRawDeflateSequenceV1 { stream_count: 1 },
            source: MaterializedImageSourceV1 {
                rom_space: RomAddressSpace::Physical,
                rom_start: 0x2000,
                rom_end: 0x2040,
                cursor: 4,
            },
            source_sha256: "11".repeat(32),
            output_len,
            output_sha256: "22".repeat(32),
            streams: Vec::new(),
            trailing_suffix: MaterializedImageSuffixV1 {
                offset: 0,
                len: 0,
                sha256: "33".repeat(32),
            },
        }
    }

    /// Facts with a proven physical mapping + executable range covering the
    /// whole bank, plus the listed authoritative function entries.
    fn facts_for(byte_len: u32, authoritative_entries: &[u32]) -> FactDb {
        facts_for_at(BASE, byte_len, authoritative_entries)
    }

    fn facts_for_at(base: u32, byte_len: u32, authoritative_entries: &[u32]) -> FactDb {
        let mut facts = FactDb::new();
        let mapping = facts.insert(Fact::RomMapping {
            bank: "bank".into(),
            rom_space: RomAddressSpace::Physical,
            rom_start: ROM_START,
            rom_end: ROM_START + byte_len,
            va_start: base,
            va_end: base + byte_len,
        });
        facts
            .conclude("bank:bank", ProofState::Proven, vec![mapping], "test")
            .unwrap();
        let executable = facts.insert(Fact::ExecutableRange {
            bank: "bank".into(),
            va_start: base,
            va_end: base + byte_len,
        });
        facts
            .conclude(
                executable_range_subject("bank", base, base + byte_len),
                ProofState::Proven,
                vec![executable],
                "test",
            )
            .unwrap();
        for &entry in authoritative_entries {
            let target = BankAddr::new("bank", entry);
            let claim = facts.insert(Fact::FunctionEntryClaim {
                target: target.clone(),
                detector: CandidateDetector::ProloguePattern,
                evidence: FunctionEntryEvidence::Prologue {
                    stack_adjust: target.clone(),
                    frame_size: 16,
                    pattern: ProloguePattern::LeafWithMatchedRestore,
                    corroborating_site: BankAddr::new("bank", entry + 4),
                },
                proposed_state: ProofState::Proven,
            });
            facts
                .conclude(
                    function_entry_subject(&target),
                    ProofState::Proven,
                    vec![claim],
                    "test",
                )
                .unwrap();
        }
        facts
    }

    fn compose(
        rom: &NormalizedRom,
        facts: &FactDb,
        bytes: &[u8],
        roots: &[u32],
    ) -> ProgramSnapshotV1 {
        compose_at(rom, facts, BASE, bytes, roots)
    }

    fn compose_at(
        rom: &NormalizedRom,
        facts: &FactDb,
        base: u32,
        bytes: &[u8],
        roots: &[u32],
    ) -> ProgramSnapshotV1 {
        compose_materialized_bank_v1(
            rom,
            facts,
            MaterializedBankInput {
                bank: "bank",
                va_start: base,
                bytes,
                seed_roots: roots,
            },
        )
        .unwrap()
    }

    #[test]
    fn destination_inside_exact_owner_classifies_exact_aot() {
        // Caller at BASE `jal`s a callee at BASE+0x10. The caller returns
        // before the callee (BASE+8 is `jr $ra`), so the callee has NO
        // incoming fallthrough edge and forms a proven exact owner. The call
        // destination lands inside that owner => exact_aot. The shared
        // successor denominator also retains the caller's BASE+8 continuation.
        let callee = BASE + 0x10;
        let jal_callee = 0x0c00_0000 | (callee >> 2) & 0x03ff_ffff;
        let bytes = asm(&[jal_callee, NOP, JR_RA, NOP, JR_RA, NOP]);
        let rom = rom_with_bank(&bytes);
        let facts = facts_for(bytes.len() as u32, &[BASE, callee]);
        let snapshot = compose(&rom, &facts, &bytes, &[BASE, callee]);

        // The callee must actually be a proven exact owner for the assertion
        // to mean what the test name says.
        let proven_owner = snapshot.banks[0]
            .owner_proof
            .assessments
            .iter()
            .any(|assessment| {
                matches!(assessment, OwnerAssessment::Proven { owner } if owner.entry.pc == callee)
            });
        assert!(proven_owner, "callee is a proven exact owner: {snapshot:?}");

        let board = scoreboard(std::slice::from_ref(&snapshot));
        assert_eq!(
            board.tally(DestinationClass::ExactAot).destinations,
            2,
            "the jal destination and return continuation are exact-owner successors: {board:?}"
        );
        assert_eq!(board.unsupported, 0);
        assert_eq!(board.per_class.len(), DestinationClass::ALL.len());
        assert!(DestinationClass::ALL
            .into_iter()
            .all(|class| board.per_class.contains_key(class.label())));
        assert_eq!(board.per_reason.len(), DestinationReason::ALL.len());
        assert!(DestinationReason::ALL
            .into_iter()
            .all(|reason| board.per_reason.contains_key(reason.label())));
    }

    #[test]
    fn reached_block_not_in_owner_classifies_block_aot() {
        // An AUTHORITATIVE function whose body contains an OPEN indirect
        // (`jr $t0`, register never constructed). The open indirect denies the
        // function an exact-owner extent, but the branch's fall-through and
        // taken blocks are each individually proven reachable code. The branch
        // target therefore classifies block_aot: proven block, no exact owner.
        //
        //   BASE:   beq $t0,$zero,+3     (taken target = BASE+0x10)
        //   BASE+4: nop                  (delay slot)
        //   BASE+8: jr   $t0             (OPEN indirect -> owner not exact)
        //   BASE+c: nop                  (indirect delay slot)
        //   BASE+10: jr  $ra ; nop       (the branch target block, proven)
        let beq = 0x1100_0003;
        let jr_t0 = 0x0100_0008;
        let bytes = asm(&[beq, NOP, jr_t0, NOP, JR_RA, NOP]);
        let rom = rom_with_bank(&bytes);
        let facts = facts_for(bytes.len() as u32, &[BASE]);
        let snapshot = compose(&rom, &facts, &bytes, &[BASE]);

        // Precondition: BASE+8's open indirect is genuinely reached on the
        // fallthrough arm and denies BASE a proven exact owner, yet the
        // branch-target block IS proven.
        assert_eq!(
            snapshot.banks[0]
                .authority_closure
                .cfg
                .word_class
                .get(&(BASE + 8)),
            Some(&crate::cfg::WordClass::ProvenCode),
            "fallthrough open indirect at BASE+8 must be reached"
        );
        let has_proven_owner = snapshot.banks[0]
            .owner_proof
            .assessments
            .iter()
            .any(|assessment| matches!(assessment, OwnerAssessment::Proven { .. }));
        assert!(
            !has_proven_owner,
            "the open indirect must deny an exact owner: {snapshot:?}"
        );
        assert!(
            snapshot.banks[0].block_proof.proven_blocks >= 1,
            "at least one block proves: {snapshot:?}"
        );

        let board = scoreboard(std::slice::from_ref(&snapshot));
        assert_eq!(
            board.tally(DestinationClass::ExactAot).destinations,
            0,
            "no exact owner => nothing exact_aot: {board:?}"
        );
        assert!(
            board.tally(DestinationClass::BlockAot).destinations >= 1,
            "the branch target is a proven reachable block: {board:?}"
        );
    }

    #[test]
    fn proven_code_outside_every_admitted_block_gets_its_own_label() {
        // A word the CFG PROVED is code, which block proof nonetheless did not
        // admit. It used to fall into the catch-all arm and be reported as
        // `mapped_not_proven_code` -- indistinguishable from a word that never
        // decoded -- so a block-admission refusal read as a decoding failure.
        let geometry = ProgramGeometry {
            owners: Vec::new(),
            blocks: Vec::new(),
            mapped: vec![MappedVaRange {
                start: BASE,
                end: BASE + 0x100,
            }],
            physical_rdram: Vec::new(),
            word_class: BTreeMap::from([
                (BASE, WordClass::ProvenCode),
                (BASE + 4, WordClass::CandidateCode),
                (BASE + 8, WordClass::Unknown),
                (BASE + 12, WordClass::ProvenData),
                (BASE + 16, WordClass::Conflict),
            ]),
            bank_word_class: BTreeMap::new(),
        };

        assert_eq!(
            geometry.classify_concrete(BASE),
            DestinationReason::ProvenCodeNoOwner
        );
        for va in [BASE + 4, BASE + 8] {
            assert_eq!(
                geometry.classify_concrete(va),
                DestinationReason::MappedNotProvenCode,
                "unproven words keep the original label: {va:#010x}"
            );
        }
        for va in [BASE + 12, BASE + 16] {
            assert_eq!(
                geometry.classify_concrete(va),
                DestinationReason::IntoProvenData,
                "proven data and conflicts are unchanged: {va:#010x}"
            );
        }
        // A word never visited at all is absent from the map entirely.
        assert_eq!(
            geometry.classify_concrete(BASE + 0x20),
            DestinationReason::MappedNotProvenCode
        );

        // Labelling split only: the class -- and therefore every headline
        // count -- is unchanged.
        assert_eq!(
            DestinationReason::ProvenCodeNoOwner.class(),
            DestinationReason::MappedNotProvenCode.class()
        );
        assert_eq!(
            DestinationReason::ProvenCodeNoOwner.class(),
            DestinationClass::DynamicMips
        );
    }

    #[test]
    fn closure_known_and_open_register_targets_have_distinct_static_receipts() {
        let receipt = |words: &[u32]| {
            let bytes = asm(words);
            let rom = rom_with_bank(&bytes);
            let facts = facts_for(bytes.len() as u32, &[BASE, BASE + 16]);
            let snapshot = compose(&rom, &facts, &bytes, &[BASE, BASE + 16]);
            static_cpu_closure(&[snapshot])
        };
        // lui t0,0x8000 / ori t0,t0,16 / jr t0 / nop
        let known = receipt(&[0x3c08_8000, 0x3508_0010, 0x0100_0008, NOP, JR_RA, NOP]);
        let open = receipt(&[NOP, NOP, 0x0100_0008, NOP, JR_RA, NOP]);
        assert_eq!(
            (known.open_indirect_sites, known.verified_indirect_edges),
            (0, 1)
        );
        assert_eq!(
            (open.open_indirect_sites, open.verified_indirect_edges),
            (1, 0)
        );
        assert_eq!(
            (known.scoreboard.unsupported, open.scoreboard.unsupported),
            (0, 0)
        );

        let mut counts = CpuRunCounts::default();
        let mode = CpuRunMode::StrictProduction;
        assert_eq!(
            open.check_counts(mode, &counts),
            Err(CpuGateError::NoExecution)
        );
        counts.verified_aot_entries = 1;
        assert_eq!(open.check_counts(mode, &counts), Ok(()));
        counts.declined_turns = 1;
        assert_eq!(
            open.check_counts(mode, &counts),
            Err(CpuGateError::RuntimeUnsupported(1))
        );
        counts.declined_turns = 0;
        counts.generation_misses = 1;
        assert_eq!(
            open.check_counts(mode, &counts),
            Err(CpuGateError::GenerationMiss(1))
        );
        counts.generation_misses = 0;
        counts.dev_interpreter_entries = 1;
        assert_eq!(
            open.check_counts(mode, &counts),
            Err(CpuGateError::Interpreter(1))
        );
        assert_eq!(
            known.check_counts(mode, &counts),
            Err(CpuGateError::Interpreter(1))
        );
    }

    #[test]
    fn closure_grades_an_observed_aot_run_against_the_linked_build() {
        use fn64_cpu_runtime::{
            measure_cpu_run, static_execution_build_receipt_v2, BankId, BlockExit, BlockProgram,
            BlockRun, CodeBank, ExecutionKey, GeneratedBankRunner, GuestPc, InstructionBudget,
            ProgramArtifactIdentity, Rdram, RecompContext,
        };
        let words = [0x0100_0008, NOP, JR_RA, NOP];
        let bytes = asm(&words);
        let rom = rom_with_bank(&bytes);
        let facts = facts_for(bytes.len() as u32, &[BASE, BASE + 8]);
        let snapshot = compose(&rom, &facts, &bytes, &[BASE, BASE + 8]);
        let closure = static_cpu_closure(&[snapshot]);
        assert_eq!(closure.open_indirect_sites, 1);
        let bank = BankId::new(42);
        let mut program = BlockProgram::new();
        program
            .register(
                CodeBank::new(bank, GuestPc::new(BASE), words.to_vec()).unwrap(),
                GeneratedBankRunner::new_with_artifact_identity(
                    bank,
                    |entry, _, ctx, _| {
                        let exit = if entry.pc.get() == BASE {
                            let target = ctx.r_u32(8);
                            ctx.record_indirect_transfer(entry.bank.get(), BASE, 8, target, None);
                            BlockExit::Transfer(ExecutionKey::new(entry.bank, GuestPc::new(target)))
                        } else {
                            BlockExit::ThreadReturn
                        };
                        BlockRun::new(exit, 2)
                    },
                    ProgramArtifactIdentity::new([42; 32]),
                ),
            )
            .unwrap();
        let execute = || {
            let mut ctx = RecompContext::new();
            ctx.set_r32(8, (BASE + 8) as i32);
            let result = program
                .dispatch(
                    ExecutionKey::new(bank, GuestPc::new(BASE)),
                    InstructionBudget::new(4).unwrap(),
                    &mut ctx,
                    &mut Rdram::new(&mut []),
                    &mut |source, target| program.code().resolve_transfer(source, target),
                )
                .unwrap();
            (result, ctx.evidence_snapshot_v1())
        };
        let baseline = execute();
        let (observed, run) = measure_cpu_run(execute);
        assert_eq!(observed, baseline);
        assert_eq!(observed.0.exit, BlockExit::ThreadReturn);
        assert_eq!(run.counts().verified_indirect_transfers, 1);
        assert_eq!(run.counts().dev_interpreter_entries, 0);
        let build = static_execution_build_receipt_v2();
        let expected = if build.production_aot && !build.dynamic_mapped_runtime {
            Ok(())
        } else {
            Err(CpuGateError::DiagnosticBuild)
        };
        assert_eq!(closure.require_strict_production(&run), expected);
        println!("{}", serde_json::to_string(&run).unwrap());
    }

    #[test]
    fn open_indirect_targets_classify_dynamic_mips() {
        // `jr $t0` with $t0 never constructed: an OPEN indirect site.
        let jr_t0 = 0x0100_0008;
        let bytes = asm(&[jr_t0, NOP]);
        let rom = rom_with_bank(&bytes);
        let facts = facts_for(bytes.len() as u32, &[BASE]);
        let snapshot = compose(&rom, &facts, &bytes, &[BASE]);

        let board = scoreboard(std::slice::from_ref(&snapshot));
        assert_eq!(
            board.dynamic_mips, 1,
            "one open indirect site is one dynamic_mips destination: {board:?}"
        );
        assert_eq!(
            *board.per_reason.get("open_indirect_site").unwrap(),
            1,
            "{board:?}"
        );
        assert_eq!(board.unsupported, 0);
    }

    #[test]
    fn transfer_into_unmapped_classifies_unsupported() {
        // A `j` to an address far outside the mapped bank. The tail target is
        // concrete and lands outside every mapping.
        let far = 0x8090_0000u32;
        let j_far = 0x0800_0000 | (far >> 2) & 0x03ff_ffff;
        let bytes = asm(&[j_far, NOP]);
        let rom = rom_with_bank(&bytes);
        let facts = facts_for(bytes.len() as u32, &[BASE]);
        let snapshot = compose(&rom, &facts, &bytes, &[BASE]);

        let board = scoreboard(std::slice::from_ref(&snapshot));
        assert_eq!(
            board.unsupported, 1,
            "the j-target is outside every mapping: {board:?}"
        );
        assert_eq!(
            *board.per_reason.get("outside_all_mappings").unwrap(),
            1,
            "{board:?}"
        );

        let audit = unsupported_destination_audit_v1(std::slice::from_ref(&snapshot));
        assert_eq!(
            audit,
            vec![UnsupportedDestinationAuditV1 {
                destination_va: far,
                reason: DestinationReason::OutsideAllMappings,
                incoming: vec![IncomingTransferV1 {
                    bank: "bank".to_string(),
                    block_start_va: BASE,
                    block_end_va: BASE + 8,
                    source_site_va: BASE,
                    kind: ConcreteTransferKind::Tail,
                }],
            }]
        );
    }

    #[test]
    fn only_exclusively_static_unsupported_targets_get_trap_stubs() {
        use ConcreteTransferKind::*;

        let mut destination = UnsupportedDestinationAuditV1 {
            destination_va: 0x83F0_23F4,
            reason: DestinationReason::OutsideAllMappings,
            incoming: vec![],
        };
        assert_eq!(destination.trap_stub_region(), None);
        for kind in [
            Call,
            Tail,
            BranchTaken { link: false },
            BranchLikelyTaken { link: true },
        ] {
            destination.incoming.push(IncomingTransferV1 {
                bank: "bank".to_string(),
                block_start_va: BASE,
                block_end_va: BASE + 8,
                source_site_va: BASE,
                kind,
            });
        }
        let mut other = destination.clone();
        other.destination_va = 0xA800_0000;
        assert_eq!(
            unbacked_target_stubs(&[destination.clone(), other]),
            UnbackedTargetStubs {
                no_device: 1,
                absent_device: 1,
            }
        );
        for kind in [
            ResolvedIndirectJump,
            ResolvedIndirectCall,
            CallContinuation,
            PlainFallthrough,
        ] {
            destination.incoming[0].kind = kind;
            assert_eq!(destination.trap_stub_region(), None, "{kind:?}");
        }
    }

    #[test]
    fn sp_kseg0_and_mirror_static_transfers_get_no_device_stub_while_kseg1_dmem_imem_refuse() {
        let make = |va, kind| UnsupportedDestinationAuditV1 {
            destination_va: va,
            reason: DestinationReason::OutsideAllMappings,
            incoming: vec![IncomingTransferV1 {
                bank: "boot".to_string(),
                block_start_va: BASE,
                block_end_va: BASE + 8,
                source_site_va: BASE,
                kind,
            }],
        };
        // SP repeat mirrors (both KSEG0 and KSEG1) and cached KSEG0 SP DMEM/IMEM
        // compile to loud NoDevice trap stubs for static transfers.
        for va in [
            0x8400_0000,
            0x8400_0FFC,
            0x8400_1000,
            0x8400_1FFC,
            0x8400_2000,
            0x8400_4338,
            0x8403_FFFC,
            0xA400_2000,
            0xA403_FFFC,
        ] {
            assert_eq!(
                make(va, ConcreteTransferKind::Tail).trap_stub_region(),
                Some(UnbackedFetchRegion::NoDevice),
                "{va:#010X}"
            );
            assert_eq!(
                make(va, ConcreteTransferKind::Call).trap_stub_region(),
                Some(UnbackedFetchRegion::NoDevice),
                "{va:#010X}"
            );
        }
        // Negative controls: uncached KSEG1 canonical SP DMEM/IMEM still refuse
        // (IPL3/CPU code executes uncached there), and non-static edges into KSEG0
        // SP DMEM/IMEM still refuse.
        for va in [0xA400_0000, 0xA400_0FFC, 0xA400_1000, 0xA400_1FFC] {
            assert_eq!(
                make(va, ConcreteTransferKind::Tail).trap_stub_region(),
                None,
                "{va:#010X}"
            );
        }
        for kind in [
            ConcreteTransferKind::ResolvedIndirectJump,
            ConcreteTransferKind::ResolvedIndirectCall,
            ConcreteTransferKind::PlainFallthrough,
            ConcreteTransferKind::CallContinuation,
        ] {
            assert_eq!(make(0x8400_0000, kind).trap_stub_region(), None, "{kind:?}");
        }
    }

    #[test]
    fn unmapped_hardware_domains_keep_concrete_transfers_unsupported() {
        use UnmappedHardwareDomain::{ExpansionPakRdram, RspDmem, RspImem};

        for (target, expected_domain) in [
            (0x803f_fffcu32, None),
            (0x8040_0000, Some(ExpansionPakRdram)),
            (0x807f_fffc, Some(ExpansionPakRdram)),
            (0x8080_0000, None),
            (0x8400_0000, Some(RspDmem)),
            (0x8400_0ffc, Some(RspDmem)),
            (0x8400_1000, Some(RspImem)),
            (0x8400_1ffc, Some(RspImem)),
            (0x8400_2000, None),
        ] {
            let bytes = asm(&[0x0800_0000 | ((target >> 2) & 0x03ff_ffff), NOP]);
            let rom = rom_with_bank(&bytes);
            let facts = facts_for(bytes.len() as u32, &[BASE]);
            let snapshot = compose(&rom, &facts, &bytes, &[BASE]);
            let snapshots = std::slice::from_ref(&snapshot);
            let audit = unsupported_destination_audit_v1(snapshots);
            assert_eq!(audit.len(), 1);
            assert_eq!(audit[0].destination_va, target);
            assert_eq!(
                audit[0].reason.unmapped_hardware_domain(target),
                expected_domain
            );
            let board = scoreboard(snapshots);
            assert_eq!(board.unsupported, 1);
            assert_eq!(board.reason_count(DestinationReason::OutsideAllMappings), 1);
            assert_eq!(board.dynamic_mips, 0);
        }

        let unmapped = DestinationReason::OutsideAllMappings;
        assert_eq!(
            unmapped.unmapped_hardware_domain(0xa040_0000),
            Some(ExpansionPakRdram)
        );
        assert_eq!(
            unmapped.unmapped_hardware_domain(0xa400_0000),
            Some(RspDmem)
        );
        assert_eq!(
            unmapped.unmapped_hardware_domain(0xa400_1000),
            Some(RspImem)
        );
        assert_eq!(unmapped.unmapped_hardware_domain(0x0400_1000), None);
        assert_eq!(
            DestinationReason::InProvenBlock.unmapped_hardware_domain(0x8040_0000),
            None
        );
    }

    #[test]
    fn cold_frontier_decoded_runtime_image_requires_a_proven_destination() {
        use crate::materialized_image::{
            evaluate_materialized_image_v1, MaterializedImageLimitsV1,
        };
        use flate2::{write::DeflateEncoder, Compression};
        use std::io::Write;

        let start = BASE + 0x0040_0000;
        let output = asm(&[JR_RA, NOP]);
        let end = start + output.len() as u32;
        let call = 0x0c00_0000 | ((start >> 2) & 0x03ff_ffff);
        let tail = 0x0800_0000 | ((end >> 2) & 0x03ff_ffff);
        let boot = asm(&[call, NOP, tail, NOP]);
        let mut payload = boot.clone();
        payload.extend_from_slice(&[0x11, 0x72]);
        payload.extend_from_slice(&(output.len() as u32).to_be_bytes());
        let mut encoder = DeflateEncoder::new(payload, Compression::default());
        encoder.write_all(&output).unwrap();
        let mut payload = encoder.finish().unwrap();
        let source = MaterializedImageSourceV1 {
            rom_space: RomAddressSpace::Physical,
            rom_start: ROM_START + boot.len() as u32,
            rom_end: ROM_START + payload.len() as u32,
            cursor: 0,
        };
        payload.resize(payload.len().next_multiple_of(4), 0);
        let rom = rom_with_bank(&payload);
        let mut facts = facts_for(boot.len() as u32, &[BASE]);
        let image = evaluate_materialized_image_v1(
            &rom,
            &facts,
            &source,
            &MaterializationEvaluatorV1::HeaderedRawDeflateSequenceV1 { stream_count: 1 },
            MaterializedImageLimitsV1::default(),
        )
        .unwrap();
        assert_eq!(image.bytes(), output);
        let fact = facts.insert(Fact::EvaluatedImage {
            bank: "runtime".into(),
            va_start: start,
            va_end: end,
            receipt: image.receipt().clone(),
        });

        let runtime = |db: &FactDb| {
            compose_materialized_bank_v1(
                &rom,
                db,
                MaterializedBankInput {
                    bank: "runtime",
                    va_start: start,
                    bytes: &output,
                    seed_roots: &[],
                },
            )
        };
        facts
            .conclude(
                "bank:runtime",
                ProofState::Supported,
                vec![fact],
                "candidate load",
            )
            .unwrap();
        assert!(matches!(
            runtime(&facts),
            Err(crate::snapshot::SnapshotError::MissingProvenBacking { .. })
        ));
        let mut snapshots = vec![compose(&rom, &facts, &boot, &[BASE])];
        assert_eq!(
            scoreboard(&snapshots).reason_count(DestinationReason::OutsideAllMappings),
            2
        );
        assert!(
            classified_destinations(&snapshots).contains(&ClassifiedDestination {
                va: start,
                reason: DestinationReason::OutsideAllMappings,
            })
        );

        facts
            .conclude(
                "bank:runtime",
                ProofState::Proven,
                vec![fact],
                "synthetic load",
            )
            .unwrap();
        snapshots.push(runtime(&facts).unwrap());
        assert!(
            classified_destinations(&snapshots).contains(&ClassifiedDestination {
                va: start,
                reason: DestinationReason::MappedNotProvenCode,
            })
        );
        let audit = unsupported_destination_audit_v1(&snapshots);
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].destination_va, end);
        assert_eq!(audit[0].reason, DestinationReason::OutsideAllMappings);
    }

    #[test]
    fn only_proven_evaluated_images_contribute_mapped_geometry() {
        let bytes = asm(&[JR_RA, NOP]);
        let rom = rom_with_bank(&bytes);
        let facts = facts_for(bytes.len() as u32, &[BASE]);
        let mut snapshot = compose(&rom, &facts, &bytes, &[BASE]);
        let evaluated_start = BASE + 0x1000;
        let evaluated_end = evaluated_start + 8;
        let evaluated = snapshot.facts.insert(Fact::EvaluatedImage {
            bank: "evaluated".into(),
            va_start: evaluated_start,
            va_end: evaluated_end,
            receipt: evaluated_receipt(evaluated_end - evaluated_start),
        });
        snapshot
            .facts
            .conclude(
                "bank:evaluated",
                ProofState::Supported,
                vec![evaluated],
                "candidate evaluation only",
            )
            .unwrap();

        assert_eq!(
            ProgramGeometry::from_snapshots(std::slice::from_ref(&snapshot))
                .classify_concrete(evaluated_start),
            DestinationReason::OutsideAllMappings,
            "Supported evaluated bytes are not admitted bank geometry"
        );

        snapshot
            .facts
            .conclude(
                "bank:evaluated",
                ProofState::Proven,
                vec![evaluated],
                "test full proof",
            )
            .unwrap();
        let geometry = ProgramGeometry::from_snapshots(std::slice::from_ref(&snapshot));
        assert_eq!(
            geometry.classify_concrete(evaluated_start),
            DestinationReason::MappedNotProvenCode,
            "Proven evaluated bytes contribute mapping, not code or owner authority"
        );
        assert!(geometry.is_mapped(BASE), "affine mapping remains present");
    }

    #[test]
    fn same_bank_backing_ambiguity_unions_mapping_without_granting_code() {
        let bytes = asm(&[JR_RA, NOP]);
        let rom = rom_with_bank(&bytes);
        let facts = facts_for(bytes.len() as u32, &[BASE]);
        let mut snapshot = compose(&rom, &facts, &bytes, &[BASE]);
        let evaluated_start = BASE + 0x2000;
        let evaluated_end = evaluated_start + 8;
        let evaluated = snapshot.facts.insert(Fact::EvaluatedImage {
            bank: "bank".into(),
            va_start: evaluated_start,
            va_end: evaluated_end,
            receipt: evaluated_receipt(evaluated_end - evaluated_start),
        });
        let affine = snapshot
            .facts
            .facts()
            .iter()
            .position(|fact| matches!(fact, Fact::RomMapping { bank, .. } if bank == "bank"))
            .unwrap();
        snapshot
            .facts
            .conclude(
                "bank:bank",
                ProofState::Proven,
                vec![affine, evaluated],
                "test competing proven backing",
            )
            .unwrap();

        let geometry = ProgramGeometry::from_snapshots(std::slice::from_ref(&snapshot));
        assert!(geometry.is_mapped(BASE), "affine interval remains mapped");
        assert!(
            geometry.is_mapped(evaluated_start),
            "materialized interval joins the same bank's union geometry"
        );
        assert!(!geometry.in_owner(evaluated_start));
        assert!(!geometry.in_block(evaluated_start));
        assert_eq!(
            geometry.classify_concrete(evaluated_start),
            DestinationReason::MappedNotProvenCode
        );
    }

    #[test]
    fn candidate_traversal_root_cannot_manufacture_an_unsupported_transfer() {
        let far = 0x8090_0000u32;
        let jal_far = 0x0c00_0000 | (far >> 2) & 0x03ff_ffff;
        let bytes = asm(&[JR_RA, NOP, jal_far, NOP]);
        let rom = rom_with_bank(&bytes);
        let facts = facts_for(bytes.len() as u32, &[BASE]);

        // BASE+8 is useful as an exploratory traversal hint, but only BASE is
        // an authoritative function entry. The broad CFG may inspect the
        // jal-shaped bytes without making their target executable evidence.
        let snapshot = compose(&rom, &facts, &bytes, &[BASE, BASE + 8]);
        assert!(snapshot.banks[0]
            .closure
            .cfg
            .blocks
            .iter()
            .any(|block| block.start_va == BASE + 8));
        assert!(!snapshot.banks[0]
            .authority_closure
            .cfg
            .blocks
            .iter()
            .any(|block| block.start_va == BASE + 8));

        let board = scoreboard(std::slice::from_ref(&snapshot));
        assert_eq!(board.unsupported, 0, "{board:?}");
        assert!(!classified_destinations(std::slice::from_ref(&snapshot))
            .iter()
            .any(|destination| destination.va == far));
        assert!(unsupported_destination_audit_v1(std::slice::from_ref(&snapshot)).is_empty());
    }

    #[test]
    fn cold_frontier_branch_shaped_data_needs_an_authoritative_source() {
        let source = BASE + 8;
        let target = source + 4 + 0x1000 * 4;
        let bytes = asm(&[JR_RA, NOP, 0x1100_1000, NOP, JR_RA, NOP]);
        let rom = rom_with_bank(&bytes);
        let walk = |entries: &[u32]| {
            let facts = facts_for(bytes.len() as u32, entries);
            compose(&rom, &facts, &bytes, &[BASE, source])
        };
        let data = walk(&[BASE]);
        assert!(data.banks[0].closure.cfg.blocks.iter().any(|block| {
            block.start_va == source
                && concrete_successors(block)
                    .iter()
                    .any(|edge| edge.destination_va == target)
        }));
        assert!(!classified_destinations(&[data])
            .iter()
            .any(|d| d.va == target));

        let audit = unsupported_destination_audit_v1(&[walk(&[BASE, source])]);
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].destination_va, target);
        assert_eq!(audit[0].reason, DestinationReason::OutsideAllMappings);
        assert_eq!(audit[0].incoming[0].source_site_va, source);
        assert_eq!(
            audit[0].incoming[0].kind,
            ConcreteTransferKind::BranchTaken { link: false }
        );
    }

    #[test]
    fn authoritative_non_owner_block_retains_its_concrete_transfer() {
        let far = 0x8090_0000u32;
        let jump_far = 0x0800_0000 | (far >> 2) & 0x03ff_ffff;
        let branch_to_jump = 0x1100_0003; // beq $t0, $zero, +3
        let jr_t0 = 0x0100_0008;
        let bytes = asm(&[branch_to_jump, NOP, jr_t0, NOP, jump_far, NOP]);
        let rom = rom_with_bank(&bytes);
        let facts = facts_for(bytes.len() as u32, &[BASE]);
        let snapshot = compose(&rom, &facts, &bytes, &[BASE]);

        assert_eq!(
            snapshot.banks[0]
                .authority_closure
                .cfg
                .word_class
                .get(&(BASE + 8)),
            Some(&crate::cfg::WordClass::ProvenCode),
            "fallthrough open indirect at BASE+8 must be reached"
        );

        assert!(!snapshot.banks[0]
            .owner_proof
            .assessments
            .iter()
            .any(|assessment| matches!(assessment, OwnerAssessment::Proven { .. })));
        assert!(snapshot.banks[0]
            .block_proof
            .assessments
            .iter()
            .any(|assessment| matches!(assessment, BlockAssessment::Proven { block } if block.start_va == BASE + 0x10)));

        let board = scoreboard(std::slice::from_ref(&snapshot));
        assert_eq!(board.unsupported, 1, "{board:?}");
        let audit = unsupported_destination_audit_v1(std::slice::from_ref(&snapshot));
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].destination_va, far);
        assert_eq!(audit[0].incoming[0].source_site_va, BASE + 0x10);
    }

    #[test]
    fn plain_fallthrough_past_mapped_bank_end_is_retained_as_unsupported() {
        let base = 0x8000_0400u32;
        let bytes = asm(&[NOP]);
        let rom = rom_with_bank_at(base, &bytes);
        let facts = facts_for_at(base, bytes.len() as u32, &[base]);
        let mut snapshot = compose_at(&rom, &facts, base, &bytes, &[base]);
        assert_eq!(
            snapshot.banks[0]
                .authority_closure
                .cfg
                .word_class
                .get(&base),
            Some(&WordClass::ProvenCode)
        );
        assert!(matches!(
            snapshot.banks[0].authority_closure.cfg.blocks[0].terminator,
            BlockTerminator::RanOffEnd
        ));
        let block = snapshot.banks[0]
            .closure
            .cfg
            .blocks
            .iter_mut()
            .find(|block| block.start_va == base)
            .expect("one-word root block");
        assert!(matches!(block.terminator, BlockTerminator::RanOffEnd));
        let board = scoreboard(std::slice::from_ref(&snapshot));
        assert_eq!(board.unsupported, 1, "{board:?}");
        assert_eq!(
            classified_destinations(std::slice::from_ref(&snapshot)),
            vec![ClassifiedDestination {
                va: base + 4,
                reason: DestinationReason::OutsideAllMappings,
            }]
        );
        let audit = unsupported_destination_audit_v1(std::slice::from_ref(&snapshot));
        assert_eq!(
            audit,
            vec![UnsupportedDestinationAuditV1 {
                destination_va: base + 4,
                reason: DestinationReason::OutsideAllMappings,
                incoming: vec![IncomingTransferV1 {
                    bank: "bank".to_string(),
                    block_start_va: base,
                    block_end_va: base + 4,
                    source_site_va: base,
                    kind: ConcreteTransferKind::RanOffEndFallthrough,
                }],
            }]
        );
    }

    #[test]
    fn call_target_and_end_of_bank_continuation_are_both_retained() {
        let base = 0x8000_0400u32;
        let far = 0x8090_0000u32;
        let jal_far = 0x0c00_0000 | (far >> 2) & 0x03ff_ffff;
        let bytes = asm(&[jal_far, NOP]);
        let rom = rom_with_bank_at(base, &bytes);
        let facts = facts_for_at(base, bytes.len() as u32, &[base]);
        let snapshot = compose_at(&rom, &facts, base, &bytes, &[base]);

        let board = scoreboard(std::slice::from_ref(&snapshot));
        assert_eq!(board.unsupported, 2, "{board:?}");
        let audit = unsupported_destination_audit_v1(std::slice::from_ref(&snapshot));
        assert_eq!(
            audit
                .iter()
                .map(|destination| destination.destination_va)
                .collect::<Vec<_>>(),
            [base + 8, far]
        );
        assert_eq!(
            audit[0].incoming[0].kind,
            ConcreteTransferKind::CallContinuation
        );
        assert_eq!(audit[1].incoming[0].kind, ConcreteTransferKind::Call);
    }

    #[test]
    fn typed_successor_enumerator_retains_all_modeled_edge_shapes() {
        let call = BasicBlock {
            start_va: BASE,
            end_va: BASE + 8,
            terminator: BlockTerminator::Call {
                target: BASE + 0x40,
                next: BASE + 8,
            },
        };
        assert_eq!(
            concrete_successors(&call),
            [
                ConcreteSuccessor {
                    destination_va: BASE + 0x40,
                    source_site_va: BASE,
                    kind: ConcreteTransferKind::Call,
                },
                ConcreteSuccessor {
                    destination_va: BASE + 8,
                    source_site_va: BASE,
                    kind: ConcreteTransferKind::CallContinuation,
                },
            ]
        );

        let branch = BasicBlock {
            start_va: BASE,
            end_va: BASE + 8,
            terminator: BlockTerminator::BranchLikely {
                target: BASE + 0x40,
                fallthrough: BASE + 8,
                link: true,
            },
        };
        assert_eq!(concrete_successors(&branch).len(), 2);
        assert_eq!(
            concrete_successors(&branch)[1].kind,
            ConcreteTransferKind::BranchLikelyFallthrough { link: true }
        );

        let indirect_call = BasicBlock {
            start_va: BASE,
            end_va: BASE + 8,
            terminator: BlockTerminator::ResolvedIndirect {
                targets: vec![BASE + 0x40, BASE + 0x80],
                via_call: true,
            },
        };
        let successors = concrete_successors(&indirect_call);
        assert_eq!(successors.len(), 3);
        assert_eq!(
            successors[2],
            ConcreteSuccessor {
                destination_va: BASE + 8,
                source_site_va: BASE,
                kind: ConcreteTransferKind::ResolvedIndirectCallContinuation,
            }
        );

        let fallthrough = BasicBlock {
            start_va: BASE,
            end_va: BASE + 4,
            terminator: BlockTerminator::Fallthrough { next: BASE + 4 },
        };
        assert_eq!(
            concrete_successors(&fallthrough),
            [ConcreteSuccessor {
                destination_va: BASE + 4,
                source_site_va: BASE,
                kind: ConcreteTransferKind::PlainFallthrough,
            }]
        );

        let ran_off_end = BasicBlock {
            start_va: BASE,
            end_va: BASE + 4,
            terminator: BlockTerminator::RanOffEnd,
        };
        assert_eq!(
            concrete_successors(&ran_off_end),
            [ConcreteSuccessor {
                destination_va: BASE + 4,
                source_site_va: BASE,
                kind: ConcreteTransferKind::RanOffEndFallthrough,
            }]
        );
    }

    #[test]
    fn unsupported_audit_retains_and_deduplicates_every_incoming_edge() {
        let far = 0x8090_0000u32;
        let j_far = 0x0800_0000 | (far >> 2) & 0x03ff_ffff;
        // Two independently authoritative blocks tail to the same unmapped
        // target. Both source edges must survive while the destination remains
        // one scoreboard item.
        let bytes = asm(&[j_far, NOP, j_far, NOP]);
        let rom = rom_with_bank(&bytes);
        let facts = facts_for(bytes.len() as u32, &[BASE, BASE + 8]);
        let snapshot = compose(&rom, &facts, &bytes, &[BASE, BASE + 8]);

        let audit = unsupported_destination_audit_v1(std::slice::from_ref(&snapshot));
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].destination_va, far);
        assert_eq!(audit[0].incoming.len(), 2, "{audit:?}");
        assert_eq!(audit[0].incoming[0].source_site_va, BASE);
        assert_eq!(audit[0].incoming[1].source_site_va, BASE + 8);

        let duplicate_snapshots = [snapshot.clone(), snapshot];
        assert_eq!(
            unsupported_destination_audit_v1(&duplicate_snapshots),
            audit,
            "duplicate snapshot evidence must not duplicate identical edges"
        );
    }

    #[test]
    fn two_pc_fake_broad_edge_at_proven_source_is_not_projected() {
        let bytes = asm(&[JR_RA, NOP, JR_RA, NOP]);
        let rom = rom_with_bank(&bytes);
        let facts = facts_for(bytes.len() as u32, &[BASE]);
        let mut snapshot = compose(&rom, &facts, &bytes, &[BASE]);

        snapshot.banks[0].closure.cfg.blocks[0].terminator =
            BlockTerminator::Tail { target: BASE + 8 };

        assert!(authority_projected_successors(&snapshot.banks[0]).is_empty());
    }

    #[test]
    fn two_pc_internal_plain_fallthrough_refines_only_ordinary_authority_prefix() {
        let bytes = asm(&[NOP, NOP, JR_RA, NOP]);
        let rom = rom_with_bank(&bytes);
        let facts = facts_for(bytes.len() as u32, &[BASE]);
        let mut snapshot = compose(&rom, &facts, &bytes, &[BASE]);
        let broad = &mut snapshot.banks[0].closure.cfg.blocks[0];

        broad.end_va = BASE + 4;
        broad.terminator = BlockTerminator::Fallthrough { next: BASE + 4 };
        assert_eq!(
            authority_projected_successors(&snapshot.banks[0])
                .into_iter()
                .map(|(_, successor)| successor)
                .collect::<Vec<_>>(),
            [ConcreteSuccessor {
                destination_va: BASE + 4,
                source_site_va: BASE,
                kind: ConcreteTransferKind::PlainFallthrough,
            }]
        );

        let broad = &mut snapshot.banks[0].closure.cfg.blocks[0];
        broad.terminator = BlockTerminator::Fallthrough { next: BASE + 8 };
        assert!(authority_projected_successors(&snapshot.banks[0]).is_empty());

        let broad = &mut snapshot.banks[0].closure.cfg.blocks[0];
        broad.end_va = BASE + 8;
        broad.terminator = BlockTerminator::Tail { target: BASE + 4 };
        assert!(authority_projected_successors(&snapshot.banks[0]).is_empty());

        let broad = &mut snapshot.banks[0].closure.cfg.blocks[0];
        broad.end_va = BASE + 12;
        broad.terminator = BlockTerminator::Fallthrough { next: BASE + 12 };
        assert!(authority_projected_successors(&snapshot.banks[0]).is_empty());
    }

    #[test]
    fn scoreboard_is_deterministic() {
        let jal_callee = 0x0c00_0000 | ((BASE + 8) >> 2) & 0x03ff_ffff;
        let bytes = asm(&[jal_callee, NOP, JR_RA, NOP]);
        let rom = rom_with_bank(&bytes);
        let facts = facts_for(bytes.len() as u32, &[BASE, BASE + 8]);
        let snapshot = compose(&rom, &facts, &bytes, &[BASE, BASE + 8]);
        let first = serde_json::to_string(&scoreboard(std::slice::from_ref(&snapshot))).unwrap();
        for _ in 0..10 {
            let again =
                serde_json::to_string(&scoreboard(std::slice::from_ref(&snapshot))).unwrap();
            assert_eq!(again, first);
        }
    }

    #[test]
    fn low_mem_exception_vector_direct_targets_classify_dynamic_mips_with_strict_bounds() {
        // Bank sits at 0x8000_1000 so low-memory [0x8000_0000, 0x8000_0200)
        // and its KSEG1 alias [0xA000_0000, 0xA000_0200) are unmapped.
        let base = 0x8000_1000u32;
        let jal_zero = 0x0c00_0000u32; // jal 0x8000_0000
        let jal_gen_exc = 0x0c00_0000 | ((0x8000_0180u32 >> 2) & 0x03ff_ffff);
        let bytes = asm(&[jal_zero, NOP, jal_gen_exc, NOP, JR_RA, NOP]);
        let rom = rom_with_bank_at(base, &bytes);
        let facts = facts_for_at(base, bytes.len() as u32, &[base]);
        let snapshot = compose_at(&rom, &facts, base, &bytes, &[base]);

        let board = scoreboard(std::slice::from_ref(&snapshot));
        assert_eq!(board.unsupported, 0, "{board:?}");
        assert_eq!(
            board.reason_count(DestinationReason::LowMemExceptionVector),
            2,
            "{board:?}"
        );
        assert_eq!(board.dynamic_mips, 2, "{board:?}");
        assert_eq!(
            board.tally(DestinationClass::DynamicMips).bytes,
            8,
            "{board:?}"
        );

        let geometry = ProgramGeometry::from_snapshots(std::slice::from_ref(&snapshot));
        for va in [0x8000_0000u32, 0x8000_0180, 0x8000_01fc, 0xa000_0000] {
            let reason = geometry.classify_concrete(va);
            assert_eq!(
                reason,
                DestinationReason::LowMemExceptionVector,
                "{va:#010x}"
            );
            assert_eq!(reason.class(), DestinationClass::DynamicMips);
        }
        // Negative controls: boundary pa == 0x200, OS boot globals 0x300,
        // pa == 0x400, unaliased pa == 0x418, and KUSEG 0x0000_0000 must
        // remain OutsideAllMappings (Unsupported).
        for va in [
            0x8000_0200u32,
            0x8000_0300,
            0x8000_0400,
            0x8000_0418,
            0xa000_0200,
            0x0000_0000,
        ] {
            let reason = geometry.classify_concrete(va);
            assert_eq!(
                reason,
                DestinationReason::OutsideAllMappings,
                "negative control {va:#010x} must stay unsupported"
            );
            assert_eq!(reason.class(), DestinationClass::Unsupported);
        }
    }

    #[test]
    fn mapped_physical_alias_classifies_kseg_alias_of_proven_kuseg_bank_as_dynamic_mips() {
        // KSEG0 stub at [0x8000_0400, 0x8000_0418) falls off its end onto
        // 0x8000_0418, whose physical address 0x0000_0418 is already proven
        // under a KUSEG TLB alias bank [0x0010_0418, 0x0010_0428).
        let stub_base = 0x8000_0400u32;
        let stub_bytes = asm(&[NOP, NOP, NOP, NOP, NOP, NOP]);
        assert_eq!(stub_bytes.len(), 0x18);
        let rom = rom_with_bank_at(stub_base, &stub_bytes);
        let facts = facts_for_at(stub_base, stub_bytes.len() as u32, &[stub_base]);
        let mut snapshot = compose_at(&rom, &facts, stub_base, &stub_bytes, &[stub_base]);

        // Attach a proven boot-capture EvaluatedImage mapping KUSEG
        // [0x0010_0418, 0x0010_0428) to physical RDRAM [0x0000_0418, 0x0000_0428).
        let kuseg_start = 0x0010_0418u32;
        let kuseg_len = 0x10u32;
        let kuseg_end = kuseg_start + kuseg_len;
        let phys_start = 0x0000_0418u32;
        let kuseg_receipt = EvaluatedImageReceiptV1 {
            evaluator: MaterializationEvaluatorV1::DeterministicBootCaptureV1 {
                instruction_budget: 1_000,
                rsp_launch_policy: crate::boot_capture::RspLaunchPolicyV1::StopAtFirstLaunch,
                physical_start: phys_start,
                byte_len: kuseg_len,
                generation: 0,
            },
            source: MaterializedImageSourceV1 {
                rom_space: RomAddressSpace::Physical,
                rom_start: 0,
                rom_end: ROM_START + stub_bytes.len() as u32,
                cursor: 0,
            },
            source_sha256: "11".repeat(32),
            output_len: kuseg_len,
            output_sha256: "22".repeat(32),
            streams: Vec::new(),
            trailing_suffix: MaterializedImageSuffixV1 {
                offset: 0,
                len: 0,
                sha256: "33".repeat(32),
            },
        };
        let evaluated_fact = snapshot.facts.insert(Fact::EvaluatedImage {
            bank: "boot_capture_00100418".into(),
            va_start: kuseg_start,
            va_end: kuseg_end,
            receipt: kuseg_receipt,
        });

        // Before Proven conclusion, Supported image must NOT grant physical alias.
        snapshot
            .facts
            .conclude(
                "bank:boot_capture_00100418",
                ProofState::Supported,
                vec![evaluated_fact],
                "candidate capture",
            )
            .unwrap();
        assert_eq!(
            ProgramGeometry::from_snapshots(std::slice::from_ref(&snapshot))
                .classify_concrete(0x8000_0418),
            DestinationReason::OutsideAllMappings
        );

        // Once Proven, KSEG0 0x8000_0418 falls inside PA [0x418, 0x428).
        snapshot
            .facts
            .conclude(
                "bank:boot_capture_00100418",
                ProofState::Proven,
                vec![evaluated_fact],
                "test proven kuseg capture",
            )
            .unwrap();

        let board = scoreboard(std::slice::from_ref(&snapshot));
        assert_eq!(board.unsupported, 0, "{board:?}");
        assert_eq!(
            board.reason_count(DestinationReason::MappedPhysicalAlias),
            1,
            "{board:?}"
        );
        assert_eq!(board.dynamic_mips, 1, "{board:?}");
        assert_eq!(
            classified_destinations(std::slice::from_ref(&snapshot)),
            vec![ClassifiedDestination {
                va: 0x8000_0418,
                reason: DestinationReason::MappedPhysicalAlias,
            }]
        );

        let geometry = ProgramGeometry::from_snapshots(std::slice::from_ref(&snapshot));
        for va in [0x8000_0418u32, 0x8000_0424, 0xa000_0418] {
            let reason = geometry.classify_concrete(va);
            assert_eq!(
                reason,
                DestinationReason::MappedPhysicalAlias,
                "{va:#010x}"
            );
            assert_eq!(reason.class(), DestinationClass::DynamicMips);
        }
        // Negative controls: exact end (0x8000_0428), 4 bytes past end
        // (0x8000_042c), and unrelated KUSEG VA remain OutsideAllMappings.
        for va in [0x8000_0428u32, 0x8000_042c, 0xa000_0428, 0x0020_0418] {
            let reason = geometry.classify_concrete(va);
            assert_eq!(
                reason,
                DestinationReason::OutsideAllMappings,
                "negative control {va:#010x} must stay unsupported"
            );
            assert_eq!(reason.class(), DestinationClass::Unsupported);
        }

        // Negative control: non-RDRAM physical ranges (>= 0x0080_0000) must
        // never contribute to proven physical RDRAM extents or MappedPhysicalAlias.
        let non_rdram_receipt = EvaluatedImageReceiptV1 {
            evaluator: MaterializationEvaluatorV1::DeterministicBootCaptureV1 {
                instruction_budget: 1_000,
                rsp_launch_policy: crate::boot_capture::RspLaunchPolicyV1::StopAtFirstLaunch,
                physical_start: 0x0080_0000,
                byte_len: 0x10,
                generation: 0,
            },
            source: MaterializedImageSourceV1 {
                rom_space: RomAddressSpace::Physical,
                rom_start: 0,
                rom_end: ROM_START + stub_bytes.len() as u32,
                cursor: 0,
            },
            source_sha256: "11".repeat(32),
            output_len: 0x10,
            output_sha256: "22".repeat(32),
            streams: Vec::new(),
            trailing_suffix: MaterializedImageSuffixV1 {
                offset: 0,
                len: 0,
                sha256: "33".repeat(32),
            },
        };
        let non_rdram_fact = snapshot.facts.insert(Fact::EvaluatedImage {
            bank: "non_rdram_bank".into(),
            va_start: 0x0030_0000,
            va_end: 0x0030_0010,
            receipt: non_rdram_receipt,
        });
        snapshot
            .facts
            .conclude(
                "bank:non_rdram_bank",
                ProofState::Proven,
                vec![non_rdram_fact],
                "test non-rdram bound",
            )
            .unwrap();
        let geometry = ProgramGeometry::from_snapshots(std::slice::from_ref(&snapshot));
        assert_eq!(
            geometry.classify_concrete(0x8080_0000),
            DestinationReason::OutsideAllMappings
        );
    }

    #[test]
    fn mapped_physical_alias_never_bypasses_into_proven_data() {
        // 1. KSEG0 -> KSEG1 alias onto a ProvenData / Conflict word inside a
        //    proven KSEG0 bank must fail closed as IntoProvenData (Unsupported).
        let base = 0x8000_0400u32;
        let bytes = asm(&[JR_RA, NOP, NOP, NOP]);
        let rom = rom_with_bank_at(base, &bytes);
        let facts = facts_for_at(base, bytes.len() as u32, &[base]);
        let mut kseg0_snapshot = compose_at(&rom, &facts, base, &bytes, &[base]);
        kseg0_snapshot.banks[0]
            .closure
            .cfg
            .word_class
            .insert(base + 8, WordClass::ProvenData);
        kseg0_snapshot.banks[0]
            .closure
            .cfg
            .word_class
            .insert(base + 12, WordClass::Conflict);

        let geometry = ProgramGeometry::from_snapshots(std::slice::from_ref(&kseg0_snapshot));
        assert_eq!(
            geometry.classify_concrete(0xa000_0400),
            DestinationReason::MappedPhysicalAlias
        );
        for va in [0xa000_0408u32, 0xa000_040c] {
            let reason = geometry.classify_concrete(va);
            assert_eq!(
                reason,
                DestinationReason::IntoProvenData,
                "KSEG1 alias {va:#010x} onto proven data/conflict must fail closed"
            );
            assert_eq!(reason.class(), DestinationClass::Unsupported);
        }

        // 2. KSEG0 -> KUSEG boot-capture alias onto a ProvenData / Conflict
        //    word inside the owning proven KUSEG bank must fail closed as
        //    IntoProvenData (Unsupported), never MappedPhysicalAlias.
        let kuseg_start = 0x0010_0418u32;
        let kuseg_len = 0x10u32;
        let phys_start = 0x0000_0418u32;
        let mut kuseg_snapshot = kseg0_snapshot.clone();
        kuseg_snapshot.banks[0].input.bank = "boot_capture_00100418".into();
        kuseg_snapshot.banks[0].input.va_start = kuseg_start;
        kuseg_snapshot.banks[0].input.va_end = kuseg_start + kuseg_len;
        kuseg_snapshot.banks[0].closure.cfg.word_class = BTreeMap::from([
            (kuseg_start, WordClass::ProvenCode),
            (kuseg_start + 4, WordClass::ProvenData),
            (kuseg_start + 8, WordClass::Conflict),
        ]);
        let kuseg_receipt = EvaluatedImageReceiptV1 {
            evaluator: MaterializationEvaluatorV1::DeterministicBootCaptureV1 {
                instruction_budget: 1_000,
                rsp_launch_policy: crate::boot_capture::RspLaunchPolicyV1::StopAtFirstLaunch,
                physical_start: phys_start,
                byte_len: kuseg_len,
                generation: 0,
            },
            source: MaterializedImageSourceV1 {
                rom_space: RomAddressSpace::Physical,
                rom_start: 0,
                rom_end: ROM_START + bytes.len() as u32,
                cursor: 0,
            },
            source_sha256: "11".repeat(32),
            output_len: kuseg_len,
            output_sha256: "22".repeat(32),
            streams: Vec::new(),
            trailing_suffix: MaterializedImageSuffixV1 {
                offset: 0,
                len: 0,
                sha256: "33".repeat(32),
            },
        };
        let evaluated_fact = kuseg_snapshot.facts.insert(Fact::EvaluatedImage {
            bank: "boot_capture_00100418".into(),
            va_start: kuseg_start,
            va_end: kuseg_start + kuseg_len,
            receipt: kuseg_receipt,
        });
        kuseg_snapshot
            .facts
            .conclude(
                "bank:boot_capture_00100418",
                ProofState::Proven,
                vec![evaluated_fact],
                "test proven kuseg capture with data words",
            )
            .unwrap();
        // Also verify end-to-end scoreboard fails closed when an authoritative
        // KSEG0 transfer targets the ProvenData physical alias.
        let stub_base = 0x8000_0400u32;
        let jal_data_alias = 0x0c00_0000 | ((0x8000_041cu32 >> 2) & 0x03ff_ffff);
        let stub_bytes = asm(&[jal_data_alias, NOP, JR_RA, NOP]);
        let stub_rom = rom_with_bank_at(stub_base, &stub_bytes);
        let stub_facts = facts_for_at(stub_base, stub_bytes.len() as u32, &[stub_base]);
        let stub_snapshot = compose_at(&stub_rom, &stub_facts, stub_base, &stub_bytes, &[stub_base]);

        let snapshots = [stub_snapshot, kuseg_snapshot];
        let geometry = ProgramGeometry::from_snapshots(&snapshots);
        assert_eq!(
            geometry.classify_concrete(0x8000_0418),
            DestinationReason::MappedPhysicalAlias
        );
        for va in [0x8000_041cu32, 0x8000_0420, 0xa000_041c] {
            let reason = geometry.classify_concrete(va);
            assert_eq!(
                reason,
                DestinationReason::IntoProvenData,
                "KSEG alias {va:#010x} onto KUSEG proven data/conflict must fail closed"
            );
            assert_eq!(reason.class(), DestinationClass::Unsupported);
        }
        let board = scoreboard(&snapshots);
        assert_eq!(board.unsupported, 1, "{board:?}");
        assert_eq!(
            board.reason_count(DestinationReason::IntoProvenData),
            1,
            "{board:?}"
        );
        assert_eq!(
            board.reason_count(DestinationReason::MappedPhysicalAlias),
            0,
            "{board:?}"
        );
    }

    #[test]
    fn deterministic_boot_capture_v2_emits_physical_extent_and_matches_v1_alias_rules() {
        let base = 0x8000_0400u32;
        let bytes = asm(&[JR_RA, NOP, NOP, NOP]);
        let rom = rom_with_bank_at(base, &bytes);
        let facts = facts_for_at(base, bytes.len() as u32, &[base]);
        let mut v2_snapshot = compose_at(&rom, &facts, base, &bytes, &[base]);

        let kuseg_start = 0x0010_0418u32;
        let kuseg_len = 0x10u32;
        let phys_start = 0x0000_0418u32;
        v2_snapshot.banks[0].input.bank = "boot_capture_v2_00100418".into();
        v2_snapshot.banks[0].input.va_start = kuseg_start;
        v2_snapshot.banks[0].input.va_end = kuseg_start + kuseg_len;
        v2_snapshot.banks[0].closure.cfg.word_class = BTreeMap::from([
            (kuseg_start, WordClass::ProvenCode),
            (kuseg_start + 4, WordClass::ProvenData),
            (kuseg_start + 8, WordClass::Conflict),
        ]);

        let v2_receipt = EvaluatedImageReceiptV1 {
            evaluator: MaterializationEvaluatorV1::DeterministicBootCaptureV2 {
                instruction_budget: 200_000_000,
                rsp_launch_policy: crate::boot_capture::RspLaunchPolicyV1::CompleteModeledTasks,
                input_schedule: crate::boot_capture::BootInputScheduleV1::TitleAdvanceV1,
                vi_cadence: Default::default(),
                physical_start: phys_start,
                byte_len: kuseg_len,
                generation: 1,
            },
            source: MaterializedImageSourceV1 {
                rom_space: RomAddressSpace::Physical,
                rom_start: 0,
                rom_end: ROM_START + bytes.len() as u32,
                cursor: 0,
            },
            source_sha256: "11".repeat(32),
            output_len: kuseg_len,
            output_sha256: "22".repeat(32),
            streams: Vec::new(),
            trailing_suffix: MaterializedImageSuffixV1 {
                offset: 0,
                len: 0,
                sha256: "33".repeat(32),
            },
        };
        let evaluated_fact = v2_snapshot.facts.insert(Fact::EvaluatedImage {
            bank: "boot_capture_v2_00100418".into(),
            va_start: kuseg_start,
            va_end: kuseg_start + kuseg_len,
            receipt: v2_receipt,
        });

        // Supported V2 image must not emit a physical extent or grant alias.
        v2_snapshot
            .facts
            .conclude(
                "bank:boot_capture_v2_00100418",
                ProofState::Supported,
                vec![evaluated_fact],
                "candidate v2 capture",
            )
            .unwrap();
        assert!(!v2_snapshot
            .proven_physical_rdram_extents()
            .iter()
            .any(|e| e.bank == "boot_capture_v2_00100418"));
        assert_eq!(
            ProgramGeometry::from_snapshots(std::slice::from_ref(&v2_snapshot))
                .classify_concrete(0x8000_0418),
            DestinationReason::OutsideAllMappings
        );

        // Once Proven, V2 emits its exact ProvenPhysicalRdramExtentV1 and
        // participates in MappedPhysicalAlias / IntoProvenData identically to V1.
        v2_snapshot
            .facts
            .conclude(
                "bank:boot_capture_v2_00100418",
                ProofState::Proven,
                vec![evaluated_fact],
                "proven v2 capture",
            )
            .unwrap();
        assert!(v2_snapshot.proven_physical_rdram_extents().contains(
            &ProvenPhysicalRdramExtentV1 {
                bank: "boot_capture_v2_00100418".into(),
                va_start: kuseg_start,
                phys_start,
                byte_len: kuseg_len,
            }
        ));

        let geometry = ProgramGeometry::from_snapshots(std::slice::from_ref(&v2_snapshot));
        for va in [0x8000_0418u32, 0xa000_0418, 0x8000_0424] {
            assert_eq!(
                geometry.classify_concrete(va),
                DestinationReason::MappedPhysicalAlias,
                "V2 alias {va:#010x} must classify as MappedPhysicalAlias"
            );
        }
        for va in [0x8000_041cu32, 0x8000_0420, 0xa000_041c] {
            let reason = geometry.classify_concrete(va);
            assert_eq!(
                reason,
                DestinationReason::IntoProvenData,
                "V2 alias {va:#010x} onto ProvenData/Conflict must fail closed"
            );
            assert_eq!(reason.class(), DestinationClass::Unsupported);
        }
        for va in [0x8000_0428u32, 0x8080_0000] {
            assert_eq!(
                geometry.classify_concrete(va),
                DestinationReason::OutsideAllMappings,
                "V2 out-of-extent {va:#010x} must stay OutsideAllMappings"
            );
        }
    }
}

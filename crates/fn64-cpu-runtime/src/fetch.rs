//! Canonical 32-bit instruction fetch with separate virtual control-flow and
//! physical admitted-word identities.
//!
//! The VR4300 applies branch, jump/link, EPC, and Cause.BD rules to virtual
//! PCs. Executable admission, however, names the physical word selected by the
//! current TLB/direct-segment translation and its immutable [`BankId`]
//! generation. Keeping those values in distinct types prevents a mapped alias
//! from changing architectural control flow and prevents a virtual lookup from
//! executing stale bytes after a remap.

use std::cell::Cell;
use std::collections::BTreeMap;
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
use std::collections::HashMap;
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
use std::num::NonZeroUsize;

use crate::decode;
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
use crate::decoder::Instruction;
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
use crate::dynamic_store::{
    AdmissionDisposition, BlockEnd, BlockKey64, BlockTerminatorKind, BlockValidation,
    DecodedDynamicInstr, DynamicUnitStore, GuestVAddr, PhysicalWordAddr, SlabDynamicUnitStore,
    StaticAdmission, StaticCatalogRevision, UnitIndex,
};
use crate::execution::{
    BankId, BlockExit, BlockRun, CpuException, CpuFault, CpuFaultKind, ExecutionKey,
    GeneratedBankRunner, GuestPc, InstructionBudget, InstructionWordIdentity,
    ProgramArtifactIdentity,
};
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
use crate::MAX_DYNAMIC_BLOCK_INSTRUCTIONS;
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
use crate::idle_spin::{AdmittedCounterLoop, CounterIncrement};
#[cfg(feature = "dev-interpreter")]
use crate::interp::run_instruction_unit_with_memory_port;
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
use crate::semantic::run_predecoded_basic_block_with_memory_port;
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
use crate::semantic::run_predecoded_instruction_unit_with_memory_port;
#[cfg(feature = "dev-interpreter")]
use crate::interp::UnsupportedOp;
use crate::runtime::{DataAccessError, Rdram, RecompContext, TlbFaultKind};
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
use crate::semantic::{MemoryPort, NoMmio};

// Build the runtime with --cfg fn64_dynamic_histogram for cumulative per-thread
// samples every 250k admitted turns. Guard failures can overlap. Load/store
// bins count checked attempts of 1, 2, 4 and 8 bytes, including delay slots.
// No TLS access, logging or runtime switch in an ordinary build.
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
#[allow(unexpected_cfgs)]
pub(crate) const HISTOGRAM: bool = cfg!(fn64_dynamic_histogram);

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
#[derive(Debug, Default)]
pub(crate) struct DynamicHistogram {
    turns: u64,
    charged: u64,
    direct: u64,
    kernel_segment: u64,
    refreshed: u64,
    self_transfer: u64,
    l1: u64,
    l2: u64,
    new: u64,
    admission_changed: u64,
    pub(crate) page_written: u64,
    pub(crate) external_writer: u64,
    pub(crate) new_view: u64,
    missing_fetch: u64,
    cross_page_slot: u64,
    transfer: u64,
    call: u64,
    other: u64,
    pub(crate) loads: [u64; 4],
    pub(crate) stores: [u64; 4],
}

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
#[inline(always)]
pub(crate) fn histogram(record: impl FnOnce(&mut DynamicHistogram)) {
    if HISTOGRAM {
        thread_local! {
            static COUNTS: std::cell::RefCell<DynamicHistogram> = Default::default();
        }
        COUNTS.with_borrow_mut(record);
    }
}

thread_local! {
    static ADMISSIONS: Cell<Option<(u64, u64)>> = const { Cell::new(None) };
}

/// Per-thread count and wall nanoseconds for newly admitted dynamic blocks.
pub fn block_admissions() -> Option<(u64, u64)> {
    ADMISSIONS.get()
}

pub fn measure_block_admissions(enabled: bool) {
    ADMISSIONS.set(enabled.then_some((0, 0)));
}

/// One immutable contiguous physical code span.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhysicalCodeSpan {
    bank: BankId,
    start: u32,
    words: Vec<u32>,
}

impl PhysicalCodeSpan {
    pub fn new(bank: BankId, start: u32, words: Vec<u32>) -> Result<Self, PhysicalCodeError> {
        if start & 3 != 0 {
            return Err(PhysicalCodeError::UnalignedStart { bank, start });
        }
        if words.is_empty() {
            return Err(PhysicalCodeError::Empty { bank });
        }
        let len = u32::try_from(words.len())
            .ok()
            .and_then(|words| words.checked_mul(4))
            .ok_or(PhysicalCodeError::AddressOverflow { bank, start })?;
        start
            .checked_add(len)
            .ok_or(PhysicalCodeError::AddressOverflow { bank, start })?;
        Ok(Self { bank, start, words })
    }

    pub const fn bank(&self) -> BankId {
        self.bank
    }

    pub const fn start(&self) -> u32 {
        self.start
    }

    pub fn end(&self) -> u32 {
        self.start + self.words.len() as u32 * 4
    }

    fn resolve(&self, physical_address: u32) -> Option<u32> {
        let offset = physical_address.checked_sub(self.start)?;
        if offset & 3 != 0 {
            return None;
        }
        self.words.get((offset / 4) as usize).copied()
    }
}

/// One immutable physical executable image/generation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhysicalCodeBank {
    id: BankId,
    spans: Vec<PhysicalCodeSpan>,
}

impl PhysicalCodeBank {
    pub fn new(id: BankId, start: u32, words: Vec<u32>) -> Result<Self, PhysicalCodeError> {
        Self::from_spans(id, vec![PhysicalCodeSpan::new(id, start, words)?])
    }

    pub fn from_spans(
        id: BankId,
        mut spans: Vec<PhysicalCodeSpan>,
    ) -> Result<Self, PhysicalCodeError> {
        if spans.is_empty() {
            return Err(PhysicalCodeError::Empty { bank: id });
        }
        for span in &spans {
            if span.bank != id {
                return Err(PhysicalCodeError::SpanBankMismatch {
                    bank: id,
                    span_bank: span.bank,
                    start: span.start,
                });
            }
        }
        spans.sort_by_key(PhysicalCodeSpan::start);
        for pair in spans.windows(2) {
            if pair[1].start < pair[0].end() {
                return Err(PhysicalCodeError::OverlappingSpans {
                    bank: id,
                    left_end: pair[0].end(),
                    right_start: pair[1].start,
                });
            }
        }
        Ok(Self { id, spans })
    }

    pub const fn id(&self) -> BankId {
        self.id
    }

    fn resolve(&self, physical_address: u32) -> Option<u32> {
        let candidate = self
            .spans
            .partition_point(|span| span.start <= physical_address)
            .checked_sub(1)?;
        self.spans[candidate].resolve(physical_address)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PhysicalCodeError {
    #[error("{bank} has no physical executable words")]
    Empty {
        bank: BankId,
    },
    #[error("{bank} has unaligned physical code start {start:#010X}")]
    UnalignedStart {
        bank: BankId,
        start: u32,
    },
    #[error("{bank} physical code starting at {start:#010X} exceeds the address space")]
    AddressOverflow {
        bank: BankId,
        start: u32,
    },
    #[error("{bank} cannot own physical span from {span_bank} at {start:#010X}")]
    SpanBankMismatch {
        bank: BankId,
        span_bank: BankId,
        start: u32,
    },
    #[error("{bank} has overlapping physical spans at {left_end:#010X} and {right_start:#010X}")]
    OverlappingSpans {
        bank: BankId,
        left_end: u32,
        right_start: u32,
    },
    #[error("physical code generation {bank} is registered")]
    DuplicateId {
        bank: BankId,
    },
}

/// Registry indexed only by immutable generation and physical word address.
#[derive(Clone, Debug, Default)]
pub struct PhysicalCodeCatalog {
    banks: BTreeMap<BankId, PhysicalCodeBank>,
}

/// Pointer-independent image of one admitted physical code span.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhysicalCodeSpanEvidenceSnapshot {
    pub physical_start: u32,
    pub words: Vec<u32>,
}

/// Pointer-independent physical code generation retained by a block program.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhysicalCodeBankEvidenceSnapshot {
    pub id: BankId,
    pub spans: Vec<PhysicalCodeSpanEvidenceSnapshot>,
}

/// One translated AOT unit and the exact fetch words/artifact identities it binds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MappedAotEvidenceSnapshot {
    pub entry: ExecutionKey,
    pub instructions: Vec<InstructionWordIdentity>,
    pub expected_words: Vec<u32>,
    pub runner_artifact_identity: ProgramArtifactIdentity,
}

impl PhysicalCodeCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, bank: PhysicalCodeBank) -> Result<(), PhysicalCodeError> {
        let id = bank.id;
        if self.banks.contains_key(&id) {
            return Err(PhysicalCodeError::DuplicateId { bank: id });
        }
        self.banks.insert(id, bank);
        Ok(())
    }

    pub fn word(&self, identity: InstructionWordIdentity) -> Option<u32> {
        self.banks
            .get(&identity.bank)?
            .resolve(identity.physical_address)
    }

    pub fn contains_bank(&self, bank: BankId) -> bool {
        self.banks.contains_key(&bank)
    }

    pub fn bank(&self, bank: BankId) -> Option<&PhysicalCodeBank> {
        self.banks.get(&bank)
    }

    pub(crate) fn unregister(&mut self, bank: BankId) -> Option<PhysicalCodeBank> {
        self.banks.remove(&bank)
    }

    pub fn is_empty(&self) -> bool {
        self.banks.is_empty()
    }

    pub fn evidence_snapshot(&self) -> Vec<PhysicalCodeBankEvidenceSnapshot> {
        self.banks
            .values()
            .map(|bank| PhysicalCodeBankEvidenceSnapshot {
                id: bank.id,
                spans: bank
                    .spans
                    .iter()
                    .map(|span| PhysicalCodeSpanEvidenceSnapshot {
                        physical_start: span.start,
                        words: span.words.clone(),
                    })
                    .collect(),
            })
            .collect()
    }
}

/// Precise architectural location of an instruction fetch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstructionFetchSite {
    Primary { pc: GuestPc },
    DelaySlot { branch_pc: GuestPc, pc: GuestPc },
}

impl InstructionFetchSite {
    pub const fn primary(pc: GuestPc) -> Self {
        Self::Primary { pc }
    }

    pub const fn delay_slot(branch_pc: GuestPc) -> Self {
        Self::DelaySlot {
            branch_pc,
            pc: GuestPc::new(branch_pc.get().wrapping_add(4)),
        }
    }

    pub const fn pc(self) -> GuestPc {
        match self {
            Self::Primary { pc } | Self::DelaySlot { pc, .. } => pc,
        }
    }

    pub const fn epc(self) -> GuestPc {
        match self {
            Self::Primary { pc } => pc,
            Self::DelaySlot { branch_pc, .. } => branch_pc,
        }
    }

    pub const fn branch_delay(self) -> bool {
        matches!(self, Self::DelaySlot { .. })
    }
}

/// One word fetched by PA while retaining its architectural VA separately.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FetchedInstruction {
    pub virtual_pc: GuestPc,
    pub identity: InstructionWordIdentity,
    pub word: u32,
}

/// Full identity of one execution-local unit snapshotted from live RDRAM.
/// The digest, rather than its [`BankId`] projection, remains collision
/// authority.
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DynamicMappedUnitIdentityV1(pub(crate) [u8; 32]);

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
impl DynamicMappedUnitIdentityV1 {
    pub const fn bytes(self) -> [u8; 32] {
        self.0
    }
}

/// Result of snapshotting and executing one straight instruction or one
/// indivisible branch/delay pair from live physical RDRAM.
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DynamicMappedRunV1 {
    pub entry: ExecutionKey,
    pub identity: DynamicMappedUnitIdentityV1,
    pub instructions: Vec<InstructionWordIdentity>,
    pub newly_admitted: bool,
    pub run: BlockRun,
}

/// Zero-allocation fast-path variant of [`DynamicMappedRunV1`] carrying the
/// dense catalog `unit_id` for O(1) execution telemetry updates.
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DynamicMappedFastRunV1 {
    pub unit_id: u32,
    pub entry: ExecutionKey,
    pub identity: DynamicMappedUnitIdentityV1,
    pub instructions: [InstructionWordIdentity; 2],
    pub instruction_len: u8,
    pub newly_admitted: bool,
    pub run: BlockRun,
}

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
impl DynamicMappedFastRunV1 {
    #[inline]
    pub fn instruction_slice(&self) -> &[InstructionWordIdentity] {
        &self.instructions[..usize::from(self.instruction_len)]
    }

    pub fn into_dynamic_mapped_run(self) -> DynamicMappedRunV1 {
        DynamicMappedRunV1 {
            entry: self.entry,
            identity: self.identity,
            instructions: self.instruction_slice().to_vec(),
            newly_admitted: self.newly_admitted,
            run: self.run,
        }
    }
}

/// Zero-allocation fast-path result of executing one decoded dynamic basic
/// block stored in [`SlabDynamicUnitStore`].
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DynamicMappedBlockRunV1 {
    pub unit_index: Option<UnitIndex>,
    pub block_key: BlockKey64,
    pub entry: ExecutionKey,
    pub identity: DynamicMappedUnitIdentityV1,
    pub instructions: [InstructionWordIdentity; MAX_DYNAMIC_BLOCK_INSTRUCTIONS],
    pub instruction_len: u8,
    pub disposition: AdmissionDisposition,
    pub run: BlockRun,
}

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
impl DynamicMappedBlockRunV1 {
    #[inline]
    pub fn instruction_slice(&self) -> &[InstructionWordIdentity] {
        &self.instructions[..usize::from(self.instruction_len)]
    }
}

/// The current block's evidence borrows the catalog until the next activation.
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
#[derive(Debug)]
pub struct DynamicMappedBlockViewV1<'a> {
    pub unit_index: Option<UnitIndex>,
    pub entry: ExecutionKey,
    pub identity: DynamicMappedUnitIdentityV1,
    pub run: BlockRun,
    block_key: BlockKey64,
    disposition: AdmissionDisposition,
    first_pa: PhysicalWordAddr,
    instrs: &'a [DecodedDynamicInstr],
}

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
impl DynamicMappedBlockViewV1<'_> {
    #[inline]
    pub const fn first_pa(&self) -> PhysicalWordAddr {
        self.first_pa
    }

    #[inline]
    pub const fn disposition(&self) -> AdmissionDisposition {
        self.disposition
    }

    #[inline]
    pub fn last_pa(&self) -> Option<PhysicalWordAddr> {
        self.instrs.last().map(|item| item.pa)
    }

    #[inline]
    pub fn instruction_physical_addrs(
        &self,
    ) -> impl ExactSizeIterator<Item = PhysicalWordAddr> + Clone + '_ {
        self.instrs.iter().map(|item| item.pa)
    }

    pub fn instruction_identities(
        &self,
    ) -> impl ExactSizeIterator<Item = InstructionWordIdentity> + Clone + '_ {
        self.instrs
            .iter()
            .map(|item| InstructionWordIdentity::new(self.entry.bank, item.pa.get()))
    }

    fn into_owned(self) -> DynamicMappedBlockRunV1 {
        let padding = InstructionWordIdentity::new(self.entry.bank, self.first_pa.get());
        let mut instructions = [padding; MAX_DYNAMIC_BLOCK_INSTRUCTIONS];
        for (dst, word) in instructions.iter_mut().zip(self.instruction_identities()) {
            *dst = word;
        }
        DynamicMappedBlockRunV1 {
            unit_index: self.unit_index,
            block_key: self.block_key,
            entry: self.entry,
            identity: self.identity,
            instructions,
            instruction_len: self.instrs.len() as u8,
            disposition: self.disposition,
            run: self.run,
        }
    }
}

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DynamicMappedErrorV1 {
    #[error("dynamic mapped execution has zero semantic identity")]
    ZeroSemanticsIdentity,
    #[error("{fault} after {attempted_instructions} attempted instruction fetch(es)")]
    Fetch {
        fault: CpuFault,
        attempted_instructions: u32,
    },
    #[error(
        "dynamic mapped identity collides at {bank} (reserved_static={reserved_by_static_program})"
    )]
    BankCollision {
        bank: BankId,
        identity: DynamicMappedUnitIdentityV1,
        registered_identity: Option<DynamicMappedUnitIdentityV1>,
        reserved_by_static_program: bool,
    },
}

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
const DYNAMIC_UNIT_L1_SLOTS: usize = 8_192;

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct RawDynamicUnitKey {
    pa0: u32,
    word0: u32,
    delay: Option<(u32, u32)>,
}

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
#[derive(Clone, Copy)]
struct AdmittedDynamicUnit {
    pa0: u32,
    word0: u32,
    delay: Option<(u32, u32)>,
    identity: DynamicMappedUnitIdentityV1,
    bank: BankId,
    instr0: Instruction,
    delay_instr: Option<Instruction>,
    word_identities: [InstructionWordIdentity; 2],
    len: u8,
}

/// Execution-local catalog for exact live instruction units.
///
/// Every activation snapshots the next complete unit again from live RDRAM.
/// Consequently a committed write cannot leave a stale later instruction
/// resident: straight instructions end the unit, while a control instruction
/// and its already-fetched delay slot are architecturally indivisible. The
/// catalog caches pre-decoded units and their content-bound identities keyed on
/// live `(pa, word)` tuples so repeated executions and A→B→A reuse verify live
/// words without re-running SHA-256 or MIPS decoding.
///
/// The catalog is a cache: admitting a unit when it is full first evicts every
/// unit. Guest results do not depend on it, because bank, identity, decoding
/// and stalls are all functions of the live words and are derived again on
/// re-admission. Eviction depends only on the sequence of activations, so a
/// repeated run evicts at the same points.
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
struct VerifiedCodePage {
    verified_stamp: Option<crate::CodePageStamp>,
    pending_stamp: Option<crate::CodePageStamp>,
    content_gen: u64,
    snapshot: Option<Box<[u8; 4096]>>,
}

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
impl VerifiedCodePage {
    const fn new() -> Self {
        Self {
            verified_stamp: None,
            pending_stamp: None,
            content_gen: 0,
            snapshot: None,
        }
    }

    fn invalidate(&mut self) {
        self.verified_stamp = None;
        self.pending_stamp = None;
        self.content_gen = self.content_gen.wrapping_add(1);
    }
}

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
struct VerifiedCodePages {
    pages: Vec<VerifiedCodePage>,
}

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
impl VerifiedCodePages {
    fn new() -> Self {
        const PAGES: usize = crate::RDRAM_LEN / 4096;
        let mut pages = Vec::with_capacity(PAGES);
        pages.resize_with(PAGES, VerifiedCodePage::new);
        Self { pages }
    }

    fn clear(&mut self) {
        for page in &mut self.pages {
            page.invalidate();
        }
    }

    #[inline]
    fn get_mut(&mut self, pa: u32) -> Option<&mut VerifiedCodePage> {
        self.pages.get_mut((pa as usize) >> 12)
    }

    #[inline]
    fn content_gen_at(&self, pa: u32, stamp: Option<crate::CodePageStamp>) -> u64 {
        let Some(stamp) = stamp else {
            return 0;
        };
        self.pages
            .get((pa as usize) >> 12)
            .filter(|page| page.verified_stamp == Some(stamp))
            .map_or(0, |page| page.content_gen)
    }
}

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
#[inline]
fn direct_block_words_match(
    mem: &Rdram<'_>,
    pa: u32,
    instrs: &[DecodedDynamicInstr],
    end: BlockEnd,
) -> bool {
    let bytes = 4 * instrs.len() as u32;
    let start = pa as usize;
    let Some(slice) = mem.as_slice().get(start..start + bytes as usize) else {
        return false;
    };
    for (chunk, item) in slice.chunks_exact(4).zip(instrs) {
        debug_assert_eq!(item.pa.get(), pa + (chunk.as_ptr() as usize - slice.as_ptr() as usize) as u32);
        if u32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) != item.word {
            return false;
        }
    }
    !matches!(end, BlockEnd::ExcludedPair(word) if mem.try_load_physical_w(pa + bytes) != Some(word))
}

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
pub struct DynamicMappedUnitCatalogV1 {
    semantics_identity: [u8; 32],
    identities_by_bank: BTreeMap<BankId, DynamicMappedUnitIdentityV1>,
    units: Vec<AdmittedDynamicUnit>,
    l1_by_pa0: Box<[u32; DYNAMIC_UNIT_L1_SLOTS]>,
    l2_by_key: HashMap<RawDynamicUnitKey, u32>,
    block_store: SlabDynamicUnitStore,
    verified_pages: VerifiedCodePages,
    capacity: NonZeroUsize,
    evictions: u64,
}

/// Prevent a self-modifying workload from growing host memory without bound.
/// Rewritten code is not the only source of growth: every address a slice
/// resumes at inside a block admits that block's suffix as a unit of its own.
///
/// Gated with the `impl` below that is its only consumer: ungated, a default
/// build compiles a constant with no user and warns.
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
const DYNAMIC_MAPPED_UNIT_CATALOG_CAPACITY: usize = 131_072;

/// Result of running a chain of proven direct dynamic blocks in one tight
/// inner loop on the block clock.
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
#[derive(Clone, Copy, Debug)]
pub struct DirectChainOutcome {
    pub instructions: u32,
    pub blocks: u32,
    pub exit: BlockExit,
    pub deferred_writes: bool,
    pub external_writer_changed: bool,
    pub needs_reconcile: bool,
}

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
impl DynamicMappedUnitCatalogV1 {
    /// Construct a catalog bound to the exact mapped-execution implementation
    /// linked into this process.
    pub fn new_linked() -> Self {
        let receipt = crate::dynamic_mapped_execution_build_receipt_v1();
        assert!(
            receipt.available(),
            "dynamic mapped execution capability is not linked"
        );
        Self::new(receipt.source_sha256())
            .expect("implementation-issued dynamic semantics identity is nonzero")
    }

    pub fn new(semantics_identity: [u8; 32]) -> Result<Self, DynamicMappedErrorV1> {
        Self::new_with_capacity(
            semantics_identity,
            NonZeroUsize::new(DYNAMIC_MAPPED_UNIT_CATALOG_CAPACITY)
                .expect("dynamic catalog capacity is nonzero"),
        )
    }

    pub fn new_with_capacity(
        semantics_identity: [u8; 32],
        capacity: NonZeroUsize,
    ) -> Result<Self, DynamicMappedErrorV1> {
        if semantics_identity == [0; 32] {
            return Err(DynamicMappedErrorV1::ZeroSemanticsIdentity);
        }
        Ok(Self {
            semantics_identity,
            identities_by_bank: BTreeMap::new(),
            units: Vec::new(),
            l1_by_pa0: vec![u32::MAX; DYNAMIC_UNIT_L1_SLOTS]
                .into_boxed_slice()
                .try_into()
                .expect("dynamic unit L1 slot table length"),
            l2_by_key: HashMap::new(),
            block_store: SlabDynamicUnitStore::new(capacity),
            verified_pages: VerifiedCodePages::new(),
            capacity,
            evictions: 0,
        })
    }

    /// Snapshot and execute one exact live unit after the caller has reached a
    /// quiescent outer dispatch boundary. `reserved_by_static_program` must
    /// report every bank owned by the immutable static/precompiled install.
    pub fn activate_and_run(
        &mut self,
        attempted_entry: ExecutionKey,
        budget: InstructionBudget,
        ctx: &mut RecompContext,
        mem: &mut Rdram<'_>,
        reserved_by_static_program: impl FnMut(BankId) -> bool,
    ) -> Result<DynamicMappedRunV1, DynamicMappedErrorV1> {
        self.activate_and_run_fast(
            attempted_entry,
            budget,
            ctx,
            mem,
            reserved_by_static_program,
        )
        .map(DynamicMappedFastRunV1::into_dynamic_mapped_run)
    }

    /// [`Self::activate_and_run`] returning a stack-only [`DynamicMappedFastRunV1`]
    /// with the unit's dense catalog id and zero per-turn heap allocation. The
    /// id is reused after an eviction.
    pub fn activate_and_run_fast(
        &mut self,
        attempted_entry: ExecutionKey,
        budget: InstructionBudget,
        ctx: &mut RecompContext,
        mem: &mut Rdram<'_>,
        reserved_by_static_program: impl FnMut(BankId) -> bool,
    ) -> Result<DynamicMappedFastRunV1, DynamicMappedErrorV1> {
        let mut no_mmio = NoMmio;
        let mut port = MemoryPort::mmio_only(&mut no_mmio);
        self.activate_and_run_fast_with_memory_port(
            attempted_entry,
            budget,
            ctx,
            mem,
            &mut port,
            reserved_by_static_program,
        )
    }

    /// [`Self::activate_and_run`] with distinct MMIO and cartridge-memory
    /// authorities installed for the exact interpreted instruction unit.
    pub fn activate_and_run_with_memory_port(
        &mut self,
        attempted_entry: ExecutionKey,
        budget: InstructionBudget,
        ctx: &mut RecompContext,
        mem: &mut Rdram<'_>,
        port: &mut MemoryPort<'_>,
        reserved_by_static_program: impl FnMut(BankId) -> bool,
    ) -> Result<DynamicMappedRunV1, DynamicMappedErrorV1> {
        self.activate_and_run_fast_with_memory_port(
            attempted_entry,
            budget,
            ctx,
            mem,
            port,
            reserved_by_static_program,
        )
        .map(DynamicMappedFastRunV1::into_dynamic_mapped_run)
    }

    /// Zero-allocation fast-path equivalent of
    /// [`Self::activate_and_run_with_memory_port`].
    pub fn activate_and_run_fast_with_memory_port(
        &mut self,
        attempted_entry: ExecutionKey,
        budget: InstructionBudget,
        ctx: &mut RecompContext,
        mem: &mut Rdram<'_>,
        port: &mut MemoryPort<'_>,
        mut reserved_by_static_program: impl FnMut(BankId) -> bool,
    ) -> Result<DynamicMappedFastRunV1, DynamicMappedErrorV1> {
        let primary = snapshot_live_instruction(
            ctx,
            mem,
            attempted_entry.bank,
            InstructionFetchSite::primary(attempted_entry.pc),
        )?;
        let (unit_id, newly_admitted) = match self.resolve_or_admit(
            primary,
            attempted_entry,
            ctx,
            mem,
            &mut reserved_by_static_program,
        ) {
            Ok(unit) => unit,
            Err(DynamicMappedErrorV1::Fetch {
                fault,
                attempted_instructions: 2,
            }) if budget.can_fit(0, InstructionBudget::CONTROL_TRANSFER_INSTRUCTIONS) => {
                let exit = run_branch_with_missing_slot(attempted_entry, primary.word, fault, ctx)?;
                // L1 does not get this unit, because a hit there would take the
                // branch for an instruction without a slot.
                let (unit_id, newly_admitted) = self.admit_unit(
                    primary,
                    decode(primary.word),
                    None,
                    &mut reserved_by_static_program,
                )?;
                let admitted = self.units[unit_id as usize];
                return Ok(DynamicMappedFastRunV1 {
                    unit_id,
                    entry: ExecutionKey::new(admitted.bank, attempted_entry.pc),
                    identity: admitted.identity,
                    instructions: admitted.word_identities,
                    instruction_len: admitted.len,
                    newly_admitted,
                    run: BlockRun::new(exit, 2),
                });
            }
            Err(error) => return Err(error),
        };

        let admitted = self.units[unit_id as usize];
        let entry = ExecutionKey::new(admitted.bank, attempted_entry.pc);
        ctx.provenance = Default::default();
        crate::run_evidence::observe(|state| state.counts.dynamic_mapped_entries += 1);
        let delay_pair = admitted
            .delay
            .zip(admitted.delay_instr)
            .map(|((_, delay_word), delay_instr)| (delay_word, delay_instr));
        let run = run_predecoded_instruction_unit_with_memory_port(
            admitted.bank,
            attempted_entry.pc,
            admitted.word0,
            admitted.instr0,
            delay_pair,
            budget,
            ctx,
            mem,
            port,
        )
        .unwrap_or_else(|unsupported| {
            BlockRun::new(BlockExit::Fault(unsupported.into_cpu_fault()), 0)
        });
        Ok(DynamicMappedFastRunV1 {
            unit_id,
            entry,
            identity: admitted.identity,
            instructions: admitted.word_identities,
            instruction_len: admitted.len,
            newly_admitted,
            run,
        })
    }

    /// Snapshot (or reuse from flat slab [`SlabDynamicUnitStore`]) and execute
    /// one decoded basic block (up to [`MAX_DYNAMIC_BLOCK_INSTRUCTIONS`]
    /// straight-line instructions plus an optional branch+delay-slot pair) with
    /// zero heap allocation and full live-word SMC verification.
    pub fn activate_and_run_basic_block_fast(
        &mut self,
        attempted_entry: ExecutionKey,
        budget: InstructionBudget,
        ctx: &mut RecompContext,
        mem: &mut Rdram<'_>,
        stop_before_pc: impl FnMut(GuestVAddr) -> bool,
        reserved_by_static_program: impl FnMut(BankId) -> bool,
    ) -> Result<DynamicMappedBlockRunV1, DynamicMappedErrorV1> {
        self.activate_and_run_basic_block_view(
            attempted_entry,
            budget,
            ctx,
            mem,
            stop_before_pc,
            reserved_by_static_program,
        )
        .map(DynamicMappedBlockViewV1::into_owned)
    }

    /// Execute a block and read its admitted physical words directly from the slab.
    pub fn activate_and_run_basic_block_view(
        &mut self,
        attempted_entry: ExecutionKey,
        budget: InstructionBudget,
        ctx: &mut RecompContext,
        mem: &mut Rdram<'_>,
        stop_before_pc: impl FnMut(GuestVAddr) -> bool,
        reserved_by_static_program: impl FnMut(BankId) -> bool,
    ) -> Result<DynamicMappedBlockViewV1<'_>, DynamicMappedErrorV1> {
        let mut no_mmio = NoMmio;
        let mut port = MemoryPort::mmio_only(&mut no_mmio);
        self.activate_and_run_basic_block_view_with_memory_port(
            attempted_entry,
            budget,
            ctx,
            mem,
            &mut port,
            None,
            None,
            stop_before_pc,
            reserved_by_static_program,
        )
    }

    /// [`Self::activate_and_run_basic_block_view`] for a caller that can name
    /// the static catalog's state. A block already verified at `revision`, with
    /// its code page unwritten since, runs without repeating the per-instruction
    /// checks; debug builds repeat them and assert the same answer.
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub fn activate_and_run_basic_block_view_at_revision(
        &mut self,
        attempted_entry: ExecutionKey,
        budget: InstructionBudget,
        ctx: &mut RecompContext,
        mem: &mut Rdram<'_>,
        revision: StaticCatalogRevision,
        stop_before_pc: impl FnMut(GuestVAddr) -> bool,
        mut reserved_by_static_program: impl FnMut(BankId) -> bool,
    ) -> Result<DynamicMappedBlockViewV1<'_>, DynamicMappedErrorV1> {
        let mut no_mmio = NoMmio;
        let mut port = MemoryPort::backing(&mut no_mmio);
        if !cfg!(debug_assertions) {
            if let Some(index) = self.proven_direct_block(
                attempted_entry,
                revision,
                ctx,
                mem,
                &mut reserved_by_static_program,
            ) {
                histogram(|h| h.direct += 1);
                return self.run_admitted_block(
                    attempted_entry, budget, ctx, mem, &mut port, None, index,
                    AdmissionDisposition::Reused,
                );
            }
        }
        self.activate_and_run_basic_block_view_with_memory_port(
            attempted_entry,
            budget,
            ctx,
            mem,
            &mut port,
            Some(revision),
            None,
            stop_before_pc,
            reserved_by_static_program,
        )
    }

    /// Execute a chain of already-admitted, proven-direct KSEG0/KSEG1 dynamic
    /// blocks on the block clock without returning through the outer ABI loop
    /// between blocks. Returns `None` when the entry block is not proven direct
    /// (caller runs the general admission path); otherwise returns all work
    /// retired and the exact exit boundary where the chain stopped.
    #[allow(clippy::too_many_arguments)]
    pub fn run_proven_direct_chain(
        &mut self,
        initial_entry: ExecutionKey,
        initial_source_is_dynamic: bool,
        budget: InstructionBudget,
        base_retired: u32,
        static_pc_bounds: Option<(u32, u32)>,
        has_active_hosts: bool,
        revision: StaticCatalogRevision,
        ctx: &mut RecompContext,
        mem: &mut Rdram<'_>,
        reserved_by_static_program: impl FnMut(BankId) -> bool,
        can_continue_writes: impl FnMut() -> bool,
    ) -> Option<DirectChainOutcome> {
        if cfg!(debug_assertions) || crate::cpi::issue_timing() {
            return None;
        }
        self.run_proven_direct_chain_inner(
            initial_entry,
            initial_source_is_dynamic,
            budget,
            base_retired,
            static_pc_bounds,
            has_active_hosts,
            revision,
            ctx,
            mem,
            reserved_by_static_program,
            can_continue_writes,
        )
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn run_proven_direct_chain_inner(
        &mut self,
        initial_entry: ExecutionKey,
        initial_source_is_dynamic: bool,
        budget: InstructionBudget,
        base_retired: u32,
        static_pc_bounds: Option<(u32, u32)>,
        has_active_hosts: bool,
        revision: StaticCatalogRevision,
        ctx: &mut RecompContext,
        mem: &mut Rdram<'_>,
        mut reserved_by_static_program: impl FnMut(BankId) -> bool,
        mut can_continue_writes: impl FnMut() -> bool,
    ) -> Option<DirectChainOutcome> {
        let stall_at_entry = crate::mmio_stall_cycles();
        let mut entry = initial_entry;
        let mut source_is_dynamic = initial_source_is_dynamic;
        let mut retired_total: u32 = 0;
        let mut blocks: u32 = 0;
        let mut entries: u64 = 0;
        let mut deferred_writes = false;
        let mut external_writer_changed = false;
        let mut needs_reconcile = false;
        let mut no_mmio = NoMmio;
        let mut port = MemoryPort::backing(&mut no_mmio);

        let final_exit = crate::with_mmio_turn(base_retired, || {
            crate::runtime::with_execution(|execution| {
                let mut recent_blocks: [Option<(ExecutionKey, u32, UnitIndex)>; 4] = [None; 4];
                loop {
                    let remaining = budget
                        .get()
                        .saturating_sub(retired_total)
                        .saturating_sub(
                            execution.stall_cycles.get().saturating_sub(stall_at_entry),
                        );
                    if remaining < InstructionBudget::MIN
                        || (retired_total > 0 && execution.take_interrupt_window_boundary())
                    {
                        break Some(BlockExit::Checkpoint(entry));
                    }
                    let cache_slot = ((entry.pc.get() >> 2) as usize) & 3;
                    let index = if let Some((prev_entry, prev_status, prev_index)) =
                        recent_blocks[cache_slot]
                    {
                        if source_is_dynamic
                            && entry == prev_entry
                            && ctx.cop0_status == prev_status
                        {
                            prev_index
                        } else {
                            let Some(idx) = self.proven_direct_block_with_source_exec(
                                execution,
                                entry,
                                source_is_dynamic,
                                revision,
                                ctx,
                                mem,
                                &mut reserved_by_static_program,
                            ) else {
                                if entries == 0 {
                                    break None;
                                }
                                break Some(BlockExit::ResolveTransfer {
                                    source_bank: entry.bank,
                                    target_pc: entry.pc,
                                });
                            };
                            idx
                        }
                    } else {
                        let Some(idx) = self.proven_direct_block_with_source_exec(
                            execution,
                            entry,
                            source_is_dynamic,
                            revision,
                            ctx,
                            mem,
                            &mut reserved_by_static_program,
                        ) else {
                            if entries == 0 {
                                break None;
                            }
                            break Some(BlockExit::ResolveTransfer {
                                source_bank: entry.bank,
                                target_pc: entry.pc,
                            });
                        };
                        idx
                    };
                    let block = self
                        .block_store
                        .get_exec(index)
                        .expect("proven basic block index is valid");
                    let turn_budget = InstructionBudget::new(remaining)
                        .expect("remaining direct chain budget was checked");
                    if retired_total != 0 {
                        execution.set_retired((base_retired + retired_total, 0));
                    }
                    // Clear full `ctx.provenance` only after the first block is
                    // proven (so an unproven `None` return preserves caller
                    // run-evidence attribution); on subsequent chain turns only
                    // `indirect` can have been populated by `Jr`/`Jalr`.
                    if entries == 0 {
                        ctx.provenance = Default::default();
                    } else {
                        ctx.provenance.indirect = None;
                    }
                    entries += 1;
                    let status_before = ctx.cop0_status;
                    let write_before = execution.guest_write_epoch();
                    let ext_before = execution.external_rdram_writer_epoch();
                    let mut clock = crate::semantic::IssuePrefix {
                        static_stalls: block.static_stalls,
                        extra: 0,
                        span: false,
                    };
                    let step = crate::semantic::run_predecoded_basic_block_with_execution::<false>(
                        execution,
                        &block,
                        entry.pc,
                        &mut clock,
                        turn_budget,
                        ctx,
                        mem,
                        &mut port,
                    );
                    let (step_instructions, fast_next_pc, slow_exit) = match step {
                        crate::semantic::DirectChainStep::ResolveTransfer {
                            target_pc,
                            retired,
                        } => (retired, Some(target_pc), None),
                        crate::semantic::DirectChainStep::ResolveCall {
                            target_pc,
                            fallthrough,
                            retired,
                        } => {
                            if !has_active_hosts {
                                (retired, Some(target_pc), None)
                            } else {
                                (
                                    retired,
                                    None,
                                    Some(BlockExit::ResolveCall {
                                        source_bank: block.bank,
                                        target_pc: GuestPc::new(target_pc),
                                        resume: ExecutionKey::new(
                                            block.bank,
                                            GuestPc::new(fallthrough),
                                        ),
                                    }),
                                )
                            }
                        }
                        crate::semantic::DirectChainStep::Other(run) => {
                            (run.instructions, None, Some(run.exit))
                        }
                        crate::semantic::DirectChainStep::Unsupported(unsupported) => {
                            (0, None, Some(BlockExit::Fault(unsupported.into_cpu_fault())))
                        }
                    };
                    if HISTOGRAM {
                        histogram(|h| {
                            h.direct += 1;
                            h.turns += 1;
                            h.charged += u64::from(step_instructions);
                            h.kernel_segment += u64::from(
                                ctx.in_kernel_mode()
                                    && (0x8000_0000..0xc000_0000).contains(&entry.pc.get()),
                            );
                            if let Some(target_pc) = fast_next_pc {
                                h.self_transfer += u64::from(target_pc == entry.pc.get());
                                h.transfer += 1;
                            } else if let Some(ref exit) = slow_exit {
                                h.self_transfer += u64::from(matches!(exit,
                                    BlockExit::ResolveTransfer { target_pc, .. } if *target_pc == entry.pc));
                                match exit {
                                    BlockExit::ResolveTransfer { .. } | BlockExit::Transfer(_) => {
                                        h.transfer += 1
                                    }
                                    BlockExit::ResolveCall { .. } => h.call += 1,
                                    _ => h.other += 1,
                                }
                            }
                            if h.turns.is_multiple_of(250_000) {
                                eprintln!("[dynamic] {h:?}");
                            }
                        });
                    }
                    if let Some(last) = step_instructions.checked_sub(1) {
                        let last = (last as usize).min(block.instrs.len() - 1);
                        let words = std::num::NonZeroU32::new(last as u32 + 1)
                            .expect("nonempty direct block fetch");
                        crate::cpi::charge_direct_block_exit_with(
                            execution,
                            entry.pc.get(),
                            block.icache_lines,
                            block.lines_spanned,
                            words,
                            block.static_stalls[last],
                        );
                    }
                    if step_instructions == 0 {
                        if let Some(exit) = slow_exit {
                            if matches!(exit, BlockExit::Checkpoint(_))
                                && !turn_budget
                                    .can_fit(0, InstructionBudget::CONTROL_TRANSFER_INSTRUCTIONS)
                            {
                                if retired_total > 0 {
                                    break Some(BlockExit::Checkpoint(entry));
                                }
                                break Some(exit);
                            }
                            break Some(exit);
                        }
                    }
                    retired_total += step_instructions;
                    blocks += 1;
                    ctx.settle_count_write_turn();

                    let ext_now = execution.external_rdram_writer_epoch();
                    let wrote = execution.guest_write_epoch() != write_before;
                    if wrote {
                        deferred_writes = true;
                        recent_blocks = [None; 4];
                    } else if ext_now != ext_before {
                        recent_blocks = [None; 4];
                    } else if source_is_dynamic {
                        recent_blocks[cache_slot] = Some((entry, status_before, index));
                    }
                    if ext_now != ext_before {
                        external_writer_changed = true;
                        needs_reconcile = true;
                        break Some(slow_exit.unwrap_or_else(|| BlockExit::ResolveTransfer {
                            source_bank: block.bank,
                            target_pc: GuestPc::new(fast_next_pc.expect("fast next pc")),
                        }));
                    }
                    if wrote && !can_continue_writes() {
                        needs_reconcile = true;
                        break Some(slow_exit.unwrap_or_else(|| BlockExit::ResolveTransfer {
                            source_bank: block.bank,
                            target_pc: GuestPc::new(fast_next_pc.expect("fast next pc")),
                        }));
                    }
                    let Some(pc_raw) = fast_next_pc else {
                        break Some(slow_exit.expect("slow exit present when fast_next_pc is None"));
                    };
                    if step_instructions == 0
                        || !ctx.in_kernel_mode()
                        || !(0x8000_0000..0xc000_0000).contains(&pc_raw)
                        || (pc_raw & 3) != 0
                        || static_pc_bounds.is_some_and(|(lo, hi)| pc_raw >= lo && pc_raw < hi)
                    {
                        break Some(BlockExit::ResolveTransfer {
                            source_bank: block.bank,
                            target_pc: GuestPc::new(pc_raw),
                        });
                    }
                    entry = ExecutionKey::new(block.bank, GuestPc::new(pc_raw));
                    source_is_dynamic = true;
                }
            })
        });

        let exit = final_exit?;
        crate::run_evidence::observe(|state| state.counts.dynamic_mapped_entries += entries);
        Some(DirectChainOutcome {
            instructions: retired_total,
            blocks,
            exit,
            deferred_writes,
            external_writer_changed,
            needs_reconcile,
        })
    }

    /// A direct fetch has no TLB side effects. Reuse its admission only when
    /// the stamp covers every fetched word and the end needs no new fetch.
    #[inline]
    fn proven_direct_block(
        &mut self,
        entry: ExecutionKey,
        revision: StaticCatalogRevision,
        ctx: &RecompContext,
        mem: &Rdram<'_>,
        reserved_by_static_program: &mut impl FnMut(BankId) -> bool,
    ) -> Option<UnitIndex> {
        self.proven_direct_block_with_source(
            entry,
            false,
            revision,
            ctx,
            mem,
            reserved_by_static_program,
        )
    }

    #[inline]
    fn proven_direct_block_with_source(
        &mut self,
        entry: ExecutionKey,
        source_is_dynamic: bool,
        revision: StaticCatalogRevision,
        ctx: &RecompContext,
        mem: &Rdram<'_>,
        reserved_by_static_program: &mut impl FnMut(BankId) -> bool,
    ) -> Option<UnitIndex> {
        crate::runtime::with_execution(|execution| {
            self.proven_direct_block_with_source_exec(
                execution,
                entry,
                source_is_dynamic,
                revision,
                ctx,
                mem,
                reserved_by_static_program,
            )
        })
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn proven_direct_block_with_source_exec(
        &mut self,
        execution: &crate::runtime::ExecutionState,
        entry: ExecutionKey,
        source_is_dynamic: bool,
        revision: StaticCatalogRevision,
        ctx: &RecompContext,
        mem: &Rdram<'_>,
        reserved_by_static_program: &mut impl FnMut(BankId) -> bool,
    ) -> Option<UnitIndex> {
        // Both address widths route sign-extended kernel KSEG0/1 directly
        // (RecompContext::classify_data_address). A wide PC never enters here.
        if !ctx.in_kernel_mode() || !(0x8000_0000..0xc000_0000).contains(&entry.pc.get()) {
            return None;
        }
        let pa = PhysicalWordAddr::try_new(entry.pc.get() & 0x1fff_ffff)?;
        let index = self.block_store.lookup_l1(pa)?;
        let (proof, end) = self.block_store.validation(index);
        let static_source_bank = if source_is_dynamic {
            None
        } else {
            reserved_by_static_program(entry.bank).then_some(entry.bank)
        };
        if proof.admission
            != Some(StaticAdmission {
                pc: entry.pc,
                static_source_bank,
                revision,
            })
            || proof.reverse_endian
            || matches!(end, BlockEnd::MissingInstruction | BlockEnd::MissingDelay(_))
        {
            return None;
        }
        let (first_pa, bytes) = self.block_store.block_span_header(index)?;
        let page_off = pa.get() & 0xfff;
        if first_pa != pa || page_off + bytes > 4096 {
            return None;
        }
        let stamp = mem.code_page_stamp_with(execution, pa.get())?;
        let previous = proof.words?;
        if previous == stamp {
            return Some(index);
        }
        // Fast path: if this 4 KiB page was already byte-verified at `stamp`
        // and its content generation matches this block's proof, no word on
        // the page changed since this block was proven. Only a cross-page
        // ExcludedPair (at page_off + bytes == 4096) lies on the next page.
        let excluded_same_page = !matches!(end, BlockEnd::ExcludedPair(_)) || page_off + bytes < 4096;
        if let Some(page) = self.verified_pages.get_mut(pa.get()) {
            if page.verified_stamp == Some(stamp) {
                if proof.page_content_gen != 0 && proof.page_content_gen == page.content_gen {
                    if excluded_same_page
                        || matches!(
                            end,
                            BlockEnd::ExcludedPair(word)
                                if mem.try_load_physical_w(pa.get() + bytes) == Some(word)
                        )
                    {
                        return Some(index);
                    }
                    return None;
                }
                let block = self.block_store.get(index)?;
                if !direct_block_words_match(mem, pa.get(), block.instrs, end) {
                    return None;
                }
                let content_gen = page.content_gen;
                histogram(|h| {
                    h.refreshed += 1;
                    stamp.record_changes(previous, h);
                });
                self.block_store.set_validation(
                    index,
                    BlockValidation {
                        words: Some(stamp),
                        page_content_gen: content_gen,
                        ..proof
                    },
                    end,
                );
                return Some(index);
            }
            // Adaptive 2-hit promotion: on the 2nd refresh on this 4 KiB page
            // at the same stamp, snapshot/compare the whole 4 KiB page once so
            // all remaining blocks on the page hit O(1) without reading RDRAM.
            let page_start = (pa.get() & !0xfff) as usize;
            let page_end = page_start + 4096;
            if page.pending_stamp == Some(stamp) && page_end <= mem.as_slice().len() {
                let live_page = &mem.as_slice()[page_start..page_end];
                let unchanged = match page.snapshot.as_mut() {
                    Some(snapshot) if snapshot.as_slice() == live_page => true,
                    Some(snapshot) => {
                        snapshot.copy_from_slice(live_page);
                        page.content_gen = page.content_gen.wrapping_add(1);
                        if page.content_gen == 0 {
                            page.content_gen = 1;
                        }
                        false
                    }
                    None => {
                        let mut buf = Box::new([0u8; 4096]);
                        buf.copy_from_slice(live_page);
                        page.snapshot = Some(buf);
                        page.content_gen = page.content_gen.wrapping_add(1);
                        if page.content_gen == 0 {
                            page.content_gen = 1;
                        }
                        false
                    }
                };
                page.verified_stamp = Some(stamp);
                let content_gen = page.content_gen;
                if unchanged
                    && proof.page_content_gen != 0
                    && proof.page_content_gen == content_gen
                {
                    if excluded_same_page
                        || matches!(
                            end,
                            BlockEnd::ExcludedPair(word)
                                if mem.try_load_physical_w(pa.get() + bytes) == Some(word)
                        )
                    {
                        return Some(index);
                    }
                    return None;
                }
                let block = self.block_store.get(index)?;
                if !direct_block_words_match(mem, pa.get(), block.instrs, end) {
                    return None;
                }
                histogram(|h| {
                    h.refreshed += 1;
                    stamp.record_changes(previous, h);
                });
                self.block_store.set_validation(
                    index,
                    BlockValidation {
                        words: Some(stamp),
                        page_content_gen: content_gen,
                        ..proof
                    },
                    end,
                );
                return Some(index);
            }
            page.pending_stamp = Some(stamp);
        }
        // First refresh at this stamp (or small test buffer < 4 KiB): check
        // only this block's contiguous words directly against RDRAM.
        let block = self.block_store.get(index)?;
        if !direct_block_words_match(mem, pa.get(), block.instrs, end) {
            return None;
        }
        histogram(|h| {
            h.refreshed += 1;
            stamp.record_changes(previous, h);
        });
        self.block_store.set_validation(
            index,
            BlockValidation {
                words: Some(stamp),
                ..proof
            },
            end,
        );
        Some(index)
    }

    /// The plain words of one block that end within `room` cycles, for the issue
    /// clock. It stops before any other word, also before
    /// one that would raise, and leaves the exact state that word needs: no
    /// instruction runs if that is the first one.
    #[allow(clippy::too_many_arguments)]
    pub fn activate_and_run_span_view_at_revision(
        &mut self,
        attempted_entry: ExecutionKey,
        budget: InstructionBudget,
        room: u32,
        ctx: &mut RecompContext,
        mem: &mut Rdram<'_>,
        revision: StaticCatalogRevision,
        stop_before_pc: impl FnMut(GuestVAddr) -> bool,
        reserved_by_static_program: impl FnMut(BankId) -> bool,
    ) -> Result<DynamicMappedBlockViewV1<'_>, DynamicMappedErrorV1> {
        assert!(
            crate::cpi::issue_timing(),
            "spans belong to the issue clock"
        );
        let mut no_mmio = NoMmio;
        let mut port = MemoryPort::mmio_only(&mut no_mmio);
        self.activate_and_run_basic_block_view_with_memory_port(
            attempted_entry,
            budget,
            ctx,
            mem,
            &mut port,
            Some(revision),
            Some(room),
            stop_before_pc,
            reserved_by_static_program,
        )
    }

    /// Basic-block fast path with an explicit [`MemoryPort`].
    #[allow(clippy::too_many_arguments)]
    pub fn activate_and_run_basic_block_fast_with_memory_port(
        &mut self,
        attempted_entry: ExecutionKey,
        budget: InstructionBudget,
        ctx: &mut RecompContext,
        mem: &mut Rdram<'_>,
        port: &mut MemoryPort<'_>,
        stop_before_pc: impl FnMut(GuestVAddr) -> bool,
        reserved_by_static_program: impl FnMut(BankId) -> bool,
    ) -> Result<DynamicMappedBlockRunV1, DynamicMappedErrorV1> {
        self.activate_and_run_basic_block_view_with_memory_port(
            attempted_entry,
            budget,
            ctx,
            mem,
            port,
            None,
            None,
            stop_before_pc,
            reserved_by_static_program,
        )
        .map(DynamicMappedBlockViewV1::into_owned)
    }

    #[allow(clippy::too_many_arguments)]
    fn activate_and_run_basic_block_view_with_memory_port(
        &mut self,
        attempted_entry: ExecutionKey,
        budget: InstructionBudget,
        ctx: &mut RecompContext,
        mem: &mut Rdram<'_>,
        port: &mut MemoryPort<'_>,
        revision: Option<StaticCatalogRevision>,
        span_room: Option<u32>,
        mut stop_before_pc: impl FnMut(GuestVAddr) -> bool,
        mut reserved_by_static_program: impl FnMut(BankId) -> bool,
    ) -> Result<DynamicMappedBlockViewV1<'_>, DynamicMappedErrorV1> {
        let entry_va = GuestVAddr::from_guest_pc(attempted_entry.pc);
        let primary = snapshot_live_instruction(
            ctx,
            mem,
            attempted_entry.bank,
            InstructionFetchSite::primary(attempted_entry.pc),
        )?;
        let pa0 = PhysicalWordAddr::try_new(primary.physical_address)
            .expect("translated primary instruction PA is word-aligned");

        let re_active = ctx.reverse_endian_active();
        let re_xor = ctx.re_xor(4) as u32;
        let words_stamp = mem.code_page_stamp(pa0.get());
        let static_source_bank = revision
            .is_some()
            .then(|| reserved_by_static_program(attempted_entry.bank).then_some(attempted_entry.bank))
            .flatten();
        let current = BlockValidation {
            admission: revision.map(|revision| StaticAdmission {
                pc: attempted_entry.pc,
                static_source_bank,
                revision,
            }),
            words: words_stamp,
            page_content_gen: if re_active {
                0
            } else {
                self.verified_pages.content_gen_at(pa0.get(), words_stamp)
            },
            reverse_endian: re_active,
        };

        // Fast L1 probe: verify same-page geometry, `stop_before_pc` boundaries,
        // live physical words, and (for cross-page delay slots at page offset
        // 0xffc) live TLB translation before reusing flat-slab decoded instructions.
        let mut l1_hit: Option<(UnitIndex, AdmissionDisposition)> = None;
        if let Some(cached_idx) = self.block_store.lookup_l1(pa0) {
            // A block's non-delay words and its same-page delay slot share
            // `pa0`'s page, so one page stamp covers every word checked below.
            let (proven, end) = self.block_store.validation(cached_idx);
            let admission_proven =
                current.admission.is_some() && proven.admission == current.admission;
            let words_proven = current.words.is_some()
                && proven.words == current.words
                && proven.reverse_endian == current.reverse_endian;
            histogram(|h| {
                if self
                    .block_store
                    .get(cached_idx)
                    .is_some_and(|b| b.instrs[0].pa == pa0)
                {
                    h.admission_changed += u64::from(!admission_proven);
                    if let (Some(old), Some(now)) = (proven.words, current.words) {
                        now.record_changes(old, h);
                    }
                    h.missing_fetch += u64::from(matches!(
                        end,
                        BlockEnd::MissingInstruction | BlockEnd::MissingDelay(_)
                    ));
                }
            });
            let candidate = self.block_store.get(cached_idx).and_then(|block| {
                if proven.reverse_endian != current.reverse_endian
                    || block.instrs[0].pa != pa0
                    || block.instrs[0].word != primary.word
                {
                    return None;
                }
                let non_delay_len = match block.terminator {
                    BlockTerminatorKind::StraightOnly => block.instrs.len(),
                    BlockTerminatorKind::BranchWithDelaySlot => block.instrs.len() - 1,
                };
                // Every non-delay instruction must remain on entry_va's 4 KiB page.
                if entry_va.page_offset() + ((non_delay_len as u32 - 1) * 4) >= 0x1000 {
                    return None;
                }
                // Check static-entry boundaries on every interior instruction.
                if !admission_proven || cfg!(debug_assertions) {
                    for k in 1..non_delay_len {
                        if stop_before_pc(entry_va.wrapping_add_bytes((k * 4) as u32)) {
                            assert!(
                                !admission_proven,
                                "static catalog changed under {attempted_entry} without a new revision"
                            );
                            return None;
                        }
                    }
                }
                let word_changed = |item: &DecodedDynamicInstr| {
                    let changed =
                        mem.try_load_physical_w(item.pa.get() ^ re_xor) != Some(item.word);
                    assert!(
                        !(changed && words_proven),
                        "RDRAM code word {:#010x} changed without a write epoch",
                        item.pa.get()
                    );
                    changed
                };
                let check_words = !words_proven || cfg!(debug_assertions);
                // Verify all non-delay physical words in the same page.
                if check_words && block.instrs[1..non_delay_len].iter().any(word_changed) {
                    return None;
                }
                // The excluded branch is on the entry page, but its missing
                // delay slot can be on another page with a new TLB mapping.
                let offset = non_delay_len as u32 * 4;
                let next = entry_va.wrapping_add_bytes(offset);
                match end {
                    BlockEnd::StaticEntry => {
                        if (!admission_proven || cfg!(debug_assertions)) && !stop_before_pc(next) {
                            assert!(!admission_proven, "static entry lost without a new revision");
                            return None;
                        }
                    }
                    BlockEnd::ExcludedPair(word) | BlockEnd::MissingDelay(word) => {
                        if check_words
                            && mem.try_load_physical_w((pa0.get() + offset) ^ re_xor) != Some(word)
                        {
                            assert!(!words_proven, "excluded branch changed without a write epoch");
                            return None;
                        }
                        if matches!(end, BlockEnd::MissingDelay(_))
                            && snapshot_live_instruction(
                                ctx,
                                mem,
                                attempted_entry.bank,
                                InstructionFetchSite::delay_slot(next.to_guest_pc()),
                            )
                            .is_ok()
                        {
                            return None;
                        }
                    }
                    BlockEnd::MissingInstruction => {
                        if snapshot_live_instruction(
                            ctx,
                            mem,
                            attempted_entry.bank,
                            InstructionFetchSite::primary(next.to_guest_pc()),
                        )
                        .is_ok()
                        {
                            return None;
                        }
                    }
                    BlockEnd::IncludedPair
                    | BlockEnd::Terminator
                    | BlockEnd::Page
                    | BlockEnd::Limit => {}
                }
                let needs_tlb_delay_check =
                    if block.terminator == BlockTerminatorKind::BranchWithDelaySlot {
                        let branch_va =
                            entry_va.wrapping_add_bytes(((non_delay_len - 1) * 4) as u32);
                        let delay_item = block.instrs[non_delay_len];
                        if branch_va.page_offset() == 0xffc {
                            Some((branch_va, delay_item.pa, delay_item.word))
                        } else {
                            if check_words && word_changed(&delay_item) {
                                return None;
                            }
                            None
                        }
                    } else {
                        None
                    };
                Some((
                    block.bank,
                    block.identity,
                    block.terminator,
                    block.instrs.len(),
                    needs_tlb_delay_check,
                ))
            });

            if let Some((bank, identity, _terminator, _len, maybe_tlb_delay)) = candidate {
                let delay_ok = if let Some((branch_va, expected_pa, expected_word)) =
                    maybe_tlb_delay
                {
                    histogram(|h| h.cross_page_slot += 1);
                    // Cross-page delay slot: re-translate through live TLB!
                    match snapshot_live_instruction(
                        ctx,
                        mem,
                        attempted_entry.bank,
                        InstructionFetchSite::delay_slot(branch_va.to_guest_pc()),
                    ) {
                        Ok(delay) => {
                            delay.physical_address == expected_pa.get()
                                && delay.word == expected_word
                        }
                        Err(_) => false,
                    }
                } else {
                    true
                };
                if delay_ok {
                    if (!admission_proven || cfg!(debug_assertions))
                        && reserved_by_static_program(bank)
                    {
                        return Err(DynamicMappedErrorV1::BankCollision {
                            bank,
                            identity,
                            registered_identity: Some(identity),
                            reserved_by_static_program: true,
                        });
                    }
                    if !(admission_proven && words_proven) {
                        self.block_store.set_validation(cached_idx, current, end);
                    }
                    l1_hit = Some((cached_idx, AdmissionDisposition::Reused));
                }
            }
            if l1_hit.is_none()
                && self.block_store.get(cached_idx).is_some_and(|b| b.instrs[0].pa == pa0)
            {
                end.record_readmission();
            }
        }

        let (unit_index, disposition) = match l1_hit {
            Some(hit) => {
                histogram(|h| h.l1 += 1);
                hit
            }
            None => {
                let primary_instr = decode(primary.word);
                match self.resolve_or_admit_basic_block_slow(
                    entry_va,
                    primary,
                    primary_instr,
                    attempted_entry,
                    ctx,
                    mem,
                    &mut stop_before_pc,
                    &mut reserved_by_static_program,
                ) {
                    Ok((index, disposition, end)) => {
                        histogram(|h| {
                            if disposition.is_newly_admitted() {
                                h.new += 1;
                            } else {
                                h.l2 += 1;
                            }
                        });
                        self.block_store.set_validation(index, current, end);
                        (index, disposition)
                    }
                    Err(DynamicMappedErrorV1::Fetch { .. })
                        if primary_instr.has_delay_slot()
                            && !budget
                                .can_fit(0, InstructionBudget::CONTROL_TRANSFER_INSTRUCTIONS) =>
                    {
                        // A 1-instruction budget cannot afford a 2-instruction branch+delay
                        // pair, so a faulting delay fetch checkpoints explicitly without
                        // admitting or fabricating a slab slot.
                        let key_words = [(pa0, primary.word)];
                        let block_key =
                            BlockKey64::from_words(&self.semantics_identity, &key_words);
                        let identity = block_key.into_unit_identity();
                        return Ok(DynamicMappedBlockViewV1 {
                            unit_index: None,
                            block_key,
                            entry: attempted_entry,
                            identity,
                            first_pa: pa0,
                            instrs: &[],
                            disposition: AdmissionDisposition::UnadmittedCheckpoint,
                            run: BlockRun::new(BlockExit::Checkpoint(attempted_entry), 0),
                        });
                    }
                    Err(DynamicMappedErrorV1::Fetch {
                        fault,
                        attempted_instructions: 2,
                    }) if span_room.is_none() => {
                        // The branch issued. Its faulting slot has no PA.
                        let issue = crate::cpi::issue_timing();
                        let charge = || {
                            let interlock = if issue { crate::cpi::incoming_stall(primary.word) } else { 0 };
                            crate::charge_cpu_stall_cycles(
                                crate::cpi::block_fetch_cost(attempted_entry.pc.get(), pa0.get(), 1)
                                    + interlock,
                            );
                        };
                        if issue {
                            charge();
                        }
                        let exit = run_branch_with_missing_slot(attempted_entry, primary.word, fault, ctx)?;
                        if !issue {
                            charge();
                        }
                        let block_key = BlockKey64::from_words(
                            &self.semantics_identity,
                            &[(pa0, primary.word)],
                        );
                        return Ok(DynamicMappedBlockViewV1 {
                            unit_index: None,
                            block_key,
                            entry: attempted_entry,
                            identity: block_key.into_unit_identity(),
                            first_pa: pa0,
                            instrs: &[],
                            disposition: AdmissionDisposition::UnadmittedAnnul,
                            run: BlockRun::new(exit, 2),
                        });
                    }
                    Err(err) => return Err(err),
                }
            }
        };

        self.run_admitted_block(
            attempted_entry, budget, ctx, mem, port, span_room, unit_index, disposition,
        )
    }

    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn run_admitted_block(
        &self,
        attempted_entry: ExecutionKey,
        budget: InstructionBudget,
        ctx: &mut RecompContext,
        mem: &mut Rdram<'_>,
        port: &mut MemoryPort<'_>,
        span_room: Option<u32>,
        unit_index: UnitIndex,
        disposition: AdmissionDisposition,
    ) -> Result<DynamicMappedBlockViewV1<'_>, DynamicMappedErrorV1> {
        let block = self
            .block_store
            .get(unit_index)
            .expect("admitted basic block index is valid");
        let pa0 = block.instrs[0].pa;
        let bank = block.bank;
        let block_key = block.key;
        let identity = block.identity;
        let entry = ExecutionKey::new(bank, attempted_entry.pc);

        ctx.provenance = Default::default();
        crate::run_evidence::observe(|state| state.counts.dynamic_mapped_entries += 1);
        // Choose once per admitted block so register-only instructions do
        // not test for issue timing inside the decoded loop.
        let issue = crate::cpi::issue_timing();
        let mut clock = crate::semantic::IssuePrefix {
            static_stalls: block.static_stalls,
            extra: 0,
            span: span_room.is_some(),
        };
        if issue {
            clock.extra = crate::cpi::incoming_stall(block.instrs[0].word);
        }
        let budget = match span_room {
            Some(room) => {
                let fitting = block.fitting(entry.pc.get(), clock.extra, room);
                match InstructionBudget::new(fitting.min(budget.get())) {
                    Some(budget) => budget,
                    None => {
                        return Ok(DynamicMappedBlockViewV1 {
                            unit_index: Some(unit_index),
                            block_key,
                            entry,
                            identity,
                            first_pa: pa0,
                            instrs: block.instrs,
                            disposition,
                            run: BlockRun::new(BlockExit::Checkpoint(attempted_entry), 0),
                        });
                    }
                }
            }
            None => budget,
        };
        let result = if issue {
            run_predecoded_basic_block_with_memory_port::<true>(
                &block, entry.pc, &mut clock, budget, ctx, mem, port,
            )
        } else {
            run_predecoded_basic_block_with_memory_port::<false>(
                &block, entry.pc, &mut clock, budget, ctx, mem, port,
            )
        };
        let run = match result {
            Ok(run) => run,
            Err(unsupported) => BlockRun::new(BlockExit::Fault(unsupported.into_cpu_fault()), 0),
        };
        histogram(|h| {
            h.turns += 1;
            h.charged += u64::from(run.instructions);
            h.kernel_segment += u64::from(
                ctx.in_kernel_mode() && (0x8000_0000..0xc000_0000).contains(&entry.pc.get()),
            );
            h.self_transfer += u64::from(matches!(run.exit,
                BlockExit::ResolveTransfer { target_pc, .. } if target_pc == entry.pc));
            match run.exit {
                BlockExit::ResolveTransfer { .. } | BlockExit::Transfer(_) => h.transfer += 1,
                BlockExit::ResolveCall { .. } => h.call += 1,
                _ => h.other += 1,
            }
            if h.turns.is_multiple_of(250_000) {
                eprintln!("[dynamic] {h:?}");
            }
        });
        if let Some(last) = run.instructions.checked_sub(1) {
            // The extra attempted unit of a misaligned JR target has no fetch.
            let last = (last as usize).min(block.instrs.len() - 1);
            let stalls = if issue {
                let pair = last + 1 == block.instrs.len()
                    && block.terminator == crate::dynamic_store::BlockTerminatorKind::BranchWithDelaySlot;
                if !pair
                    && !matches!(block.instrs[last].instr, crate::Instruction::Eret)
                    && !matches!(run.exit, BlockExit::Fault(CpuFault { kind: CpuFaultKind::Exception { .. }, .. }))
                {
                    crate::cpi::retire_straight(block.instrs[last].word);
                }
                clock.static_stalls[last.min(clock.static_stalls.len() - 1)] + clock.extra
            } else {
                let fetched = block.turn(attempted_entry.pc).through(last as u32);
                block.static_stalls[last] + crate::cpi::fetch_block(fetched)
            };
            crate::charge_cpu_stall_cycles(stalls);
        }

        Ok(DynamicMappedBlockViewV1 {
            unit_index: Some(unit_index),
            block_key,
            entry,
            identity,
            first_pa: pa0,
            instrs: block.instrs,
            disposition,
            run,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_or_admit_basic_block_slow(
        &mut self,
        entry_va: GuestVAddr,
        primary: LiveFetchedInstruction,
        primary_instr: Instruction,
        attempted_entry: ExecutionKey,
        ctx: &RecompContext,
        mem: &Rdram<'_>,
        stop_before_pc: &mut impl FnMut(GuestVAddr) -> bool,
        reserved_by_static_program: &mut impl FnMut(BankId) -> bool,
    ) -> Result<(UnitIndex, AdmissionDisposition, BlockEnd), DynamicMappedErrorV1> {
        let mut decoded = [DecodedDynamicInstr::new(
            PhysicalWordAddr::try_new(primary.physical_address).unwrap(),
            primary.word,
            primary_instr,
        ); MAX_DYNAMIC_BLOCK_INSTRUCTIONS];
        let mut key_words =
            [(PhysicalWordAddr::try_new(primary.physical_address).unwrap(), primary.word);
                MAX_DYNAMIC_BLOCK_INSTRUCTIONS];
        let mut len = 1usize;
        let end = if decoded[0].instr.has_delay_slot() {
            let delay = snapshot_live_instruction(
                ctx,
                mem,
                attempted_entry.bank,
                InstructionFetchSite::delay_slot(attempted_entry.pc),
            )?;
            let delay_pa = PhysicalWordAddr::try_new(delay.physical_address)
                .expect("translated delay slot PA is word-aligned");
            decoded[1] = DecodedDynamicInstr::new(delay_pa, delay.word, crate::decode(delay.word));
            key_words[1] = (delay_pa, delay.word);
            len = 2;
            BlockEnd::IncludedPair
        } else if decoded[0].instr.terminates_dynamic_basic_block() {
            BlockEnd::Terminator
        } else {
            // Walk straight-line instructions within the same 4 KiB page up to
            // MAX_DYNAMIC_BLOCK_INSTRUCTIONS (reserving room for a trailing
            // 2-instruction branch+delay pair if encountered).
            let mut cur_va = entry_va.wrapping_add_bytes(4);
            loop {
                if len == MAX_DYNAMIC_BLOCK_INSTRUCTIONS {
                    break BlockEnd::Limit;
                }
                // Never cross a 4 KiB page boundary or swallow a static entry.
                if cur_va.page_offset() == 0 {
                    break BlockEnd::Page;
                }
                if stop_before_pc(cur_va) {
                    break BlockEnd::StaticEntry;
                }
                let Ok(next_live) = snapshot_live_instruction(
                    ctx,
                    mem,
                    attempted_entry.bank,
                    InstructionFetchSite::primary(cur_va.to_guest_pc()),
                ) else {
                    break BlockEnd::MissingInstruction;
                };
                let next_pa = PhysicalWordAddr::try_new(next_live.physical_address)
                    .expect("translated instruction PA is word-aligned");
                let next_instr = crate::decode(next_live.word);
                if next_instr.has_delay_slot() {
                    // Only include a trailing branch+delay pair if both fit.
                    if len + 2 > MAX_DYNAMIC_BLOCK_INSTRUCTIONS {
                        break BlockEnd::ExcludedPair(next_live.word);
                    }
                    let Ok(delay_live) = snapshot_live_instruction(
                        ctx,
                        mem,
                        attempted_entry.bank,
                        InstructionFetchSite::delay_slot(cur_va.to_guest_pc()),
                    ) else {
                        break BlockEnd::MissingDelay(next_live.word);
                    };
                    let delay_pa = PhysicalWordAddr::try_new(delay_live.physical_address)
                        .expect("translated delay slot PA is word-aligned");
                    decoded[len] = DecodedDynamicInstr::new(next_pa, next_live.word, next_instr);
                    key_words[len] = (next_pa, next_live.word);
                    decoded[len + 1] = DecodedDynamicInstr::new(
                        delay_pa,
                        delay_live.word,
                        crate::decode(delay_live.word),
                    );
                    key_words[len + 1] = (delay_pa, delay_live.word);
                    len += 2;
                    break BlockEnd::IncludedPair;
                }
                decoded[len] = DecodedDynamicInstr::new(next_pa, next_live.word, next_instr);
                key_words[len] = (next_pa, next_live.word);
                len += 1;
                if next_instr.terminates_dynamic_basic_block() {
                    break BlockEnd::Terminator;
                }
                cur_va = cur_va.wrapping_add_bytes(4);
            }
        };
        let terminator = if end == BlockEnd::IncludedPair {
            BlockTerminatorKind::BranchWithDelaySlot
        } else {
            BlockTerminatorKind::StraightOnly
        };

        let block_key = BlockKey64::from_words(&self.semantics_identity, &key_words[..len]);
        let pa0 = decoded[0].pa;
        if let Some(existing_idx) = self.block_store.lookup_by_key(block_key) {
            if let Some(existing) = self.block_store.get(existing_idx) {
                if existing.terminator == terminator
                    && existing.instrs.len() == len
                    && existing
                        .instrs
                        .iter()
                        .zip(&decoded[..len])
                        .all(|(a, b)| a.pa == b.pa && a.word == b.word)
                {
                    if reserved_by_static_program(existing.bank) {
                        return Err(DynamicMappedErrorV1::BankCollision {
                            bank: existing.bank,
                            identity: existing.identity,
                            registered_identity: Some(existing.identity),
                            reserved_by_static_program: true,
                        });
                    }
                    self.block_store.promote_l1(pa0, existing_idx);
                    return Ok((existing_idx, AdmissionDisposition::Reused, end));
                }
            }
        }

        // A miss in L1 may still reuse a decoded block by key. Only time
        // installation once both lookups have missed.
        let started = block_admissions().map(|_| std::time::Instant::now());
        let identity = block_key.into_unit_identity();
        let (bank, newly_admitted) = self.admit_identity(identity, reserved_by_static_program)?;
        let unit_index = self
            .block_store
            .insert(block_key, bank, identity, &decoded[..len], terminator)
            .expect("admit_identity left room for one block");
        let disposition = if newly_admitted {
            if let Some(start) = started {
                let elapsed = start.elapsed().as_nanos() as u64;
                ADMISSIONS.set(block_admissions().map(|(count, ns)| (count + 1, ns + elapsed)));
            }
            AdmissionDisposition::NewlyAdmitted
        } else {
            AdmissionDisposition::Reused
        };
        Ok((unit_index, disposition, end))
    }

    /// The unit at `primary`, from L1 or by way of [`Self::resolve_or_admit_slow`].
    fn resolve_or_admit(
        &mut self,
        primary: LiveFetchedInstruction,
        attempted_entry: ExecutionKey,
        ctx: &RecompContext,
        mem: &Rdram<'_>,
        reserved_by_static_program: &mut impl FnMut(BankId) -> bool,
    ) -> Result<(u32, bool), DynamicMappedErrorV1> {
        let l1_slot = ((primary.physical_address >> 2) as usize) & (DYNAMIC_UNIT_L1_SLOTS - 1);
        let cached_id = self.l1_by_pa0[l1_slot];

        // Fast L1 probe: verifies live `(pa0, word0)` (and live delay slot for
        // control transfers) before reusing the cached identity and pre-decoded
        // `Instruction`s. Live-word verification preserves unconditional SMC
        // soundness even against unattributed memory writes.
        let candidate = self
            .units
            .get(cached_id as usize)
            .copied()
            .filter(|unit| unit.pa0 == primary.physical_address && unit.word0 == primary.word);
        let mut prefetched_delay = None;
        if let Some(candidate) = candidate {
            if candidate.len > 1 {
                prefetched_delay = Some(snapshot_live_instruction(
                    ctx,
                    mem,
                    attempted_entry.bank,
                    InstructionFetchSite::delay_slot(attempted_entry.pc),
                )?);
            }
            if candidate.delay == prefetched_delay.map(|slot| (slot.physical_address, slot.word)) {
                if reserved_by_static_program(candidate.bank) {
                    return Err(DynamicMappedErrorV1::BankCollision {
                        bank: candidate.bank,
                        identity: candidate.identity,
                        registered_identity: Some(candidate.identity),
                        reserved_by_static_program: true,
                    });
                }
                return Ok((cached_id, false));
            }
        }
        self.resolve_or_admit_slow(
            primary,
            prefetched_delay,
            candidate.map(|unit| unit.instr0),
            l1_slot,
            attempted_entry,
            ctx,
            mem,
            reserved_by_static_program,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_or_admit_slow(
        &mut self,
        primary: LiveFetchedInstruction,
        prefetched_delay: Option<LiveFetchedInstruction>,
        predecoded_primary: Option<Instruction>,
        l1_slot: usize,
        attempted_entry: ExecutionKey,
        ctx: &RecompContext,
        mem: &Rdram<'_>,
        reserved_by_static_program: &mut impl FnMut(BankId) -> bool,
    ) -> Result<(u32, bool), DynamicMappedErrorV1> {
        let instr0 = predecoded_primary.unwrap_or_else(|| decode(primary.word));
        let delay_fetched = if instr0.has_delay_slot() {
            // Fetch the complete pair before either instruction has an effect.
            Some(match prefetched_delay {
                Some(delay) => delay,
                None => snapshot_live_instruction(
                    ctx,
                    mem,
                    attempted_entry.bank,
                    InstructionFetchSite::delay_slot(attempted_entry.pc),
                )?,
            })
        } else {
            None
        };
        let unit = self.admit_unit(primary, instr0, delay_fetched, reserved_by_static_program)?;
        self.l1_by_pa0[l1_slot] = unit.0;
        Ok(unit)
    }

    /// The unit of these words, by its key or newly admitted.
    fn admit_unit(
        &mut self,
        primary: LiveFetchedInstruction,
        instr0: Instruction,
        delay_fetched: Option<LiveFetchedInstruction>,
        reserved_by_static_program: &mut impl FnMut(BankId) -> bool,
    ) -> Result<(u32, bool), DynamicMappedErrorV1> {
        let raw_key = RawDynamicUnitKey {
            pa0: primary.physical_address,
            word0: primary.word,
            delay: delay_fetched.map(|d| (d.physical_address, d.word)),
        };
        if let Some(&existing_id) = self.l2_by_key.get(&raw_key) {
            let existing = self.units[existing_id as usize];
            if reserved_by_static_program(existing.bank) {
                return Err(DynamicMappedErrorV1::BankCollision {
                    bank: existing.bank,
                    identity: existing.identity,
                    registered_identity: Some(existing.identity),
                    reserved_by_static_program: true,
                });
            }
            return Ok((existing_id, false));
        }

        let mut unit = [primary; 2];
        let len = if let Some(delay) = delay_fetched {
            unit[1] = delay;
            2usize
        } else {
            1usize
        };
        let fetched = &unit[..len];
        let identity = dynamic_mapped_unit_identity(self.semantics_identity, fetched);
        let (bank, newly_admitted) = self.admit_identity(identity, reserved_by_static_program)?;
        let delay_instr = delay_fetched.map(|delay| decode(delay.word));
        let w0 = InstructionWordIdentity::new(bank, primary.physical_address);
        let w1 = delay_fetched.map_or(w0, |delay| {
            InstructionWordIdentity::new(bank, delay.physical_address)
        });
        let unit_id = u32::try_from(self.units.len()).expect("admitted dynamic unit count fits u32");
        self.units.push(AdmittedDynamicUnit {
            pa0: primary.physical_address,
            word0: primary.word,
            delay: raw_key.delay,
            identity,
            bank,
            instr0,
            delay_instr,
            word_identities: [w0, w1],
            len: len as u8,
        });
        self.l2_by_key.insert(raw_key, unit_id);
        Ok((unit_id, newly_admitted))
    }

    /// Whether one more unit of either kind might not fit. The two lanes share
    /// `identities_by_bank` but store units separately.
    fn is_full(&self) -> bool {
        let capacity = self.capacity.get();
        self.identities_by_bank.len() >= capacity
            || self.units.len() >= capacity
            || self.block_store.len() >= capacity
    }

    fn evict_all(&mut self) {
        // Destructured so a new field cannot be left holding a dead unit id.
        let Self {
            semantics_identity: _,
            identities_by_bank,
            units,
            l1_by_pa0,
            l2_by_key,
            block_store,
            verified_pages,
            capacity: _,
            evictions,
        } = self;
        identities_by_bank.clear();
        units.clear();
        l1_by_pa0.fill(u32::MAX);
        l2_by_key.clear();
        block_store.clear();
        verified_pages.clear();
        *evictions += 1;
    }

    /// Admit `identity` and leave room to store one unit of either kind, which
    /// may evict every other unit. A refusal evicts nothing.
    fn admit_identity(
        &mut self,
        identity: DynamicMappedUnitIdentityV1,
        reserved_by_static_program: &mut impl FnMut(BankId) -> bool,
    ) -> Result<(BankId, bool), DynamicMappedErrorV1> {
        let bank = BankId::new(u64::from_be_bytes(identity.0[..8].try_into().unwrap()));
        let registered_identity = self.identities_by_bank.get(&bank).copied();
        let reserved = reserved_by_static_program(bank);
        if reserved || registered_identity.is_some_and(|known| known != identity) {
            return Err(DynamicMappedErrorV1::BankCollision {
                bank,
                identity,
                registered_identity,
                reserved_by_static_program: reserved,
            });
        }
        if self.is_full() {
            self.evict_all();
        }
        let newly_admitted = self.identities_by_bank.insert(bank, identity).is_none();
        Ok((bank, newly_admitted))
    }

    /// The standalone counter loop at `at`, if this catalog already holds that
    /// exact two-instruction unit under `at.bank` for the live words.
    ///
    /// Read-only, so it cannot admit the pair it asks about: a pair reached
    /// only through the tail of a longer block, evicted, refused for a bank
    /// collision, or whose words or mapping have changed yields `None`, and
    /// its next iteration takes the ordinary admission path.
    pub fn admitted_counter_loop(
        &self,
        at: ExecutionKey,
        ctx: &RecompContext,
        mem: &Rdram<'_>,
        reserved_by_static_program: impl FnOnce(BankId) -> bool,
    ) -> Option<AdmittedCounterLoop> {
        let live = |site| {
            let fetched = snapshot_live_instruction(ctx, mem, at.bank, site).ok()?;
            Some((
                PhysicalWordAddr::try_new(fetched.physical_address)?,
                fetched.word,
            ))
        };
        let words = [
            live(InstructionFetchSite::primary(at.pc))?,
            live(InstructionFetchSite::delay_slot(at.pc))?,
        ];
        if !crate::idle_spin::is_self_pause(&decode(words[0].1), at.pc.get()) {
            return None;
        }
        let count = decode(words[1].1);
        let increment = CounterIncrement::from_instruction(&count)?;
        if count.is_64_bit_operation() && ctx.reserves_64_bit_operations() {
            return None;
        }

        let key = BlockKey64::from_words(&self.semantics_identity, &words);
        let unit_index = self.block_store.lookup_by_key(key)?;
        let block = self.block_store.get(unit_index)?;
        let holds_pair = block.bank == at.bank
            && block.terminator == BlockTerminatorKind::BranchWithDelaySlot
            && block
                .instrs
                .iter()
                .map(|item| (item.pa, item.word))
                .eq(words);
        if !holds_pair || reserved_by_static_program(block.bank) {
            return None;
        }

        let fetch_stall = if crate::cpi::fetch_is_uncached(at.pc.get()) {
            block.instrs.len() as u32 * crate::cpi::UNCACHED_FETCH_EXTRA_CYCLES
        } else if crate::cpi::lines_resident(at.pc.get(), block.icache_lines) {
            0
        } else {
            // The next iteration pays a refill the ones after it do not.
            return None;
        };
        Some(AdmittedCounterLoop {
            unit_index,
            entry: at,
            identity: block.identity,
            instructions: words.map(|(pa, _)| InstructionWordIdentity::new(at.bank, pa.get())),
            increment,
            iteration_stall_cycles: block.static_stalls[block.instrs.len() - 1] + fetch_stall,
        })
    }

    /// The identity `bank` projects, while a unit of it is resident.
    pub fn identity_for_bank(&self, bank: BankId) -> Option<DynamicMappedUnitIdentityV1> {
        self.identities_by_bank.get(&bank).copied()
    }

    /// How many identities are resident. Falls when the catalog evicts.
    pub fn admitted_len(&self) -> usize {
        self.identities_by_bank.len()
    }

    pub const fn capacity(&self) -> usize {
        self.capacity.get()
    }

    /// How many times a full catalog has evicted its units.
    pub const fn evictions(&self) -> u64 {
        self.evictions
    }
}

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
#[derive(Clone, Copy)]
pub(crate) struct LiveFetchedInstruction {
    pub(crate) physical_address: u32,
    pub(crate) word: u32,
}

fn translate_instruction_site(
    ctx: &RecompContext,
    bank: BankId,
    site: InstructionFetchSite,
) -> Result<(GuestPc, u32), CpuFault> {
    translate_instruction_at(ctx, bank, site, site.pc().sign_extended())
}

/// [`translate_instruction_site`] where `site` holds the low word of `vaddr`.
pub(crate) fn translate_instruction_at(
    ctx: &RecompContext,
    bank: BankId,
    site: InstructionFetchSite,
    vaddr: u64,
) -> Result<(GuestPc, u32), CpuFault> {
    let pc = site.pc();
    let at = ExecutionKey::new(bank, pc);
    if !pc.is_instruction_aligned() {
        return Err(CpuFault {
            at,
            kind: CpuFaultKind::Exception {
                exception: CpuException::AddressErrorLoad,
                epc: site.epc(),
                branch_delay: site.branch_delay(),
                instruction_code: 0,
                bad_vaddr: Some(vaddr),
                coprocessor: None,
            },
        });
    }
    let translated = ctx
        .translate_instruction_address(vaddr)
        .map_err(|error| CpuFault {
            at,
            kind: match error {
                DataAccessError::AddressError { vaddr, .. } => CpuFaultKind::Exception {
                    exception: CpuException::AddressErrorLoad,
                    epc: site.epc(),
                    branch_delay: site.branch_delay(),
                    instruction_code: 0,
                    bad_vaddr: Some(vaddr),
                    coprocessor: None,
                },
                DataAccessError::Tlb(fault) => CpuFaultKind::Exception {
                    exception: match (fault.kind, fault.extended) {
                        (TlbFaultKind::Refill, true) => CpuException::XTlbRefillLoad,
                        (TlbFaultKind::Refill, false) => CpuException::TlbRefillLoad,
                        (TlbFaultKind::Invalid, _) => CpuException::TlbInvalidLoad,
                        (TlbFaultKind::Modified, _) => {
                            unreachable!("instruction fetch cannot raise TLB Modified")
                        }
                    },
                    epc: site.epc(),
                    branch_delay: site.branch_delay(),
                    instruction_code: 0,
                    bad_vaddr: Some(fault.vaddr),
                    coprocessor: None,
                },
                DataAccessError::Unbacked { .. } => {
                    unreachable!("instruction translation does not inspect host backing")
                }
            },
        })?;
    Ok((pc, translated.get()))
}

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
pub(crate) fn snapshot_live_instruction(
    ctx: &RecompContext,
    mem: &Rdram<'_>,
    fault_bank: BankId,
    site: InstructionFetchSite,
) -> Result<LiveFetchedInstruction, DynamicMappedErrorV1> {
    let pc = crate::step::CodeAddress::new(site.pc().sign_extended());
    snapshot_live_word(ctx, mem, fault_bank, site, pc)
}

/// [`snapshot_live_instruction`] where `site` holds the low word of `pc`.
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
pub(crate) fn snapshot_live_word(
    ctx: &RecompContext,
    mem: &Rdram<'_>,
    fault_bank: BankId,
    site: InstructionFetchSite,
    pc: crate::step::CodeAddress,
) -> Result<LiveFetchedInstruction, DynamicMappedErrorV1> {
    let (virtual_pc, physical_address) = translate_instruction_at(ctx, fault_bank, site, pc.get())
        .map_err(|fault| DynamicMappedErrorV1::Fetch {
            fault,
            attempted_instructions: attempted_fetches(fault, site.branch_delay()),
        })?;
    let fetch_pa = physical_address ^ (ctx.re_xor(4) as u32);
    let word = mem
        .try_load_physical_w(fetch_pa)
        .ok_or(DynamicMappedErrorV1::Fetch {
            fault: CpuFault {
                at: ExecutionKey::new(fault_bank, virtual_pc),
                kind: CpuFaultKind::UnmappedPhysicalInstruction { physical_address },
            },
            attempted_instructions: 0,
        })?;
    Ok(LiveFetchedInstruction {
        physical_address,
        word,
    })
}

/// [`crate::step::branch_with_missing_slot`] for a branch at a 32-bit address.
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
fn run_branch_with_missing_slot(
    at: ExecutionKey,
    word: u32,
    missing: CpuFault,
    ctx: &mut RecompContext,
) -> Result<BlockExit, DynamicMappedErrorV1> {
    let pc = crate::step::CodeAddress::new(at.pc.sign_extended());
    crate::step::branch_with_missing_slot(at.bank, pc, word, missing, ctx).map_err(
        |(fault, attempted_instructions)| DynamicMappedErrorV1::Fetch {
            fault,
            attempted_instructions,
        },
    )
}

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
fn dynamic_mapped_unit_identity(
    semantics_identity: [u8; 32],
    fetched: &[LiveFetchedInstruction],
) -> DynamicMappedUnitIdentityV1 {
    let mut pairs = [(PhysicalWordAddr::try_new(0).unwrap(), 0u32); 2];
    let len = fetched.len().min(2);
    for (dst, instruction) in pairs[..len].iter_mut().zip(fetched.iter()) {
        *dst = (
            PhysicalWordAddr::try_new(instruction.physical_address)
                .expect("fetched instruction PA is word-aligned"),
            instruction.word,
        );
    }
    BlockKey64::from_words(&semantics_identity, &pairs[..len]).into_unit_identity()
}

/// Translate and fetch through one immutable physical-code catalog.
pub fn fetch_instruction(
    catalog: &PhysicalCodeCatalog,
    ctx: &RecompContext,
    bank: BankId,
    site: InstructionFetchSite,
) -> Result<FetchedInstruction, CpuFault> {
    let (pc, physical_address) = translate_instruction_site(ctx, bank, site)?;
    let at = ExecutionKey::new(bank, pc);
    let identity = InstructionWordIdentity::new(bank, physical_address);
    let word = catalog.word(identity).ok_or(CpuFault {
        at,
        kind: CpuFaultKind::UnmappedPhysicalInstruction { physical_address },
    })?;
    Ok(FetchedInstruction {
        virtual_pc: pc,
        identity,
        word,
    })
}

fn attempted_fetches(fault: CpuFault, delay_slot: bool) -> u32 {
    if matches!(fault.kind, CpuFaultKind::Exception { .. }) {
        if delay_slot {
            2
        } else {
            1
        }
    } else {
        0
    }
}

/// The run of a unit whose slot faults as it is fetched. Like the whole pair, it
/// does not start in a budget of one instruction.
fn run_without_slot(
    bank: BankId,
    entry: GuestPc,
    word: u32,
    fault: CpuFault,
    budget: InstructionBudget,
    ctx: &mut RecompContext,
) -> BlockRun {
    let attempted = attempted_fetches(fault, true);
    if attempted == 0 {
        return BlockRun::new(BlockExit::Fault(fault), 0);
    }
    if !budget.can_fit(0, InstructionBudget::CONTROL_TRANSFER_INSTRUCTIONS) {
        return BlockRun::new(BlockExit::Checkpoint(ExecutionKey::new(bank, entry)), 0);
    }
    let pc = crate::step::CodeAddress::new(entry.sign_extended());
    match crate::step::branch_with_missing_slot(bank, pc, word, fault, ctx) {
        Ok(exit) => BlockRun::new(exit, attempted),
        Err((fault, attempted)) => BlockRun::new(BlockExit::Fault(fault), attempted),
    }
}

/// One complete straight or branch/delay unit admitted through mapped fetch.
///
/// Construction is private to [`admit_mapped_unit`], so owning dispatchers may
/// treat possession of this value as proof that every instruction the unit can
/// execute was fetched successfully before recording an entered destination.
#[cfg(feature = "dev-interpreter")]
pub(crate) struct AdmittedMappedUnit {
    bank: BankId,
    entry: GuestPc,
    words: Vec<u32>,
}

/// The error is the run of a unit that cannot be fetched whole.
#[cfg(feature = "dev-interpreter")]
pub(crate) fn admit_mapped_unit(
    catalog: &PhysicalCodeCatalog,
    bank: BankId,
    entry: GuestPc,
    budget: InstructionBudget,
    ctx: &mut RecompContext,
) -> Result<AdmittedMappedUnit, BlockRun> {
    let primary = fetch_instruction(catalog, ctx, bank, InstructionFetchSite::primary(entry))
        .map_err(|fault| BlockRun::new(BlockExit::Fault(fault), attempted_fetches(fault, false)))?;
    let mut words = vec![primary.word];
    if decode(primary.word).has_delay_slot() {
        let delay = fetch_instruction(catalog, ctx, bank, InstructionFetchSite::delay_slot(entry))
            .map_err(|fault| run_without_slot(bank, entry, primary.word, fault, budget, ctx))?;
        words.push(delay.word);
    }
    Ok(AdmittedMappedUnit { bank, entry, words })
}

#[cfg(feature = "dev-interpreter")]
pub(crate) fn run_admitted_mapped_unit(
    unit: AdmittedMappedUnit,
    budget: InstructionBudget,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
) -> Result<BlockRun, UnsupportedOp> {
    let mut no_mmio = NoMmio;
    run_admitted_mapped_unit_with_memory_port(
        unit,
        budget,
        ctx,
        mem,
        &mut MemoryPort::mmio_only(&mut no_mmio),
    )
}

#[cfg(feature = "dev-interpreter")]
pub(crate) fn run_admitted_mapped_unit_with_memory_port(
    unit: AdmittedMappedUnit,
    budget: InstructionBudget,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
    port: &mut MemoryPort<'_>,
) -> Result<BlockRun, UnsupportedOp> {
    ctx.provenance = Default::default();
    crate::run_evidence::observe(|state| state.counts.dev_interpreter_entries += 1);
    run_instruction_unit_with_memory_port(
        unit.bank,
        unit.entry,
        &unit.words,
        budget,
        ctx,
        mem,
        port,
    )
}

/// Execute one dynamically fetched unit in the interpreter lane.
///
/// A unit is one straight instruction or one branch plus its delay slot. The
/// slot VA is translated independently before execution, so adjacent virtual
/// words may come from unrelated physical pages. The temporary virtual view is
/// execution-local; admitted identity remains the physical catalog above.
#[cfg(feature = "dev-interpreter")]
pub fn run_mapped_bank(
    catalog: &PhysicalCodeCatalog,
    bank: BankId,
    entry: GuestPc,
    budget: InstructionBudget,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
) -> Result<BlockRun, UnsupportedOp> {
    let mut no_mmio = NoMmio;
    run_mapped_bank_with_memory_port(
        catalog,
        bank,
        entry,
        budget,
        ctx,
        mem,
        &mut MemoryPort::mmio_only(&mut no_mmio),
    )
}

/// [`run_mapped_bank`] with distinct MMIO and cartridge-memory authorities.
#[cfg(feature = "dev-interpreter")]
pub fn run_mapped_bank_with_memory_port(
    catalog: &PhysicalCodeCatalog,
    bank: BankId,
    entry: GuestPc,
    budget: InstructionBudget,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
    port: &mut MemoryPort<'_>,
) -> Result<BlockRun, UnsupportedOp> {
    let unit = match admit_mapped_unit(catalog, bank, entry, budget, ctx) {
        Ok(unit) => unit,
        Err(run) => return Ok(crate::run_evidence::rejected(ctx, run)),
    };
    run_admitted_mapped_unit_with_memory_port(unit, budget, ctx, mem, port)
}

/// One AOT unit bound to exact VA-to-physical identities at translation time.
///
/// The unit shape makes fetch validation structural: one straight word ends at
/// a resolver boundary; a control word includes exactly its independently
/// translated slot. No generated runner can execute a later unvalidated fetch.
pub struct MappedAotBlock {
    bank: BankId,
    entry: GuestPc,
    expected: Vec<FetchedInstruction>,
    runner: GeneratedBankRunner,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MappedAotError {
    RunnerBankMismatch {
        code_bank: BankId,
        runner_bank: BankId,
    },
    InvalidUnit,
    Fetch(CpuFault),
}

impl MappedAotBlock {
    pub fn new(
        catalog: &PhysicalCodeCatalog,
        ctx: &RecompContext,
        bank: BankId,
        entry: GuestPc,
        compiled_words: &[u32],
        runner: GeneratedBankRunner,
    ) -> Result<Self, MappedAotError> {
        if runner.bank() != bank {
            return Err(MappedAotError::RunnerBankMismatch {
                code_bank: bank,
                runner_bank: runner.bank(),
            });
        }
        let valid_shape = match compiled_words {
            [word] => !decode(*word).has_delay_slot(),
            [word, delay] => decode(*word).has_delay_slot() && !decode(*delay).has_delay_slot(),
            _ => false,
        };
        if !valid_shape {
            return Err(MappedAotError::InvalidUnit);
        }
        let primary = fetch_instruction(catalog, ctx, bank, InstructionFetchSite::primary(entry))
            .map_err(MappedAotError::Fetch)?;
        if primary.word != compiled_words[0] {
            return Err(MappedAotError::InvalidUnit);
        }
        let mut expected = vec![primary];
        if compiled_words.len() == 2 {
            let delay =
                fetch_instruction(catalog, ctx, bank, InstructionFetchSite::delay_slot(entry))
                    .map_err(MappedAotError::Fetch)?;
            if delay.word != compiled_words[1] {
                return Err(MappedAotError::InvalidUnit);
            }
            expected.push(delay);
        }
        Ok(Self {
            bank,
            entry,
            expected,
            runner,
        })
    }

    pub fn identities(&self) -> Vec<InstructionWordIdentity> {
        self.expected.iter().map(|word| word.identity).collect()
    }

    pub const fn bank(&self) -> BankId {
        self.bank
    }

    pub const fn entry(&self) -> GuestPc {
        self.entry
    }

    pub const fn runner_artifact_identity(&self) -> Option<crate::ProgramArtifactIdentity> {
        self.runner.artifact_identity()
    }

    pub fn evidence_snapshot(&self) -> MappedAotEvidenceSnapshot {
        MappedAotEvidenceSnapshot {
            entry: ExecutionKey::new(self.bank, self.entry),
            instructions: self.identities(),
            expected_words: self.expected.iter().map(|word| word.word).collect(),
            runner_artifact_identity: self.runner.artifact_identity().unwrap_or_else(|| {
                panic!(
                    "mapped AOT release evidence requires a stable artifact identity at {}",
                    ExecutionKey::new(self.bank, self.entry)
                )
            }),
        }
    }

    pub fn run(
        &self,
        catalog: &PhysicalCodeCatalog,
        budget: InstructionBudget,
        ctx: &mut RecompContext,
        mem: &mut Rdram<'_>,
    ) -> BlockRun {
        if let Err(run) = self.preflight(catalog, budget, ctx) {
            return crate::run_evidence::rejected(ctx, run);
        }
        self.run_preflighted(budget, ctx, mem)
    }

    /// The error is the run of a block that cannot be fetched whole.
    pub(crate) fn preflight(
        &self,
        catalog: &PhysicalCodeCatalog,
        budget: InstructionBudget,
        ctx: &mut RecompContext,
    ) -> Result<(), BlockRun> {
        for (index, expected) in self.expected.iter().copied().enumerate() {
            let site = if index == 0 {
                InstructionFetchSite::primary(self.entry)
            } else {
                InstructionFetchSite::delay_slot(self.entry)
            };
            let actual = match fetch_instruction(catalog, ctx, self.bank, site) {
                Ok(actual) => actual,
                Err(fault) if index == 0 => {
                    return Err(BlockRun::new(
                        BlockExit::Fault(fault),
                        attempted_fetches(fault, false),
                    ))
                }
                Err(fault) => {
                    let word = self.expected[0].word;
                    return Err(run_without_slot(
                        self.bank, self.entry, word, fault, budget, ctx,
                    ));
                }
            };
            if actual.identity != expected.identity || actual.word != expected.word {
                return Err(BlockRun::new(
                    BlockExit::Fault(CpuFault {
                        at: ExecutionKey::new(self.bank, actual.virtual_pc),
                        kind: CpuFaultKind::StaleInstructionIdentity {
                            expected: expected.identity,
                            actual: actual.identity,
                        },
                    }),
                    0,
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn run_preflighted(
        &self,
        budget: InstructionBudget,
        ctx: &mut RecompContext,
        mem: &mut Rdram<'_>,
    ) -> BlockRun {
        let entry = ExecutionKey::new(self.bank, self.entry);
        crate::run_evidence::generated(
            ctx,
            entry,
            self.runner.artifact_identity().is_some(),
            |ctx| (self.runner.callable())(entry, budget, ctx, mem),
        )
    }
}

#[cfg(all(
    test,
    any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime")
))]
mod dynamic_mapped_tests {
    use super::*;
    use crate::{
        AlignedDirectWordAddress, CartridgeReadOutcome, CartridgeStoreOutcome, CartridgeWordPort,
        MemoryPort, NoMmio, TlbEntryRaw,
    };

    const ATTEMPT_BANK: BankId = BankId::new(0x1234);
    const SEMANTICS: [u8; 32] = [0x5a; 32];

    fn put_word(bytes: &mut [u8], physical: u32, word: u32) {
        for (offset, byte) in word.to_be_bytes().into_iter().enumerate() {
            bytes[(physical as usize + offset) ^ 3] = byte;
        }
    }

    fn entry_lo(physical_page: u32, valid: bool) -> u32 {
        ((physical_page >> 6) & 0x03ff_ffc0) | 1 | ((valid as u32) << 1) | (1 << 2)
    }

    fn map_pair(
        ctx: &mut RecompContext,
        index: usize,
        virtual_pair: u32,
        even_pa: u32,
        odd_pa: u32,
    ) {
        ctx.tlb_entries.write(
            index,
            TlbEntryRaw {
                page_mask: 0,
                entry_hi: u64::from(virtual_pair & 0xffff_e000),
                entry_lo0: entry_lo(even_pa, true),
                entry_lo1: entry_lo(odd_pa, true),
            },
        );
    }

    #[test]
    fn cold_boot_memory_fault_report() {
        const CHILD: &str = "COLD_BOOT_MEMORY_FAULT_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "fetch::dynamic_mapped_tests::cold_boot_memory_fault_report",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stderr = String::from_utf8(output.stderr).unwrap();
            let stdout = String::from_utf8(output.stdout).unwrap();
            assert!(output.status.success(), "{stdout}\n{stderr}");
            let expected: Vec<_> = stdout
                .lines()
                .filter_map(|s| s.strip_prefix("expect "))
                .collect();
            assert_eq!(expected.len(), 2, "{stdout}");
            assert_eq!(stderr.lines().collect::<Vec<_>>(), expected);
            eprint!("{stderr}");
            return;
        }

        let mut bytes = [0; 0x100];
        put_word(&mut bytes, 0x40, 0x9502_0002); // lhu v0,2(t0)
        put_word(&mut bytes, 0x44, 0x1000_0001); // beq zero,zero,+1
        put_word(&mut bytes, 0x48, 0xad02_0004); // sw v0,4(t0)
        put_word(&mut bytes, 0x80, 0x1234_5678);
        let mut mem = Rdram::new(&mut bytes);
        let mut ctx = RecompContext::new();
        ctx.initialize_invalid_tlb_entries();
        map_pair(&mut ctx, 0, 0x0040_0000, 0x0020_0000, 0x0020_1000);
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let mut run = |pc, base, ctx: &mut RecompContext| {
            ctx.set_r(8, base);
            catalog
                .activate_and_run(
                    ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(pc)),
                    InstructionBudget::new(2).unwrap(),
                    ctx,
                    &mut mem,
                    |_| false,
                )
                .unwrap()
        };
        let load = run(0x8000_0040, 0x0040_0000, &mut ctx);
        assert_ne!(load.entry.bank, ATTEMPT_BANK);
        assert_eq!(
            load.run,
            BlockRun::new(
                BlockExit::Fault(CpuFault {
                    at: load.entry,
                    kind: CpuFaultKind::MemoryFault { addr: 0x0040_0002 },
                }),
                0
            )
        );
        assert_eq!(ctx.r(2), 0);
        println!("expect MemoryFault {} access=Load width_bytes=2 addr=0x0000000000400002 mapping=tlb physical=0x00200002 backing=unbacked epc=0x80000040 bd=false", load.entry);

        let backed = run(0x8000_0040, 0xffff_ffff_8000_0080, &mut ctx);
        assert_eq!(backed.entry, load.entry);
        assert_eq!(
            backed.run,
            BlockRun::new(
                BlockExit::ResolveTransfer {
                    source_bank: load.entry.bank,
                    target_pc: GuestPc::new(0x8000_0044),
                },
                1
            )
        );
        assert_eq!(ctx.r(2), 0x5678);

        let store = run(0x8000_0044, 0xffff_ffff_8000_0100, &mut ctx);
        let slot = ExecutionKey::new(store.entry.bank, GuestPc::new(0x8000_0048));
        assert_ne!(store.entry.bank, load.entry.bank);
        assert_eq!(
            store.run,
            BlockRun::new(
                BlockExit::Fault(CpuFault {
                    at: slot,
                    kind: CpuFaultKind::MemoryFault {
                        addr: 0xffff_ffff_8000_0104
                    },
                }),
                0
            )
        );
        println!("expect MemoryFault {slot} access=Store width_bytes=4 addr=0xFFFFFFFF80000104 mapping=direct physical=0x00000104 backing=unbacked epc=0x80000044 bd=true");

        let miss = run(0x8000_0044, 0x0060_0000, &mut ctx);
        assert_eq!(
            miss.run,
            BlockRun::new(
                BlockExit::Fault(CpuFault {
                    at: slot,
                    kind: CpuFaultKind::Exception {
                        exception: CpuException::TlbRefillStore,
                        epc: store.entry.pc,
                        branch_delay: true,
                        instruction_code: 0,
                        bad_vaddr: Some(0x0060_0004),
                        coprocessor: None,
                    },
                }),
                2
            )
        );
        assert_eq!(ctx.r(2), 0x5678);

        let committed = run(0x8000_0044, 0xffff_ffff_8000_0080, &mut ctx);
        assert_eq!(committed.run.instructions, 2);
        assert_eq!(
            committed.run.exit,
            BlockExit::ResolveTransfer {
                source_bank: store.entry.bank,
                target_pc: GuestPc::new(0x8000_004c),
            }
        );
        assert_eq!(mem.load_w(0xffff_ffff_8000_0084), 0x5678);
    }

    #[test]
    fn live_fetch_reuses_exact_a_after_a_b_a() {
        const PC: GuestPc = GuestPc::new(0x8000_0040);
        let mut bytes = vec![0; 0x100];
        put_word(&mut bytes, 0x40, 0x2442_0001); // addiu $v0,$v0,1
        let mut mem = Rdram::new(&mut bytes);
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let budget = InstructionBudget::new(2).unwrap();

        let mut ctx = RecompContext::new();
        let a = catalog
            .activate_and_run(
                ExecutionKey::new(ATTEMPT_BANK, PC),
                budget,
                &mut ctx,
                &mut mem,
                |_| false,
            )
            .unwrap();
        assert!(a.newly_admitted);
        assert_eq!(a.instructions.len(), 1);
        assert_eq!(
            a.identity,
            dynamic_mapped_unit_identity(
                SEMANTICS,
                &[LiveFetchedInstruction {
                    physical_address: 0x40,
                    word: 0x2442_0001,
                }],
            )
        );
        assert_eq!(ctx.r(2), 1);

        ctx.set_r(2, 0);
        let same_a = catalog
            .activate_and_run(
                ExecutionKey::new(ATTEMPT_BANK, PC),
                budget,
                &mut ctx,
                &mut mem,
                |_| false,
            )
            .unwrap();
        assert_eq!(same_a.identity, a.identity);
        assert_eq!(same_a.entry.bank, a.entry.bank);
        assert!(!same_a.newly_admitted);

        mem.store_w(0xffff_ffff_8000_0040, 0x2442_0007);
        ctx.set_r(2, 0);
        let b = catalog
            .activate_and_run(
                ExecutionKey::new(ATTEMPT_BANK, PC),
                budget,
                &mut ctx,
                &mut mem,
                |_| false,
            )
            .unwrap();
        assert_ne!(b.identity, a.identity);
        assert_ne!(b.entry.bank, a.entry.bank);
        assert_eq!(ctx.r(2), 7);

        mem.store_w(0xffff_ffff_8000_0040, 0x2442_0001);
        ctx.set_r(2, 0);
        let restored = catalog
            .activate_and_run(
                ExecutionKey::new(ATTEMPT_BANK, PC),
                budget,
                &mut ctx,
                &mut mem,
                |_| false,
            )
            .unwrap();
        assert_eq!(restored.identity, a.identity);
        assert_eq!(restored.entry.bank, a.entry.bank);
        assert!(!restored.newly_admitted);
        assert_eq!(ctx.r(2), 1);
    }

    #[test]
    fn aliases_share_physical_identity_but_keep_virtual_entries() {
        let mut bytes = vec![0; 0x101000];
        put_word(&mut bytes, 0x0010_0000, 0x2442_0001);
        let mut mem = Rdram::new(&mut bytes);
        let mut ctx = RecompContext::new();
        map_pair(&mut ctx, 0, 0x0040_0000, 0x0010_0000, 0x0010_1000);
        map_pair(&mut ctx, 1, 0x0080_0000, 0x0010_0000, 0x0010_1000);
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let budget = InstructionBudget::new(2).unwrap();

        let first = catalog
            .activate_and_run(
                ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x0040_0000)),
                budget,
                &mut ctx,
                &mut mem,
                |_| false,
            )
            .unwrap();
        let second = catalog
            .activate_and_run(
                ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x0080_0000)),
                budget,
                &mut ctx,
                &mut mem,
                |_| false,
            )
            .unwrap();
        assert_eq!(first.identity, second.identity);
        assert_eq!(first.entry.bank, second.entry.bank);
        assert_ne!(first.entry.pc, second.entry.pc);
        assert_eq!(first.instructions, second.instructions);
    }

    #[test]
    fn cross_page_delay_slot_is_snapshotted_before_execution() {
        const BRANCH_PC: GuestPc = GuestPc::new(0x0040_0ffc);
        let mut bytes = vec![0; 0x301000];
        put_word(&mut bytes, 0x0010_0ffc, 0x1000_0001); // beq zero,zero,+1
        put_word(&mut bytes, 0x0030_0000, 0x2442_0005); // addiu v0,v0,5
        let mut mem = Rdram::new(&mut bytes);
        let mut ctx = RecompContext::new();
        map_pair(&mut ctx, 0, 0x0040_0000, 0x0010_0000, 0x0030_0000);
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let run = catalog
            .activate_and_run(
                ExecutionKey::new(ATTEMPT_BANK, BRANCH_PC),
                InstructionBudget::new(2).unwrap(),
                &mut ctx,
                &mut mem,
                |_| false,
            )
            .unwrap();
        assert_eq!(run.instructions.len(), 2);
        assert_eq!(run.instructions[0].physical_address, 0x0010_0ffc);
        assert_eq!(run.instructions[1].physical_address, 0x0030_0000);
        assert_eq!(ctx.r(2), 5);

        let mut invalid_ctx = RecompContext::new();
        map_pair(&mut invalid_ctx, 0, 0x0040_0000, 0x0010_0000, 0x0030_0000);
        let mut changed = invalid_ctx.tlb_entries[0];
        changed.entry_lo1 &= !(1 << 1);
        invalid_ctx.tlb_entries.write(0, changed);
        let mut invalid_catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let error = invalid_catalog
            .activate_and_run(
                ExecutionKey::new(ATTEMPT_BANK, BRANCH_PC),
                InstructionBudget::new(2).unwrap(),
                &mut invalid_ctx,
                &mut mem,
                |_| false,
            )
            .unwrap_err();
        let DynamicMappedErrorV1::Fetch {
            fault,
            attempted_instructions,
        } = error
        else {
            panic!("expected delay-slot fetch fault")
        };
        assert_eq!(attempted_instructions, 2);
        let CpuFaultKind::Exception {
            epc,
            branch_delay,
            bad_vaddr,
            ..
        } = fault.kind
        else {
            panic!("expected architectural delay-slot fault")
        };
        assert_eq!(epc, BRANCH_PC);
        assert!(branch_delay);
        assert_eq!(bad_vaddr, Some(0x0040_1000));
        assert_eq!(invalid_ctx.r(2), 0);
        assert_eq!(invalid_catalog.admitted_len(), 0);
    }

    fn target_code_boundary(
        event: crate::runtime::GuestWriteEvent,
    ) -> crate::runtime::GuestWriteBoundary {
        let (start, len) = event.range();
        if start < 0x50 && start.saturating_add(len) > 0x4c {
            crate::runtime::GuestWriteBoundary::ExecutableChanged
        } else {
            crate::runtime::GuestWriteBoundary::Continue
        }
    }

    #[test]
    fn delay_store_returns_before_target_and_next_activation_reads_new_word() {
        const BRANCH_PC: GuestPc = GuestPc::new(0x8000_0040);
        const TARGET_PC: GuestPc = GuestPc::new(0x8000_004c);
        let mut bytes = vec![0; 0x100];
        put_word(&mut bytes, 0x40, 0x1000_0002); // beq zero,zero,+2
        put_word(&mut bytes, 0x44, 0xac88_0000); // sw t0,0(a0)
        put_word(&mut bytes, 0x4c, 0x2442_0001); // stale addiu v0,v0,1
        let mut mem = Rdram::new(&mut bytes);
        let mut ctx = RecompContext::new();
        ctx.set_r(4, 0xffff_ffff_8000_004c);
        ctx.set_r(8, 0x2442_0007); // replacement addiu v0,v0,7
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let previous =
            crate::runtime::set_guest_write_boundary_observer(Some(target_code_boundary));

        let writer = catalog
            .activate_and_run(
                ExecutionKey::new(ATTEMPT_BANK, BRANCH_PC),
                InstructionBudget::new(2).unwrap(),
                &mut ctx,
                &mut mem,
                |_| false,
            )
            .unwrap();
        assert_eq!(writer.run.instructions, 2);
        assert_eq!(
            writer.run.exit,
            BlockExit::ExecutableWrite {
                source_bank: writer.entry.bank,
                resume: ExecutionKey::new(writer.entry.bank, TARGET_PC),
            }
        );
        assert_eq!(
            ctx.r(2),
            0,
            "stale target did not execute in the writer unit"
        );

        let target = catalog
            .activate_and_run(
                ExecutionKey::new(writer.entry.bank, TARGET_PC),
                InstructionBudget::new(2).unwrap(),
                &mut ctx,
                &mut mem,
                |_| false,
            )
            .unwrap();
        assert_ne!(target.identity, writer.identity);
        assert_eq!(ctx.r(2), 7);
        crate::runtime::set_guest_write_boundary_observer(previous);
    }

    #[test]
    fn preadmission_faults_and_static_bank_collisions_are_loud() {
        let mut bytes = vec![0; 0x100];
        put_word(&mut bytes, 0x40, 0x2442_0001);
        let mut mem = Rdram::new(&mut bytes);
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let mut ctx = RecompContext::new();
        let misaligned = catalog
            .activate_and_run(
                ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_0042)),
                InstructionBudget::new(2).unwrap(),
                &mut ctx,
                &mut mem,
                |_| false,
            )
            .unwrap_err();
        assert!(matches!(
            misaligned,
            DynamicMappedErrorV1::Fetch {
                fault: CpuFault {
                    kind: CpuFaultKind::Exception {
                        exception: CpuException::AddressErrorLoad,
                        ..
                    },
                    ..
                },
                attempted_instructions: 1,
            }
        ));
        assert_eq!(catalog.admitted_len(), 0);

        let unbacked = catalog
            .activate_and_run(
                ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_0100)),
                InstructionBudget::new(2).unwrap(),
                &mut ctx,
                &mut mem,
                |_| false,
            )
            .unwrap_err();
        assert!(matches!(
            unbacked,
            DynamicMappedErrorV1::Fetch {
                fault: CpuFault {
                    kind: CpuFaultKind::UnmappedPhysicalInstruction {
                        physical_address: 0x100
                    },
                    ..
                },
                attempted_instructions: 0,
            }
        ));
        assert_eq!(catalog.admitted_len(), 0);

        let first = catalog
            .activate_and_run(
                ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_0040)),
                InstructionBudget::new(2).unwrap(),
                &mut ctx,
                &mut mem,
                |_| false,
            )
            .unwrap();
        let mut colliding_catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let collision = colliding_catalog
            .activate_and_run(
                ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_0040)),
                InstructionBudget::new(2).unwrap(),
                &mut ctx,
                &mut mem,
                |bank| bank == first.entry.bank,
            )
            .unwrap_err();
        assert!(matches!(
            collision,
            DynamicMappedErrorV1::BankCollision {
                bank,
                reserved_by_static_program: true,
                ..
            } if bank == first.entry.bank
        ));
        assert_eq!(colliding_catalog.admitted_len(), 0);
    }

    /// Every word sequence is `[ori $t1,$t1,1; addiu $v0,$zero,imm; jr ra; nop]`,
    /// so a stale or misindexed unit shows up as a wrong `$v0`.
    fn put_generation(mem: &mut Rdram<'_>, physical: u32, imm: u32) {
        let base = 0xffff_ffff_8000_0000 | u64::from(physical);
        for (offset, word) in [0x3529_0001, 0x2402_0000 | imm, 0x03e0_0008, 0]
            .into_iter()
            .enumerate()
        {
            mem.store_w(base + 4 * offset as u64, word);
        }
    }

    #[test]
    fn a_saturated_catalog_replays_exactly_like_an_unsaturated_one() {
        const CAPACITY: usize = 5;
        let replay = |capacity: usize| {
            crate::cpi::reset_icache();
            crate::take_mmio_stall_cycles();
            let mut bytes = vec![0; 0x4000];
            let mut mem = Rdram::new(&mut bytes);
            let mut ctx = RecompContext::new();
            ctx.set_r(31, 0xffff_ffff_8000_2000);
            let mut catalog = DynamicMappedUnitCatalogV1::new_with_capacity(
                SEMANTICS,
                NonZeroUsize::new(capacity).unwrap(),
            )
            .unwrap();
            let mut trace = Vec::new();
            // Two pages, three generations each, revisited: every eviction is
            // followed by a return to words the catalog has seen before.
            for step in 0..240u32 {
                let physical = 0x2000 + 0x1000 * (step % 2);
                let imm = 1 + step / 2 % 3;
                if step % 4 < 2 {
                    put_generation(&mut mem, physical, imm);
                }
                let expected = mem.load_w(0xffff_ffff_8000_0004 | u64::from(physical)) & 0xffff;
                for (alias, pc) in [(0x8000_0000, 0), (0xa000_0000, 0), (0x8000_0000, 4)] {
                    ctx.set_r(2, 0);
                    let entry =
                        ExecutionKey::new(ATTEMPT_BANK, GuestPc::new((alias | physical) + pc));
                    let budget = InstructionBudget::new(16).unwrap();
                    // Repeat, so the second run may use the first one's proof.
                    for _ in 0..2 {
                        let view = catalog
                            .activate_and_run_basic_block_view_at_revision(
                                entry,
                                budget,
                                &mut ctx,
                                &mut mem,
                                StaticCatalogRevision::new(0),
                                |_| false,
                                |_| false,
                            )
                            .unwrap();
                        trace.push((
                            view.entry,
                            view.identity,
                            view.instruction_identities().collect::<Vec<_>>(),
                            view.run,
                            ctx.evidence_snapshot_v1(),
                            crate::take_mmio_stall_cycles(),
                        ));
                        assert_eq!(ctx.r_u32(2), expected as u32);
                    }
                    let unit = catalog
                        .activate_and_run(entry, budget, &mut ctx, &mut mem, |_| false)
                        .unwrap();
                    trace.push((
                        unit.entry,
                        unit.identity,
                        unit.instructions,
                        unit.run,
                        ctx.evidence_snapshot_v1(),
                        crate::take_mmio_stall_cycles(),
                    ));
                    assert!(catalog.admitted_len() <= capacity);
                    assert!(catalog.units.len() <= capacity);
                    assert!(catalog.block_store.len() <= capacity);
                }
            }
            (trace, bytes, catalog.evictions())
        };

        let (unsaturated, unsaturated_memory, none) = replay(1024);
        assert_eq!(none, 0);
        for capacity in [1, 2, CAPACITY] {
            let (saturated, memory, evictions) = replay(capacity);
            assert!(evictions > 10, "capacity {capacity}: {evictions}");
            assert!(saturated == unsaturated, "capacity {capacity}");
            assert_eq!(memory, unsaturated_memory);
        }
    }

    #[test]
    fn a_refused_admission_does_not_evict() {
        let mut bytes = vec![0; 0x4000];
        let mut mem = Rdram::new(&mut bytes);
        put_generation(&mut mem, 0x2000, 1);
        put_generation(&mut mem, 0x3000, 2);
        let mut ctx = RecompContext::new();
        let mut catalog =
            DynamicMappedUnitCatalogV1::new_with_capacity(SEMANTICS, NonZeroUsize::MIN).unwrap();
        let mut run = |pc: u32, reserved: bool| {
            let bank = catalog
                .activate_and_run_basic_block_fast(
                    ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(pc)),
                    InstructionBudget::new(16).unwrap(),
                    &mut ctx,
                    &mut mem,
                    |_| false,
                    |_| reserved,
                )
                .map(|run| run.entry.bank);
            (bank, catalog.evictions())
        };
        let (first, _) = run(0x8000_2000, false);
        let (refused, evictions) = run(0x8000_3000, true);
        assert!(matches!(
            refused,
            Err(DynamicMappedErrorV1::BankCollision { .. })
        ));
        assert_eq!(evictions, 0);
        assert_eq!(catalog.admitted_len(), 1);
        assert!(catalog.identity_for_bank(first.unwrap()).is_some());
    }

    /// A long session of code rewriting at the shipped capacity.
    #[test]
    fn a_rewritten_block_runs_past_the_default_capacity() {
        let mut bytes = vec![0; 0x4000];
        let mut mem = Rdram::new(&mut bytes);
        let mut ctx = RecompContext::new();
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let capacity = catalog.capacity() as u32;
        let mut run = |generation: u32| {
            let physical = 0x2000 + 0x100 * (generation >> 15);
            let imm = generation & 0x7fff;
            put_generation(&mut mem, physical, imm);
            let view = catalog
                .activate_and_run_basic_block_view_at_revision(
                    ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_0000 | physical)),
                    InstructionBudget::new(16).unwrap(),
                    &mut ctx,
                    &mut mem,
                    StaticCatalogRevision::new(0),
                    |_| false,
                    |_| false,
                )
                .unwrap_or_else(|error| panic!("generation {generation}: {error}"));
            let ran = (view.entry, view.identity, view.run);
            assert_eq!(ctx.r_u32(2), imm, "generation {generation}");
            (ran, catalog.admitted_len(), catalog.evictions())
        };
        let (first, _, _) = run(0);
        for generation in 1..capacity {
            run(generation);
        }
        assert_eq!(run(0), (first, capacity as usize, 0));
        assert_eq!(run(capacity).1, 1);
        assert_eq!(run(0), (first, 2, 1), "re-admission is content-exact");
        assert_eq!(run(0), (first, 2, 1));
    }

    #[test]
    fn exact_dynamic_jal_retains_call_and_resume_semantics() {
        let mut bytes = vec![0; 0x100];
        put_word(&mut bytes, 0x40, 0x0c00_0020); // jal 0x80000080
        put_word(&mut bytes, 0x44, 0); // delay nop
        let mut mem = Rdram::new(&mut bytes);
        let mut ctx = RecompContext::new();
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();

        let run = catalog
            .activate_and_run(
                ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_0040)),
                InstructionBudget::new(2).unwrap(),
                &mut ctx,
                &mut mem,
                |_| false,
            )
            .unwrap();

        assert_eq!(ctx.r_u32(31), 0x8000_0048);
        assert_eq!(run.run.instructions, 2);
        assert_eq!(
            run.run.exit,
            BlockExit::ResolveCall {
                source_bank: run.entry.bank,
                target_pc: GuestPc::new(0x8000_0080),
                resume: ExecutionKey::new(run.entry.bank, GuestPc::new(0x8000_0048)),
            }
        );
    }

    #[test]
    fn exact_dynamic_in_unit_jal_and_jalr_still_require_call_resolution() {
        const PC: GuestPc = GuestPc::new(0x8000_0040);
        const RESUME: GuestPc = GuestPc::new(0x8000_0048);
        for (word, source_register) in [
            (0x0c00_0010, None),      // jal 0x80000040
            (0x0100_f809, Some(8u8)), // jalr ra,t0
        ] {
            let mut bytes = vec![0; 0x100];
            put_word(&mut bytes, 0x40, word);
            put_word(&mut bytes, 0x44, 0); // delay nop
            let mut mem = Rdram::new(&mut bytes);
            let mut ctx = RecompContext::new();
            if source_register.is_some() {
                ctx.set_r32(8, PC.get() as i32);
            }
            let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();

            let run = catalog
                .activate_and_run(
                    ExecutionKey::new(ATTEMPT_BANK, PC),
                    InstructionBudget::new(2).unwrap(),
                    &mut ctx,
                    &mut mem,
                    |_| false,
                )
                .unwrap();

            assert_eq!(ctx.r_u32(31), RESUME.get());
            assert_eq!(run.run.instructions, 2);
            assert_eq!(
                run.run.exit,
                BlockExit::ResolveCall {
                    source_bank: run.entry.bank,
                    target_pc: PC,
                    resume: ExecutionKey::new(run.entry.bank, RESUME),
                }
            );
            assert_eq!(
                ctx.indirect_transfer_observations().len(),
                usize::from(source_register.is_some())
            );
        }
    }

    #[test]
    fn exact_dynamic_zero_register_jump_issues_a_fetch_even_with_a_zero_return_pc() {
        let mut bytes = vec![0; 0x100];
        put_word(&mut bytes, 0x40, 0x0000_0008); // jr $zero
        put_word(&mut bytes, 0x44, 0x2402_0007); // addiu v0,zero,7
        put_word(&mut bytes, 0x50, 0x03e0_0008); // jr $ra with the same zero target
        let mut mem = Rdram::new(&mut bytes);
        let mut ctx = RecompContext::new();
        ctx.set_thread_return_pc(Some(0));
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let run = catalog
            .activate_and_run(
                ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_0040)),
                InstructionBudget::new(2).unwrap(),
                &mut ctx,
                &mut mem,
                |_| false,
            )
            .unwrap();
        assert_eq!(ctx.r_u32(2), 7);
        assert!(matches!(
            run.run.exit,
            BlockExit::ResolveTransfer { target_pc, .. } if target_pc == GuestPc::new(0)
        ));

        let through_ra = catalog
            .activate_and_run(
                ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_0050)),
                InstructionBudget::new(2).unwrap(),
                &mut ctx,
                &mut mem,
                |_| false,
            )
            .unwrap();
        assert!(matches!(
            through_ra.run.exit,
            BlockExit::ResolveTransfer { target_pc, .. } if target_pc == GuestPc::new(0)
        ));
        let history = ctx.indirect_transfer_observations();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].source_register, 0);
        assert_eq!(history[1].source_register, 31);
        assert!(history.iter().all(|jump| jump.target_pc == 0));
    }

    #[test]
    fn exact_dynamic_jalr_retains_call_and_jr_retains_thread_return() {
        let mut bytes = vec![0; 0x100];
        put_word(&mut bytes, 0x40, 0x0100_f809); // jalr ra,t0
        put_word(&mut bytes, 0x44, 0); // delay nop
        put_word(&mut bytes, 0x50, 0x03e0_0008); // jr ra
        put_word(&mut bytes, 0x54, 0); // delay nop
        let mut mem = Rdram::new(&mut bytes);
        let mut ctx = RecompContext::new();
        ctx.set_r32(8, 0x8000_0080u32 as i32);
        ctx.hi = 0x0123_4567_89ab_cdef;
        ctx.lo = 0xfedc_ba98_7654_3210;
        ctx.cop0_status = 0x1000_0001;
        ctx.cop0_cause = 0x2000_00b2;
        ctx.cop0_epc = 0x3000_00c4;
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();

        let call = catalog
            .activate_and_run(
                ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_0040)),
                InstructionBudget::new(2).unwrap(),
                &mut ctx,
                &mut mem,
                |_| false,
            )
            .unwrap();
        assert_eq!(ctx.r_u32(31), 0x8000_0048);
        assert_eq!(
            call.run.exit,
            BlockExit::ResolveCall {
                source_bank: call.entry.bank,
                target_pc: GuestPc::new(0x8000_0080),
                resume: ExecutionKey::new(call.entry.bank, GuestPc::new(0x8000_0048)),
            }
        );
        let mut call_gprs = [0; 32];
        call_gprs[8] = 0xffff_ffff_8000_0080;
        call_gprs[31] = 0xffff_ffff_8000_0048;
        assert_eq!(
            ctx.indirect_transfer_observations(),
            &[crate::runtime::IndirectTransferObservation {
                source_bank: call.entry.bank.get(),
                source_pc: 0x8000_0040,
                source_register: 8,
                target_pc: 0x8000_0080,
                link_pc: Some(0x8000_0048),
                gprs: call_gprs,
                hi: 0x0123_4567_89ab_cdef,
                lo: 0xfedc_ba98_7654_3210,
                cop0_status: 0x1000_0001,
                cop0_cause: 0x2000_00b2,
                cop0_epc: 0x3000_00c4,
            }]
        );

        const SENTINEL: u32 = 0xffff_fffc;
        ctx.set_r32(31, SENTINEL as i32);
        ctx.set_thread_return_pc(Some(SENTINEL));
        let returned = catalog
            .activate_and_run(
                ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_0050)),
                InstructionBudget::new(2).unwrap(),
                &mut ctx,
                &mut mem,
                |_| false,
            )
            .unwrap();
        assert_eq!(returned.run.exit, BlockExit::ThreadReturn);
        assert_eq!(returned.run.instructions, 2);
        let mut return_gprs = call_gprs;
        return_gprs[31] = 0xffff_ffff_ffff_fffc;
        assert_eq!(
            ctx.indirect_transfer_observations(),
            &[
                crate::runtime::IndirectTransferObservation {
                    source_bank: call.entry.bank.get(),
                    source_pc: 0x8000_0040,
                    source_register: 8,
                    target_pc: 0x8000_0080,
                    link_pc: Some(0x8000_0048),
                    gprs: call_gprs,
                    hi: 0x0123_4567_89ab_cdef,
                    lo: 0xfedc_ba98_7654_3210,
                    cop0_status: 0x1000_0001,
                    cop0_cause: 0x2000_00b2,
                    cop0_epc: 0x3000_00c4,
                },
                crate::runtime::IndirectTransferObservation {
                    source_bank: returned.entry.bank.get(),
                    source_pc: 0x8000_0050,
                    source_register: 31,
                    target_pc: SENTINEL,
                    link_pc: None,
                    gprs: return_gprs,
                    hi: 0x0123_4567_89ab_cdef,
                    lo: 0xfedc_ba98_7654_3210,
                    cop0_status: 0x1000_0001,
                    cop0_cause: 0x2000_00b2,
                    cop0_epc: 0x3000_00c4,
                },
            ]
        );
    }

    #[test]
    fn equal_bank_projection_with_different_full_digest_is_rejected() {
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let mut first_bytes = [0x11; 32];
        let mut second_bytes = first_bytes;
        first_bytes[31] = 0x22;
        second_bytes[31] = 0x33;
        let first = DynamicMappedUnitIdentityV1(first_bytes);
        let second = DynamicMappedUnitIdentityV1(second_bytes);
        let (bank, newly_admitted) = catalog.admit_identity(first, &mut |_| false).unwrap();
        assert!(newly_admitted);
        let error = catalog.admit_identity(second, &mut |_| false).unwrap_err();
        assert!(matches!(
            error,
            DynamicMappedErrorV1::BankCollision {
                bank: collided,
                identity,
                registered_identity: Some(registered),
                reserved_by_static_program: false,
            } if collided == bank && identity == second && registered == first
        ));
        assert_eq!(catalog.admitted_len(), 1);
        assert_eq!(catalog.identity_for_bank(bank), Some(first));
    }

    #[test]
    fn exact_dynamic_unit_uses_the_canonical_rdram_mmio_hooks() {
        fn read_mmio(vaddr: u64) -> Option<u32> {
            (vaddr == 0xffff_ffff_a460_0010).then_some(0x1122_3344)
        }

        let mut bytes = vec![0; 0x100];
        put_word(&mut bytes, 0x40, 0x8c82_0000); // lw v0,0(a0)
        let mut mem = Rdram::new(&mut bytes);
        let mut ctx = RecompContext::new();
        ctx.set_r(4, 0xffff_ffff_a460_0010);
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let previous = crate::runtime::set_mmio_hooks(Some(read_mmio), None);

        let run = catalog
            .activate_and_run(
                ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_0040)),
                InstructionBudget::new(2).unwrap(),
                &mut ctx,
                &mut mem,
                |_| false,
            )
            .unwrap();

        crate::runtime::set_mmio_hooks(previous.0, previous.1);
        assert_eq!(run.run.instructions, 1);
        assert_eq!(ctx.r_u32(2), 0x1122_3344);
    }

    struct DynamicCartridgePort {
        reads: u32,
    }

    impl CartridgeWordPort for DynamicCartridgePort {
        fn read_w(&mut self, address: AlignedDirectWordAddress) -> CartridgeReadOutcome {
            if address.get() != 0xffff_ffff_b000_0000 {
                return CartridgeReadOutcome::NotCartridge;
            }
            self.reads += 1;
            CartridgeReadOutcome::Handled(0x89ab_cdef)
        }

        fn classify_store_w(
            &mut self,
            _address: AlignedDirectWordAddress,
        ) -> CartridgeStoreOutcome {
            CartridgeStoreOutcome::NotCartridge
        }
    }

    #[cfg(feature = "dev-interpreter")]
    fn physical_lw_catalog() -> PhysicalCodeCatalog {
        let mut catalog = PhysicalCodeCatalog::new();
        catalog
            .register(PhysicalCodeBank::new(ATTEMPT_BANK, 0x40, vec![0x8c82_0000]).unwrap())
            .unwrap();
        catalog
    }

    #[cfg(feature = "dev-interpreter")]
    #[test]
    fn admitted_mapped_unit_uses_injected_cartridge_memory_port() {
        let catalog = physical_lw_catalog();
        let mut bytes = vec![0; 0x100];
        let mut mem = Rdram::new(&mut bytes);
        let mut ctx = RecompContext::new();
        ctx.set_r32(4, 0xb000_0000u32 as i32);
        let budget = InstructionBudget::new(1).unwrap();
        let unit = admit_mapped_unit(
            &catalog,
            ATTEMPT_BANK,
            GuestPc::new(0x8000_0040),
            budget,
            &mut ctx,
        )
        .unwrap();
        let mut cartridge = DynamicCartridgePort { reads: 0 };
        let mut no_mmio = NoMmio;
        let run = run_admitted_mapped_unit_with_memory_port(
            unit,
            InstructionBudget::new(1).unwrap(),
            &mut ctx,
            &mut mem,
            &mut MemoryPort::new(&mut no_mmio, &mut cartridge),
        )
        .unwrap();
        assert_eq!(run.instructions, 1);
        assert_eq!(ctx.r(2), 0xffff_ffff_89ab_cdef);
        assert_eq!(cartridge.reads, 1);
    }

    #[cfg(feature = "dev-interpreter")]
    #[test]
    fn public_mapped_bank_uses_injected_cartridge_memory_port() {
        let catalog = physical_lw_catalog();
        let mut bytes = vec![0; 0x100];
        let mut mem = Rdram::new(&mut bytes);
        let mut ctx = RecompContext::new();
        ctx.set_r32(4, 0xb000_0000u32 as i32);
        let mut cartridge = DynamicCartridgePort { reads: 0 };
        let mut no_mmio = NoMmio;
        let run = run_mapped_bank_with_memory_port(
            &catalog,
            ATTEMPT_BANK,
            GuestPc::new(0x8000_0040),
            InstructionBudget::new(1).unwrap(),
            &mut ctx,
            &mut mem,
            &mut MemoryPort::new(&mut no_mmio, &mut cartridge),
        )
        .unwrap();
        assert_eq!(run.instructions, 1);
        assert_eq!(ctx.r(2), 0xffff_ffff_89ab_cdef);
        assert_eq!(cartridge.reads, 1);
    }

    #[test]
    fn exact_dynamic_unit_uses_injected_cartridge_memory_port() {
        let mut bytes = vec![0; 0x100];
        put_word(&mut bytes, 0x40, 0x8c82_0000); // lw v0,0(a0)
        let mut mem = Rdram::new(&mut bytes);
        let mut ctx = RecompContext::new();
        ctx.set_r32(4, 0xb000_0000u32 as i32);
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let mut cartridge = DynamicCartridgePort { reads: 0 };
        let mut no_mmio = NoMmio;
        let run = catalog
            .activate_and_run_with_memory_port(
                ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_0040)),
                InstructionBudget::new(1).unwrap(),
                &mut ctx,
                &mut mem,
                &mut MemoryPort::new(&mut no_mmio, &mut cartridge),
                |_| false,
            )
            .unwrap();
        assert_eq!(run.run.instructions, 1);
        assert_eq!(ctx.r(2), 0xffff_ffff_89ab_cdef);
        assert_eq!(cartridge.reads, 1);
    }

    #[test]
    fn cached_l1_and_l2_dynamic_units_track_delay_slot_smc_and_a_b_a_reuse() {
        let mut bytes = vec![0; 0x100];
        let branch = 0x1000_0001; // beq zero, zero, +4
        let delay_a = 0x2442_0001; // addiu v0, v0, 1
        let delay_b = 0x2442_000a; // addiu v0, v0, 10
        put_word(&mut bytes, 0x40, branch);
        put_word(&mut bytes, 0x44, delay_a);
        let mut ctx = RecompContext::new();
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let entry = ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_0040));
        let budget = InstructionBudget::new(4).unwrap();

        let first = {
            let mut mem = Rdram::new(&mut bytes);
            catalog
                .activate_and_run_fast(entry, budget, &mut ctx, &mut mem, |_| false)
                .unwrap()
        };
        assert!(first.newly_admitted);
        assert_eq!(ctx.r(2), 1);

        let l1_hit = {
            let mut mem = Rdram::new(&mut bytes);
            catalog
                .activate_and_run_fast(entry, budget, &mut ctx, &mut mem, |_| false)
                .unwrap()
        };
        assert!(!l1_hit.newly_admitted);
        assert_eq!(l1_hit.unit_id, first.unit_id);
        assert_eq!(l1_hit.identity, first.identity);
        assert_eq!(ctx.r(2), 2);

        // Mutate only the delay slot in place (raw write bypassing write observers).
        put_word(&mut bytes, 0x44, delay_b);
        let mutated = {
            let mut mem = Rdram::new(&mut bytes);
            catalog
                .activate_and_run_fast(entry, budget, &mut ctx, &mut mem, |_| false)
                .unwrap()
        };
        assert!(mutated.newly_admitted);
        assert_ne!(mutated.unit_id, first.unit_id);
        assert_ne!(mutated.identity, first.identity);
        assert_eq!(ctx.r(2), 12);

        // Restore original delay slot: hits L2 without re-admitting.
        put_word(&mut bytes, 0x44, delay_a);
        let restored = {
            let mut mem = Rdram::new(&mut bytes);
            catalog
                .activate_and_run_fast(entry, budget, &mut ctx, &mut mem, |_| false)
                .unwrap()
        };
        assert!(!restored.newly_admitted);
        assert_eq!(restored.unit_id, first.unit_id);
        assert_eq!(restored.identity, first.identity);
        assert_eq!(ctx.r(2), 13);
        assert_eq!(catalog.admitted_len(), 2);
    }

    #[test]
    fn cached_l1_and_l2_hits_still_enforce_reserved_static_bank_collision() {
        let mut bytes = vec![0; (DYNAMIC_UNIT_L1_SLOTS * 4) + 0x100];
        let pa_a = 0x40usize;
        let pa_b = pa_a + (DYNAMIC_UNIT_L1_SLOTS * 4);
        put_word(&mut bytes, pa_a as u32, 0x2442_0001); // addiu v0, v0, 1
        put_word(&mut bytes, pa_b as u32, 0x2442_0002); // addiu v0, v0, 2
        let mut ctx = RecompContext::new();
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let entry_a = ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_0000 + pa_a as u32));
        let entry_b = ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_0000 + pa_b as u32));
        let budget = InstructionBudget::new(2).unwrap();

        let mut mem = Rdram::new(&mut bytes);
        let first_a = catalog
            .activate_and_run_fast(entry_a, budget, &mut ctx, &mut mem, |_| false)
            .unwrap();
        assert!(first_a.newly_admitted);

        // L1 hit must still trap when static reservation flags `first_a.entry.bank`.
        let err_l1 = catalog
            .activate_and_run_fast(entry_a, budget, &mut ctx, &mut mem, |bank| {
                bank == first_a.entry.bank
            })
            .unwrap_err();
        assert!(matches!(
            err_l1,
            DynamicMappedErrorV1::BankCollision {
                bank,
                reserved_by_static_program: true,
                ..
            } if bank == first_a.entry.bank
        ));

        // Evict L1 slot with `entry_b` (same L1 index), then verify L2 hit also traps.
        let first_b = catalog
            .activate_and_run_fast(entry_b, budget, &mut ctx, &mut mem, |_| false)
            .unwrap();
        assert!(first_b.newly_admitted);
        assert_ne!(first_b.unit_id, first_a.unit_id);

        let err_l2 = catalog
            .activate_and_run_fast(entry_a, budget, &mut ctx, &mut mem, |bank| {
                bank == first_a.entry.bank
            })
            .unwrap_err();
        assert!(matches!(
            err_l2,
            DynamicMappedErrorV1::BankCollision {
                bank,
                reserved_by_static_program: true,
                ..
            } if bank == first_a.entry.bank
        ));

        // Unreserved re-run hits L2 and restores `entry_a` cleanly.
        let second_a = catalog
            .activate_and_run_fast(entry_a, budget, &mut ctx, &mut mem, |_| false)
            .unwrap();
        assert!(!second_a.newly_admitted);
        assert_eq!(second_a.unit_id, first_a.unit_id);
        assert_eq!(ctx.r(2), 4);
    }

    #[cfg(feature = "dynamic-mapped-runtime")]
    #[test]
    fn basic_block_stepping_matches_single_instruction_stepping_bit_identically() {
        // 8-instruction straight-line + loop program in KSEG0 0x8000_2000:
        //   0x00: addiu r2, r0, 0
        //   0x04: addiu r3, r0, 20
        //   0x08: addiu r4, r0, 5
        // loop (0x0c):
        //   0x0c: addu  r2, r2, r4
        //   0x10: addiu r4, r4, 1
        //   0x14: addiu r3, r3, -1
        //   0x18: bne   r3, r0, -4   (branch back to 0x0c)
        //   0x1c: nop                (delay slot)
        //   0x20: addiu r5, r2, 7
        let program: &[u32] = &[
            0x2402_0000, // addiu r2, r0, 0
            0x2403_0014, // addiu r3, r0, 20
            0x2404_0005, // addiu r4, r0, 5
            0x0044_1021, // addu  r2, r2, r4
            0x2484_0001, // addiu r4, r4, 1
            0x2463_ffff, // addiu r3, r3, -1
            0x1460_fffc, // bne   r3, r0, -4 -> 0x0c
            0x0000_0000, // nop
            0x2445_0007, // addiu r5, r2, 7
        ];

        let mut storage_single = vec![0u8; 0x8000];
        let mut storage_bb = vec![0u8; 0x8000];
        {
            let mut m1 = Rdram::new(&mut storage_single);
            let mut m2 = Rdram::new(&mut storage_bb);
            for (i, &w) in program.iter().enumerate() {
                let va = 0xffff_ffff_8000_2000u64 + (i as u64) * 4;
                m1.store_w(va, w);
                m2.store_w(va, w);
            }
        }

        let mut mem_single = Rdram::new(&mut storage_single);
        let mut mem_bb = Rdram::new(&mut storage_bb);
        let mut ctx_single = RecompContext::default();
        let mut ctx_bb = RecompContext::default();
        let mut cat_single = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let mut cat_bb = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();

        let start_pc = GuestPc::new(0x8000_2000);
        let end_pc = GuestPc::new(0x8000_2024);
        let budget = InstructionBudget::new(64).unwrap();

        // 1-instruction reference run.
        let mut pc1 = start_pc;
        let mut turns_single = 0usize;
        let mut total_single = 0u32;
        while pc1 != end_pc {
            let run = cat_single
                .activate_and_run_fast(
                    ExecutionKey::new(BankId::new(1), pc1),
                    budget,
                    &mut ctx_single,
                    &mut mem_single,
                    |_| false,
                )
                .unwrap();
            turns_single += 1;
            total_single += run.run.instructions;
            pc1 = match run.run.exit {
                BlockExit::ResolveTransfer { target_pc, .. } => target_pc,
                BlockExit::Transfer(key) => key.pc,
                other => panic!("unexpected single-step exit: {other:?}"),
            };
        }

        // Basic-block run.
        let mut pc2 = start_pc;
        let mut turns_bb = 0usize;
        let mut total_bb = 0u32;
        while pc2 != end_pc {
            let run = cat_bb
                .activate_and_run_basic_block_fast(
                    ExecutionKey::new(BankId::new(1), pc2),
                    budget,
                    &mut ctx_bb,
                    &mut mem_bb,
                    |va| va == GuestVAddr::from_guest_pc(end_pc),
                    |_| false,
                )
                .unwrap();
            turns_bb += 1;
            total_bb += run.run.instructions;
            pc2 = match run.run.exit {
                BlockExit::ResolveTransfer { target_pc, .. } => target_pc,
                BlockExit::Transfer(key) => key.pc,
                other => panic!("unexpected basic-block exit: {other:?}"),
            };
        }

        assert_eq!(total_bb, total_single);
        assert!(
            turns_bb * 3 <= turns_single,
            "basic-block stepping must drastically cut dispatch turns ({turns_bb} vs {turns_single})"
        );
        for reg in 0..32 {
            assert_eq!(ctx_bb.r(reg), ctx_single.r(reg), "GPR r{reg} mismatch");
        }
        assert_eq!(storage_bb, storage_single);
    }

    #[cfg(feature = "dynamic-mapped-runtime")]
    fn run_at_revision(
        catalog: &mut DynamicMappedUnitCatalogV1,
        pc: u32,
        revision: u64,
        static_entry: Option<u32>,
        ctx: &mut RecompContext,
        mem: &mut Rdram<'_>,
    ) -> u32 {
        let view = catalog
            .activate_and_run_basic_block_view_at_revision(
                ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(pc)),
                InstructionBudget::new(16).unwrap(),
                ctx,
                mem,
                StaticCatalogRevision::new(revision),
                |va| Some(va.get()) == static_entry,
                |_| false,
            )
            .unwrap();
        view.run.instructions
    }

    #[test]
    fn revalidate_short_end_without_readmitting_unchanged_prefixes() {
        use crate::dynamic_store::{take_dynamic_readmissions, DynamicReadmissions};
        let mut bytes = vec![0; 0x4000];
        put_word(&mut bytes, 0x20fc, 0x0800_0800);
        let mut mem = Rdram::new(&mut bytes);
        let mut ctx = RecompContext::new();
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let mut run = |revision, stop, mem: &mut Rdram<'_>| {
            let block = catalog
                .activate_and_run_basic_block_view_at_revision(
                    ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_2000)),
                    InstructionBudget::new(64).unwrap(),
                    &mut ctx,
                    mem,
                    StaticCatalogRevision::new(revision),
                    |va| stop && va.get() == 0x8000_20fc,
                    |_| false,
                )
                .unwrap();
            block.run.instructions
        };
        take_dynamic_readmissions();
        for revision in [1, 1, 2] {
            assert_eq!(run(revision, true, &mut mem), 63);
        }
        assert_eq!(take_dynamic_readmissions(), DynamicReadmissions::default());

        // Removing the stop leaves the same 63-word key, now dependent on
        // the excluded branch. L2 reuse must update the end proof as well.
        for _ in 0..2 {
            assert_eq!(run(3, false, &mut mem), 63);
        }
        mem.store_w(0xffff_ffff_8000_2f00, 7);
        assert_eq!(run(3, false, &mut mem), 63);
        mem.store_w(0xffff_ffff_8000_20fc, 0);
        assert_eq!(run(3, false, &mut mem), 64);
        assert_eq!(
            take_dynamic_readmissions(),
            DynamicReadmissions {
                static_entry: 1,
                excluded_pair: 1,
                ..Default::default()
            }
        );
        assert_eq!(take_dynamic_readmissions(), DynamicReadmissions::default());
    }

    #[test]
    fn unavailable_ends_that_still_hold_are_reused() {
        use crate::dynamic_store::take_dynamic_readmissions;
        let mut bytes = vec![0; 0x7ff8];
        put_word(&mut bytes, 0x2ff8, 0x8fa8_0000); // lw t0, 0(sp)
        put_word(&mut bytes, 0x2ffc, 0x1100_0001); // beq t0, zero, +1
        let mut mem = Rdram::new(&mut bytes);
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        take_dynamic_readmissions();
        for i in 0..10 {
            // The delay page is unmapped. The second block runs out of backing.
            for (pc, expected) in [(0x2ff8, 1), (0x8000_7ff0, 2)] {
                let mut ctx = RecompContext::new();
                ctx.initialize_invalid_tlb_entries();
                ctx.tlb_entries.write(
                    0,
                    TlbEntryRaw {
                        page_mask: 0,
                        entry_hi: 0x2000,
                        entry_lo0: entry_lo(0x2000, true),
                        entry_lo1: entry_lo(0, false),
                    },
                );
                ctx.set_r(29, 0xffff_ffff_8000_1000);
                if i % 3 == 0 {
                    crate::note_external_rdram_writer();
                }
                assert_eq!(
                    run_at_revision(&mut catalog, pc, i / 4, None, &mut ctx, &mut mem),
                    expected
                );
            }
        }
        assert_eq!(take_dynamic_readmissions(), Default::default());
    }

    #[test]
    fn readmissions_exclude_l1_collisions_but_count_same_entry_rejections() {
        use crate::dynamic_store::{
            take_dynamic_readmissions, DynamicReadmissions, DYNAMIC_BLOCK_L1_SLOTS,
        };
        let a = 0x2000;
        let b = a + 4 * DYNAMIC_BLOCK_L1_SLOTS as u32;
        assert_eq!(
            PhysicalWordAddr::try_new(a).unwrap().l1_slot(),
            PhysicalWordAddr::try_new(b).unwrap().l1_slot()
        );
        let mut bytes = vec![0; b as usize + 16];
        put_straight_block(&mut bytes, a, 0);
        put_straight_block(&mut bytes, b, 0);
        let mut mem = Rdram::new(&mut bytes);
        let mut ctx = RecompContext::new();
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let mut run = |pa, mem: &mut Rdram<'_>| {
            let pc = 0x8000_0000 | pa;
            assert_eq!(run_at_revision(&mut catalog, pc, 1, None, &mut ctx, mem), 4);
            ctx.r_u32(2)
        };
        take_dynamic_readmissions();
        for pa in [a, b, a] {
            assert_eq!(run(pa, &mut mem), 1);
        }
        assert_eq!(take_dynamic_readmissions(), DynamicReadmissions::default());

        mem.store_w(0xffff_ffff_8000_2004, ADDIU_V0_99);
        assert_eq!(run(a, &mut mem), 99);
        assert_eq!(
            take_dynamic_readmissions(),
            DynamicReadmissions {
                included_pair: 1,
                ..Default::default()
            }
        );
    }

    const ADDIU_V0_1: u32 = 0x2402_0001;
    const ADDIU_V0_99: u32 = 0x2402_0063;

    /// Two straight words, then a `jr ra` pair.
    fn put_straight_block(bytes: &mut [u8], physical: u32, first: u32) {
        put_word(bytes, physical, first);
        put_word(bytes, physical + 4, ADDIU_V0_1);
        put_word(bytes, physical + 8, 0x03e0_0008);
        put_word(bytes, physical + 12, 0);
    }

    #[test]
    fn perf_only_new_admissions_charge_translation() {
        let mut bytes = vec![0; 0x4000];
        put_straight_block(&mut bytes, 0x2000, 0);
        let mut mem = Rdram::new(&mut bytes);
        let mut ctx = RecompContext::new();
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        measure_block_admissions(true);
        let mut execute = |mem: &mut Rdram<'_>| {
            run_at_revision(&mut catalog, 0x8000_2000, 0, None, &mut ctx, mem);
            block_admissions().unwrap()
        };
        let first = execute(&mut mem);
        assert_eq!(first.0, 1);
        assert_eq!(execute(&mut mem), first);
        mem.store_w(0xffff_ffff_8000_2004, ADDIU_V0_99);
        let second = execute(&mut mem);
        assert_eq!(second.0, 2);
        // Restore the original words. L1 points at the second block but
        // the first is still admitted and can be promoted by key.
        mem.store_w(0xffff_ffff_8000_2004, ADDIU_V0_1);
        assert_eq!(execute(&mut mem), second);
        measure_block_admissions(false);
    }

    #[test]
    fn register_delay_slot_runs_once_after_the_full_width_comparison() {
        let mut bytes = vec![0; 0x2000];
        put_word(&mut bytes, 0x1000, 0x1040_0002); // beq v0, zero, +2
        put_word(&mut bytes, 0x1004, 0x2442_0001); // addiu v0, v0, 1
        let mut mem = Rdram::new(&mut bytes);
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let entry = ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_1000));
        for (value, target) in [(0, 0x8000_100c), (1 << 32, 0x8000_1008)] {
            let mut ctx = RecompContext::new();
            let mut reference = RecompContext::new();
            reference.advance_cop0_random(2);
            ctx.set_r(2, value);
            let run = catalog
                .activate_and_run_basic_block_view_at_revision(
                    entry,
                    InstructionBudget::new(2).unwrap(),
                    &mut ctx,
                    &mut mem,
                    StaticCatalogRevision::new(0),
                    |_| false,
                    |_| false,
                )
                .unwrap()
                .run;
            assert_eq!(run.instructions, 2);
            assert_eq!(ctx.r(2), 1);
            assert_eq!(ctx.cop0_random(), reference.cop0_random());
            assert!(matches!(
                run.exit,
                BlockExit::ResolveTransfer { target_pc, .. } if target_pc.get() == target
            ));
        }
    }

    #[test]
    fn checked_kernel_access_matches_the_injected_port_path() {
        use crate::cpi;
        let words = [
            0xdc88_0000, // ld t0,0(a0)
            0xfc88_0010, // sd t0,16(a0)
            0x8c89_0004, // lw t1,4(a0)
            0xac89_0018, // sw t1,24(a0)
            0x1000_0001,
            0,
        ];
        let run = |direct: bool, base: u64, status: u32, budget: u32| {
            let mut storage = vec![0; 0x5000];
            for (i, word) in words.into_iter().enumerate() {
                put_word(&mut storage, 0x2000 + i as u32 * 4, word);
            }
            put_word(&mut storage, 0x3000, 0x1234_5678);
            put_word(&mut storage, 0x3004, 0x8765_4321);
            let mut mem = Rdram::new(&mut storage);
            let mut ctx = RecompContext::new();
            ctx.set_r(4, base);
            ctx.cop0_status = status;
            let entry = ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_2000));
            let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
            let budget = InstructionBudget::new(budget).unwrap();
            let mut turns = Vec::new();
            crate::take_mmio_stall_cycles();
            cpi::reset_caches();
            for _ in 0..2 {
                let run = if direct {
                    catalog
                        .activate_and_run_basic_block_view_at_revision(
                            entry,
                            budget,
                            &mut ctx,
                            &mut mem,
                            StaticCatalogRevision::new(1),
                            |_| false,
                            |_| false,
                        )
                        .unwrap()
                        .run
                } else {
                    catalog
                        .activate_and_run_basic_block_fast_with_memory_port(
                            entry,
                            budget,
                            &mut ctx,
                            &mut mem,
                            &mut MemoryPort::mmio_only(&mut NoMmio),
                            |_| false,
                            |_| false,
                        )
                        .unwrap()
                        .run
                };
                turns.push((
                    run,
                    ctx.evidence_snapshot_v1(),
                    mem.as_slice().to_vec(),
                    cpi::icache_tags(),
                    cpi::dcache_tags(),
                    crate::take_mmio_stall_cycles(),
                ));
            }
            turns
        };
        for status in [0, 1 << 7] {
            for base in [
                0xffff_ffff_8000_3000,
                0xffff_ffff_a000_3000,
                0xffff_ffff_8000_3004,
            ] {
                for budget in 1..=6 {
                    assert!(
                        run(true, base, status, budget) == run(false, base, status, budget),
                        "base={base:#x} status={status:#x} budget={budget}"
                    );
                }
            }
        }
    }

    #[test]
    fn direct_reuse_requires_a_current_single_page_kernel_fetch() {
        let mut bytes = vec![0; 0x4000];
        put_straight_block(&mut bytes, 0x2000, 0);
        put_word(&mut bytes, 0xffc, 0x1000_0001); // beq zero, zero, +1
        let mut mem = Rdram::new(&mut bytes);
        let mut ctx = RecompContext::new();
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let pc = 0x8000_2000;
        let pair = 0x8000_0ffc;
        run_at_revision(&mut catalog, pc, 7, None, &mut ctx, &mut mem);
        run_at_revision(&mut catalog, pair, 7, None, &mut ctx, &mut mem);
        let mut hit = |pc, revision, ctx: &RecompContext, mem: &Rdram<'_>| {
            let entry = ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(pc));
            catalog
                .proven_direct_block(
                    entry,
                    StaticCatalogRevision::new(revision),
                    ctx,
                    mem,
                    &mut |_| false,
                )
                .is_some()
        };
        assert!(hit(pc, 7, &ctx, &mem));
        assert!(!hit(pair, 7, &ctx, &mem));
        assert!(!hit(pc, 8, &ctx, &mem));
        assert!(!hit(0xa000_2000, 7, &ctx, &mem));
        for status in [1 << 7, (2 << 3) | 2, (1 << 3) | 4] {
            ctx.cop0_status = status;
            assert_eq!(
                ctx.translate_instruction_address(GuestPc::new(pc).sign_extended())
                    .unwrap()
                    .get(),
                0x2000
            );
            crate::note_external_rdram_writer();
            assert!(hit(pc, 7, &ctx, &mem));
        }
        ctx.cop0_status = 2 << 3;
        assert!(!hit(pc, 7, &ctx, &mem));
        ctx.cop0_status = 0;
        mem.store_w(0xffff_ffff_8000_3000, 1);
        assert!(hit(pc, 7, &ctx, &mem));
        mem.store_w(0xffff_ffff_8000_2004, ADDIU_V0_99);
        assert!(!hit(pc, 7, &ctx, &mem));
    }

    #[test]
    fn verified_block_is_rechecked_after_a_declared_or_borrowed_write() {
        let mut bytes = vec![0; 0x4000];
        put_straight_block(&mut bytes, 0x2000, 0);
        let mut mem = Rdram::new(&mut bytes);
        let mut ctx = RecompContext::new();
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let mut run = |ctx: &mut RecompContext, mem: &mut Rdram<'_>| {
            run_at_revision(&mut catalog, 0x8000_2000, 0, None, ctx, mem);
            ctx.r_u32(2)
        };
        for _ in 0..3 {
            assert_eq!(run(&mut ctx, &mut mem), 1);
        }
        mem.store_w(0xffff_ffff_8000_2004, ADDIU_V0_99);
        assert_eq!(run(&mut ctx, &mut mem), 99);
        assert_eq!(run(&mut ctx, &mut mem), 99);
        put_word(mem.as_mut_slice(), 0x2004, ADDIU_V0_1);
        assert_eq!(run(&mut ctx, &mut mem), 1);
    }

    /// Both views exist before the first run, so no write or new view separates
    /// A's verification from B's lookup. Their first words match; the rest do not.
    #[test]
    fn verified_block_is_rechecked_in_another_backing_view() {
        let (mut bytes_a, mut bytes_b) = (vec![0; 0x4000], vec![0; 0x4000]);
        put_straight_block(&mut bytes_a, 0x2000, 0);
        put_straight_block(&mut bytes_b, 0x2000, 0);
        put_word(&mut bytes_b, 0x2004, ADDIU_V0_99);
        let mut a = Rdram::new(&mut bytes_a);
        let mut b = Rdram::new(&mut bytes_b);
        let mut ctx = RecompContext::new();
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let mut run = |mem: &mut Rdram<'_>| {
            run_at_revision(&mut catalog, 0x8000_2000, 0, None, &mut ctx, mem);
            ctx.r_u32(2)
        };
        assert_eq!(run(&mut a), 1);
        assert_eq!(run(&mut a), 1);
        assert_eq!(run(&mut b), 99);
        assert_eq!(run(&mut b), 99);
        assert_eq!(run(&mut a), 1);
    }

    #[test]
    fn verified_block_is_rechecked_at_a_new_revision_or_entry_alias() {
        let mut bytes = vec![0; 0x4000];
        put_straight_block(&mut bytes, 0x2000, 0);
        put_straight_block(&mut bytes, 0x3000, 0);
        let mut mem = Rdram::new(&mut bytes);
        let mut ctx = RecompContext::new();
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let mut run = |pc, revision, static_entry| {
            run_at_revision(&mut catalog, pc, revision, static_entry, &mut ctx, &mut mem)
        };
        assert_eq!(run(0x8000_2000, 0, None), 4);
        assert_eq!(run(0x8000_2000, 0, None), 4);
        // A static entry now owns the second word, at the KSEG1 alias only.
        assert_eq!(run(0xa000_2000, 0, Some(0xa000_2004)), 1);

        assert_eq!(run(0x8000_3000, 0, None), 4);
        assert_eq!(run(0x8000_3000, 0, None), 4);
        assert_eq!(run(0x8000_3000, 1, Some(0x8000_3004)), 1);
    }

    #[test]
    fn basic_block_stepping_detects_in_block_smc_and_respects_stop_before_pc() {
        // Self-modifying block at 0x8000_2000:
        //   0x00: sw r3, 0(r4)    (overwrites instruction at 0x04 with `addiu r2, r0, 99`!)
        //   0x04: addiu r2, r0, 1 (original word; must NOT execute after sw overwrote it!)
        let orig_next = 0x2402_0001u32; // addiu r2, r0, 1
        let patched_next = 0x2402_0063u32; // addiu r2, r0, 99
        let sw_r3_0_r4 = 0xac83_0000u32;

        let mut storage = vec![0u8; 0x8000];
        {
            let mut m = Rdram::new(&mut storage);
            m.store_w(0xffff_ffff_8000_2000, sw_r3_0_r4);
            m.store_w(0xffff_ffff_8000_2004, orig_next);
        }
        let mut mem = Rdram::new(&mut storage);
        let mut ctx = RecompContext::default();
        ctx.set_r(3, u64::from(patched_next));
        ctx.set_r(4, 0xffff_ffff_8000_2004u64);

        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let budget = InstructionBudget::new(16).unwrap();

        // First turn executes sw (1 instruction), detects SMC on 0x04, and exits to 0x8000_2004.
        let r1 = catalog
            .activate_and_run_basic_block_fast(
                ExecutionKey::new(BankId::new(1), GuestPc::new(0x8000_2000)),
                budget,
                &mut ctx,
                &mut mem,
                |_| false,
                |_| false,
            )
            .unwrap();
        assert_eq!(r1.run.instructions, 1);
        assert_eq!(
            r1.run.exit,
            BlockExit::ResolveTransfer {
                source_bank: r1.entry.bank,
                target_pc: GuestPc::new(0x8000_2004),
            }
        );

        // Second turn executes the newly written instruction at 0x8000_2004 -> r2 == 99!
        let r2 = catalog
            .activate_and_run_basic_block_fast(
                ExecutionKey::new(BankId::new(1), GuestPc::new(0x8000_2004)),
                budget,
                &mut ctx,
                &mut mem,
                |va| va == GuestVAddr::new(0x8000_2008),
                |_| false,
            )
            .unwrap();
        assert_eq!(r2.run.instructions, 1);
        assert_eq!(ctx.r(2), 99);

        // `stop_before_pc` must prevent a block from swallowing a static entry at 0x8000_3004.
        mem.store_w(0xffff_ffff_8000_3000, 0x2405_0001); // addiu r5, r0, 1
        mem.store_w(0xffff_ffff_8000_3004, 0x2405_0002); // addiu r5, r0, 2
        let r3 = catalog
            .activate_and_run_basic_block_fast(
                ExecutionKey::new(BankId::new(1), GuestPc::new(0x8000_3000)),
                budget,
                &mut ctx,
                &mut mem,
                |va| va == GuestVAddr::new(0x8000_3004),
                |_| false,
            )
            .unwrap();
        assert_eq!(r3.run.instructions, 1);
        assert_eq!(ctx.r(5), 1);

        // Warm L1 `stop_before_pc` check: warm a 2-instruction block at 0x8000_3100,
        // then activate a static boundary at 0x8000_3104; L1 reuse must truncate!
        mem.store_w(0xffff_ffff_8000_3100, 0x2406_0001); // addiu r6, r0, 1
        mem.store_w(0xffff_ffff_8000_3104, 0x2406_0002); // addiu r6, r0, 2
        let warm = catalog
            .activate_and_run_basic_block_fast(
                ExecutionKey::new(BankId::new(1), GuestPc::new(0x8000_3100)),
                budget,
                &mut ctx,
                &mut mem,
                |va| va == GuestVAddr::new(0x8000_3108),
                |_| false,
            )
            .unwrap();
        assert_eq!(warm.run.instructions, 2);
        assert_eq!(ctx.r(6), 2);
        ctx.set_r(6, 0);
        let truncated = catalog
            .activate_and_run_basic_block_fast(
                ExecutionKey::new(BankId::new(1), GuestPc::new(0x8000_3100)),
                budget,
                &mut ctx,
                &mut mem,
                |va| va == GuestVAddr::new(0x8000_3104),
                |_| false,
            )
            .unwrap();
        assert_eq!(truncated.run.instructions, 1);
        assert_eq!(ctx.r(6), 1);
    }

    #[cfg(feature = "dynamic-mapped-runtime")]
    #[test]
    fn basic_block_detects_pc_plus_8_and_nonadjacent_delay_slot_smc() {
        let mut storage = vec![0u8; 0x8000];
        let mut mem = Rdram::new(&mut storage);
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let budget = InstructionBudget::new(16).unwrap();

        // Case 1: PC+8 SMC (sw r3, 0(r4) -> nop -> addiu r2, r0, 1 patched to 77).
        let patched = 0x2402_004du32; // addiu r2, r0, 77
        mem.store_w(0xffff_ffff_8000_2000, 0xac83_0000); // sw r3, 0(r4)
        mem.store_w(0xffff_ffff_8000_2004, 0x0000_0000); // nop
        mem.store_w(0xffff_ffff_8000_2008, 0x2402_0001); // addiu r2, r0, 1 (stale)
        let mut ctx = RecompContext::default();
        ctx.set_r(3, u64::from(patched));
        ctx.set_r(4, 0xffff_ffff_8000_2008u64);
        let r1 = catalog
            .activate_and_run_basic_block_fast(
                ExecutionKey::new(BankId::new(1), GuestPc::new(0x8000_2000)),
                budget,
                &mut ctx,
                &mut mem,
                |va| va == GuestVAddr::new(0x8000_200c),
                |_| false,
            )
            .unwrap();
        assert_eq!(r1.run.instructions, 1);
        let r2 = catalog
            .activate_and_run_basic_block_fast(
                ExecutionKey::new(BankId::new(1), GuestPc::new(0x8000_2004)),
                budget,
                &mut ctx,
                &mut mem,
                |va| va == GuestVAddr::new(0x8000_200c),
                |_| false,
            )
            .unwrap();
        assert_eq!(r2.run.instructions, 2);
        assert_eq!(ctx.r(2), 77);

        // Case 2: Non-adjacent delay-slot SMC (sw -> beq r0,r0,+1 -> delay patched to 88).
        let patched_delay = 0x2405_0058u32; // addiu r5, r0, 88
        mem.store_w(0xffff_ffff_8000_2100, 0xac83_0000); // sw r3, 0(r4)
        mem.store_w(0xffff_ffff_8000_2104, 0x1000_0001); // beq r0, r0, +1 -> 0x210c
        mem.store_w(0xffff_ffff_8000_2108, 0x2405_0001); // delay slot (stale)
        let mut ctx2 = RecompContext::default();
        ctx2.set_r(3, u64::from(patched_delay));
        ctx2.set_r(4, 0xffff_ffff_8000_2108u64);
        let s1 = catalog
            .activate_and_run_basic_block_fast(
                ExecutionKey::new(BankId::new(1), GuestPc::new(0x8000_2100)),
                budget,
                &mut ctx2,
                &mut mem,
                |_| false,
                |_| false,
            )
            .unwrap();
        assert_eq!(s1.run.instructions, 1);
        let s2 = catalog
            .activate_and_run_basic_block_fast(
                ExecutionKey::new(BankId::new(1), GuestPc::new(0x8000_2104)),
                budget,
                &mut ctx2,
                &mut mem,
                |_| false,
                |_| false,
            )
            .unwrap();
        assert_eq!(s2.run.instructions, 2);
        assert_eq!(ctx2.r(5), 88);
    }

    #[test]
    fn a_dynamic_block_charges_its_documented_cpu_stalls() {
        const LW_T0_0_SP: u32 = 0x8FA8_0000;
        const ADDU_T1_T0_T0: u32 = 0x0108_4821;
        const MULT_T0_T1: u32 = 0x0109_0018;
        let mut storage = vec![0u8; 0x8000];
        // CACHE Hit_Invalidate (I), 0(t2), at 0x3000.
        const CACHE_HIT_INVALIDATE_I_T2: u32 = 0xBD50_0000;
        for (k, word) in [LW_T0_0_SP, ADDU_T1_T0_T0, MULT_T0_T1, 0].into_iter().enumerate() {
            put_word(&mut storage, 0x2000 + 4 * k as u32, word);
        }
        for (k, word) in [CACHE_HIT_INVALIDATE_I_T2, 0, 0, 0].into_iter().enumerate() {
            put_word(&mut storage, 0x3000 + 4 * k as u32, word);
        }
        let mut mem = Rdram::new(&mut storage);
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let mut ctx = RecompContext::default();
        ctx.set_r(29, 0xffff_ffff_8000_0100);
        ctx.set_r(10, 0xffff_ffff_8000_2000);
        let mut run_at = |pc: u32| {
            let entry = ExecutionKey::new(BankId::new(1), GuestPc::new(pc));
            let run = catalog
                .activate_and_run_basic_block_view(
                    entry,
                    InstructionBudget::new(128).unwrap(),
                    &mut ctx,
                    &mut mem,
                    |va| va.get() == pc + 16,
                    |_| false,
                )
                .unwrap()
                .run;
            assert!(run.instructions > 0);
            crate::take_mmio_stall_cycles()
        };
        crate::cpi::reset_caches();
        // Load-use interlock 1, MULT 4 extra (UM p.110, Table 3-12).
        let static_stall = 1 + 4;
        assert_eq!(
            run_at(0x8000_2000),
            crate::cpi::ICACHE_MISS_CYCLES + crate::cpi::DCACHE_MISS_CYCLES + static_stall
        );
        assert_eq!(run_at(0x8000_2000), static_stall);
        // osInvalICache's Hit_Invalidate makes the next fetch of the line miss.
        assert_eq!(run_at(0x8000_3000), crate::cpi::ICACHE_MISS_CYCLES);
        assert_eq!(run_at(0x8000_2000), crate::cpi::ICACHE_MISS_CYCLES + static_stall);
        assert_eq!(
            run_at(0xA000_2000),
            4 * crate::cpi::UNCACHED_FETCH_EXTRA_CYCLES + static_stall
        );
    }

    /// The guest pays for the first fetch from a page, however often the host
    /// translated it before.
    #[test]
    fn a_remembered_page_costs_the_guest_nothing() {
        const PC: u32 = 0x0040_2000;
        let mut storage = vec![0u8; 0x8000];
        // lw t0, 0(sp); addu t1, t0, t0; mult t0, t1; nop
        for (k, word) in [0x8FA8_0000, 0x0108_4821, 0x0109_0018, 0]
            .into_iter()
            .enumerate()
        {
            put_word(&mut storage, 0x2000 + 4 * k as u32, word);
        }
        let mut mem = Rdram::new(&mut storage);
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let mut ctx = RecompContext::new();
        ctx.initialize_invalid_tlb_entries();
        ctx.tlb_entries.write(
            0,
            TlbEntryRaw {
                page_mask: 0,
                entry_hi: u64::from(PC),
                entry_lo0: entry_lo(0x2000, true),
                entry_lo1: entry_lo(0x3000, true),
            },
        );
        ctx.set_r(29, 0xffff_ffff_8000_0100);
        crate::cpi::reset_caches();
        crate::take_mmio_stall_cycles();
        let state = |ctx: &RecompContext| {
            (
                ctx.evidence_snapshot_v1(),
                crate::cpi::icache_tags().to_vec(),
                crate::mmio_stall_cycles(),
            )
        };
        let before = state(&ctx);
        for _ in 0..2 {
            let found = ctx.translate_instruction_address_diagnostic_v1(PC).unwrap();
            assert_eq!(found.get(), 0x2000);
        }
        let found = ctx.translate_instruction_address(u64::from(PC)).unwrap();
        assert_eq!(found.get(), 0x2000);
        assert_eq!(before.2, 0);
        assert!(state(&ctx) == before, "a translation is no guest event");

        let static_stall = 1 + 4;
        for miss in [crate::cpi::ICACHE_MISS_CYCLES + crate::cpi::DCACHE_MISS_CYCLES, 0] {
            let block = catalog
                .activate_and_run_basic_block_view(
                    ExecutionKey::new(BankId::new(1), GuestPc::new(PC)),
                    InstructionBudget::new(128).unwrap(),
                    &mut ctx,
                    &mut mem,
                    |va| va.get() == PC + 16,
                    |_| false,
                )
                .unwrap();
            assert_eq!(block.run.instructions, 4);
            assert_eq!(crate::take_mmio_stall_cycles(), miss + static_stall);
        }
    }

    #[cfg(feature = "dynamic-mapped-runtime")]
    #[test]
    fn dynamic_dispatch_result_does_not_carry_a_full_identity_array() {
        let mut storage = vec![0u8; 0x8000];
        let mut mem = Rdram::new(&mut storage);
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let mut ctx = RecompContext::default();
        let entry = ExecutionKey::new(BankId::new(1), GuestPc::new(0x8000_2000));
        for len in [MAX_DYNAMIC_BLOCK_INSTRUCTIONS, 2, 1] {
            let result = catalog
                .activate_and_run_basic_block_view(
                    entry,
                    InstructionBudget::new(128).unwrap(),
                    &mut ctx,
                    &mut mem,
                    |va| va.get() == 0x8000_2000 + 4 * len as u32,
                    |_| false,
                )
                .unwrap();
            assert_eq!(result.run.instructions, len as u32);
            let expected = (0..len)
                .map(|i| InstructionWordIdentity::new(result.entry.bank, 0x2000 + 4 * i as u32));
            assert!(result.instruction_identities().eq(expected));
            let owned = result.into_owned();
            assert_eq!(owned.instruction_slice().len(), len);
            assert!(owned.instructions[len..]
                .iter()
                .all(|word| *word == owned.instructions[0]));
            assert!(
                std::mem::size_of::<DynamicMappedBlockViewV1<'_>>()
                    < std::mem::size_of_val(&owned.instructions)
            );
        }
    }

    #[cfg(feature = "dynamic-mapped-runtime")]
    #[test]
    fn basic_block_kseg0_kseg1_aliases_share_one_slab_entry_and_one_instr_budget_checkpoints() {
        let mut storage = vec![0u8; 0x8000];
        let mut mem = Rdram::new(&mut storage);
        mem.store_w(0xffff_ffff_8000_2000, 0x2402_000a); // addiu r2, r0, 10
        mem.store_w(0xffff_ffff_8000_2004, 0x2442_0005); // addiu r2, r2, 5

        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let budget = InstructionBudget::new(16).unwrap();
        let mut ctx = RecompContext::default();

        // Execute via KSEG0 (0x8000_2000), then KSEG1 (0xA000_2000) of the SAME physical bytes.
        let r0 = catalog
            .activate_and_run_basic_block_fast(
                ExecutionKey::new(BankId::new(1), GuestPc::new(0x8000_2000)),
                budget,
                &mut ctx,
                &mut mem,
                |va| va == GuestVAddr::new(0x8000_2008),
                |_| false,
            )
            .unwrap();
        let r1 = catalog
            .activate_and_run_basic_block_fast(
                ExecutionKey::new(BankId::new(1), GuestPc::new(0xa000_2000)),
                budget,
                &mut ctx,
                &mut mem,
                |va| va == GuestVAddr::new(0xa000_2008),
                |_| false,
            )
            .unwrap();
        assert_eq!(r0.unit_index, r1.unit_index);
        assert_eq!(catalog.block_store.len(), 1);
        assert_eq!(ctx.r(2), 15);

        // One-instruction budget on a leading branch at end of mapped RDRAM (unmapped delay slot
        // at 0x8000_8000) must return Checkpoint(0) BEFORE attempting an over-budget delay fetch!
        mem.store_w(0xffff_ffff_8000_7ffc, 0x1000_ffff); // beq r0, r0, -1 (delay at unmapped 0x8000)
        let one_budget = InstructionBudget::new(1).unwrap();
        let cp = catalog
            .activate_and_run_basic_block_fast(
                ExecutionKey::new(BankId::new(1), GuestPc::new(0x8000_7ffc)),
                one_budget,
                &mut ctx,
                &mut mem,
                |_| false,
                |_| false,
            )
            .expect("1-instruction budget must checkpoint before unmapped delay fetch");
        assert_eq!(cp.run.instructions, 0);
        assert_eq!(cp.unit_index, None);
        assert_eq!(cp.disposition, AdmissionDisposition::UnadmittedCheckpoint);
        assert_eq!(
            cp.run.exit,
            BlockExit::Checkpoint(ExecutionKey::new(BankId::new(1), GuestPc::new(0x8000_7ffc)))
        );

        // Warm a cross-page TLB branch at 0x0000_2ffc (delay slot on page 0x3000),
        // then invalidate the delay page's TLB entry and re-run with budget=1:
        // warm L1 must NOT return the stale cached bank/slot; it must yield UnadmittedCheckpoint.
        let mut tlb_ctx = RecompContext::default();
        tlb_ctx.initialize_invalid_tlb_entries();
        // Map VPN 0x0000_2000 -> PA 0x2000 (even) and 0x0000_3000 -> PA 0x3000 (odd), both valid.
        tlb_ctx.tlb_entries.write(
            0,
            crate::runtime::TlbEntryRaw {
                page_mask: 0,
                entry_hi: 0x0000_2000,
                entry_lo0: ((0x2000u32 >> 12) << 6) | 0b11, // V=1, G=1
                entry_lo1: ((0x3000u32 >> 12) << 6) | 0b11, // V=1, G=1
            },
        );
        mem.store_w(0xffff_ffff_8000_2ffc, 0x1000_ffff); // beq r0, r0, -1 (delay at 0x3000)
        mem.store_w(0xffff_ffff_8000_3000, 0x0000_0000); // nop
        let warmed = catalog
            .activate_and_run_basic_block_fast(
                ExecutionKey::new(BankId::new(1), GuestPc::new(0x0000_2ffc)),
                budget,
                &mut tlb_ctx,
                &mut mem,
                |_| false,
                |_| false,
            )
            .unwrap();
        assert!(warmed.unit_index.is_some());
        assert_eq!(warmed.run.instructions, 2);

        // Now invalidate odd page (0x3000 -> V=0) and run with budget=1!
        let mut changed = tlb_ctx.tlb_entries[0];
        changed.entry_lo1 &= !(1 << 1);
        tlb_ctx.tlb_entries.write(0, changed);
        let invalidated = catalog
            .activate_and_run_basic_block_fast(
                ExecutionKey::new(BankId::new(1), GuestPc::new(0x0000_2ffc)),
                one_budget,
                &mut tlb_ctx,
                &mut mem,
                |_| false,
                |_| false,
            )
            .expect("invalidated cross-page delay under budget=1 must checkpoint cleanly");
        assert_eq!(invalidated.unit_index, None);
        assert_eq!(
            invalidated.disposition,
            AdmissionDisposition::UnadmittedCheckpoint
        );
        assert_eq!(invalidated.run.instructions, 0);
    }

    #[cfg(feature = "dynamic-mapped-runtime")]
    #[test]
    #[ignore = "manual release benchmark comparing 1-instruction vs basic-block dynamic stepping"]
    fn bench_dynamic_single_step_vs_basic_block() {
        // 16-instruction hot loop body (14 straight + bne + nop) run 5,000 iterations.
        let mut program = Vec::new();
        for _ in 0..13 {
            program.push(0x2442_0001u32); // addiu r2, r2, 1
        }
        program.push(0x2463_ffffu32); // addiu r3, r3, -1
        program.push(0x1460_fff1u32); // bne r3, r0, -15 -> 0x00
        program.push(0x0000_0000u32); // nop

        let mut storage = vec![0u8; 0x8000];
        {
            let mut m = Rdram::new(&mut storage);
            for (i, &w) in program.iter().enumerate() {
                m.store_w(0xffff_ffff_8000_2000u64 + (i as u64) * 4, w);
            }
        }
        let mut mem = Rdram::new(&mut storage);
        let start_pc = GuestPc::new(0x8000_2000);
        let end_pc = GuestPc::new(0x8000_2000 + (program.len() as u32) * 4);
        let budget = InstructionBudget::new(64).unwrap();

        // 1-instruction stepping
        let mut ctx1 = RecompContext::default();
        ctx1.set_r(3, 5_000);
        let mut cat1 = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let t0 = std::time::Instant::now();
        let mut pc = start_pc;
        while pc != end_pc {
            let run = cat1
                .activate_and_run_fast(
                    ExecutionKey::new(BankId::new(1), pc),
                    budget,
                    &mut ctx1,
                    &mut mem,
                    |_| false,
                )
                .unwrap();
            pc = match run.run.exit {
                BlockExit::ResolveTransfer { target_pc, .. } => target_pc,
                BlockExit::Transfer(k) => k.pc,
                other => panic!("{other:?}"),
            };
        }
        let d_single = t0.elapsed();

        // Basic-block stepping
        let mut ctx2 = RecompContext::default();
        ctx2.set_r(3, 5_000);
        let mut cat2 = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let t1 = std::time::Instant::now();
        let mut pc = start_pc;
        while pc != end_pc {
            let run = cat2
                .activate_and_run_basic_block_fast(
                    ExecutionKey::new(BankId::new(1), pc),
                    budget,
                    &mut ctx2,
                    &mut mem,
                    |va| va == GuestVAddr::from_guest_pc(end_pc),
                    |_| false,
                )
                .unwrap();
            pc = match run.run.exit {
                BlockExit::ResolveTransfer { target_pc, .. } => target_pc,
                BlockExit::Transfer(k) => k.pc,
                other => panic!("{other:?}"),
            };
        }
        let d_bb = t1.elapsed();

        assert_eq!(ctx1.r(2), ctx2.r(2));
        let speedup = d_single.as_secs_f64() / d_bb.as_secs_f64().max(1e-9);
        eprintln!(
            "Dynamic stepping bench (5000x16 instrs = 80k instrs): single={:.3} ms, basic_block={:.3} ms, speedup={speedup:.2}x",
            d_single.as_secs_f64() * 1000.0,
            d_bb.as_secs_f64() * 1000.0,
        );
    }

    #[test]
    fn verified_code_pages_reuses_unchanged_page_and_detects_external_edits() {
        let mut bytes = vec![0u8; 0x5000];
        // Two blocks on page 0x2000.
        put_word(&mut bytes, 0x2000, ADDIU_V0_1);
        put_word(&mut bytes, 0x2004, 0x1000_0001); // beq r0, r0, +1
        put_word(&mut bytes, 0x2008, 0x0000_0000); // nop
        put_word(&mut bytes, 0x2020, ADDIU_V0_99);
        put_word(&mut bytes, 0x2024, 0x1000_0001); // beq r0, r0, +1
        put_word(&mut bytes, 0x2028, 0x0000_0000); // nop
        // Block ending with an ExcludedPair whose excluded branch sits on the NEXT page (0x4000).
        // Fill 0x3fc0..0x4000 with 16 straight instructions (MAX_DYNAMIC_BLOCK_INSTRUCTIONS) or
        // fill 15 straight instructions from 0x3fc4..0x4000 + branch at 0x4000.
        // Wait: MAX_DYNAMIC_BLOCK_INSTRUCTIONS is 16, so 15 straight instrs at 0x3fc4..0x4000
        // stops at BlockEnd::Page. Instead place 15 straight instrs at 0x3000..0x303c + branch at 0x303c
        // (ExcludedPair on same page), and 15 straight instrs at 0x3fc4..0x4000 + branch at 0x4000.
        let excl_start = 0x3000u32;
        for i in 0..15u32 {
            put_word(&mut bytes, excl_start + i * 4, 0x2442_0001); // addiu v0, v0, 1
        }
        put_word(&mut bytes, excl_start + 15 * 4, 0x1000_0001); // excluded branch at +0x3c
        put_word(&mut bytes, excl_start + 16 * 4, 0x0000_0000);

        let mut mem = Rdram::new(&mut bytes);
        let mut ctx = RecompContext::new();
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let rev = StaticCatalogRevision::new(3);

        // Admit both blocks on page 0x2000 and the ExcludedPair block on page 0x3000.
        run_at_revision(&mut catalog, 0x8000_2000, 3, None, &mut ctx, &mut mem);
        run_at_revision(&mut catalog, 0x8000_2020, 3, None, &mut ctx, &mut mem);
        run_at_revision(&mut catalog, 0x8000_3000, 3, None, &mut ctx, &mut mem);

        // First external writer bump: first hit on page 0x2000 checks block words & arms pending_stamp.
        crate::note_external_rdram_writer();
        assert!(catalog
            .proven_direct_block(
                ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_2000)),
                rev,
                &ctx,
                &mem,
                &mut |_| false,
            )
            .is_some());
        // Second hit on page 0x2000 at the same stamp promotes the 4 KiB page snapshot.
        assert!(catalog
            .proven_direct_block(
                ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_2020)),
                rev,
                &ctx,
                &mem,
                &mut |_| false,
            )
            .is_some());
        // Third external writer bump without touching code: promotes again with unchanged snapshot
        // and lets blocks with matching page_content_gen reuse O(1).
        crate::note_external_rdram_writer();
        assert!(catalog
            .proven_direct_block(
                ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_2000)),
                rev,
                &ctx,
                &mem,
                &mut |_| false,
            )
            .is_some());
        assert!(catalog
            .proven_direct_block(
                ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_2020)),
                rev,
                &ctx,
                &mem,
                &mut |_| false,
            )
            .is_some());

        // Now silently overwrite code at 0x2020 via raw slice + note_external_rdram_writer.
        put_word(mem.as_mut_slice(), 0x2020, ADDIU_V0_1);
        crate::note_external_rdram_writer();
        // Touch 0x2000 first so 0x2000 still matches, then touch 0x2020 (2nd hit promotes snapshot,
        // detects page content changed, bumps content_gen, and rejects 0x2020!).
        assert!(catalog
            .proven_direct_block(
                ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_2000)),
                rev,
                &ctx,
                &mem,
                &mut |_| false,
            )
            .is_some());
        assert!(catalog
            .proven_direct_block(
                ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_2020)),
                rev,
                &ctx,
                &mem,
                &mut |_| false,
            )
            .is_none());

        // Mutating the ExcludedPair branch word at 0x303c must invalidate the 0x3000 block.
        put_word(mem.as_mut_slice(), excl_start + 15 * 4, 0x2442_0001);
        crate::note_external_rdram_writer();
        assert!(catalog
            .proven_direct_block(
                ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_3000)),
                rev,
                &ctx,
                &mem,
                &mut |_| false,
            )
            .is_none());
    }

    #[test]
    fn canonical_static_admission_shares_dynamic_sources_and_isolates_static_sources() {
        let mut bytes = vec![0u8; 0x4000];
        put_straight_block(&mut bytes, 0x2000, 0);
        let mut mem = Rdram::new(&mut bytes);
        let mut ctx = RecompContext::new();
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let rev = StaticCatalogRevision::new(11);
        let static_bank = BankId::new(77);
        let dyn_bank_a = BankId::new(1001);
        let dyn_bank_b = BankId::new(2002);

        // Admit from dynamic source bank A.
        catalog
            .activate_and_run_basic_block_view_at_revision(
                ExecutionKey::new(dyn_bank_a, GuestPc::new(0x8000_2000)),
                InstructionBudget::new(32).unwrap(),
                &mut ctx,
                &mut mem,
                rev,
                |_| false,
                |b| b == static_bank,
            )
            .unwrap();

        // A different dynamic source bank B hits the same canonical admission (static_source_bank = None).
        assert!(catalog
            .proven_direct_block(
                ExecutionKey::new(dyn_bank_b, GuestPc::new(0x8000_2000)),
                rev,
                &ctx,
                &mem,
                &mut |b| b == static_bank,
            )
            .is_some());

        // A static source bank MUST miss because its `stop_before_pc` boundaries can differ.
        assert!(catalog
            .proven_direct_block(
                ExecutionKey::new(static_bank, GuestPc::new(0x8000_2000)),
                rev,
                &ctx,
                &mem,
                &mut |b| b == static_bank,
            )
            .is_none());
    }

    #[test]
    fn direct_word_and_kseg_fast_paths_match_single_unit_under_kx_kernel_mode() {
        const STATUS_KX: u32 = 1 << 7;
        const STATUS_CU1: u32 = 1 << 29;
        // Exercise all 15 direct_word opcodes (SW, SD, SH, SB, SWC1, SDC1, LW, LWU, LD, LH, LHU, LB, LBU, LWC1, LDC1)
        // across KSEG0 (0x8000_3000) and KSEG1 (0xa000_3040) under STATUS_KX=1.
        let encode_i = |op: u32, rs: u32, rt: u32, imm: i16| -> u32 {
            (op << 26) | (rs << 21) | (rt << 16) | ((imm as u16) as u32)
        };
        let program = [
            // Stores to KSEG0 (base r10 = 0xffff_ffff_8000_3000)
            encode_i(0x2b, 10, 11, 0x00), // sw r11, 0(r10)
            encode_i(0x3f, 10, 12, 0x08), // sd r12, 8(r10)
            encode_i(0x29, 10, 13, 0x12), // sh r13, 0x12(r10)
            encode_i(0x28, 10, 14, 0x15), // sb r14, 0x15(r10)
            encode_i(0x39, 10, 4, 0x18),  // swc1 f4, 0x18(r10)
            encode_i(0x3d, 10, 6, 0x20),  // sdc1 f6, 0x20(r10)
            // Stores to KSEG1 (base r15 = 0xffff_ffff_a000_3040)
            encode_i(0x2b, 15, 11, 0x00), // sw r11, 0(r15)
            encode_i(0x29, 15, 13, 0x06), // sh r13, 6(r15)
            // Loads back from KSEG0 & KSEG1
            encode_i(0x23, 10, 16, 0x00), // lw r16, 0(r10)
            encode_i(0x27, 10, 17, 0x00), // lwu r17, 0(r10)
            encode_i(0x37, 10, 18, 0x08), // ld r18, 8(r10)
            encode_i(0x21, 10, 19, 0x12), // lh r19, 0x12(r10)
            encode_i(0x25, 10, 20, 0x12), // lhu r20, 0x12(r10)
            encode_i(0x20, 10, 21, 0x15), // lb r21, 0x15(r10)
            encode_i(0x24, 15, 22, 0x06), // lbu r22, 6(r15)
            encode_i(0x31, 10, 8, 0x18),  // lwc1 f8, 0x18(r10)
            // Second block
            encode_i(0x35, 10, 10, 0x20), // ldc1 f10, 0x20(r10)
            0x1000_0001u32,               // beq r0, r0, +1
            0x0000_0000u32,               // nop
        ];
        let mut storage_ref = vec![0u8; 0x6000];
        for (i, &w) in program.iter().enumerate() {
            put_word(&mut storage_ref, 0x2000 + (i as u32) * 4, w);
        }
        let mut storage_bb = storage_ref.clone();

        let make_ctx = || {
            let mut c = RecompContext::new();
            c.cop0_status = STATUS_KX | STATUS_CU1;
            c.set_r(10, 0xffff_ffff_8000_3000);
            c.set_r(11, 0xffff_ffff_8123_4567);
            c.set_r(12, 0x0123_4567_89ab_cdef);
            c.set_r(13, 0x0000_0000_0000_9abc);
            c.set_r(14, 0x0000_0000_0000_00fe);
            c.set_r(15, 0xffff_ffff_a000_3040);
            c.set_f_bits(4, 0x3f80_0000);
            c.set_d_transfer_bits(6, 0x4009_21fb_5444_2d18);
            c
        };

        let mut ctx_ref = make_ctx();
        let mut ctx_bb = make_ctx();
        let mut mem_ref = Rdram::new(&mut storage_ref);
        let mut mem_bb = Rdram::new(&mut storage_bb);
        let budget = InstructionBudget::new(64).unwrap();
        let end_pc = GuestPc::new(0x8000_2000 + (program.len() as u32) * 4);

        // Observe NonRdpWrite16 events on both runs to verify SH observer parity.
        thread_local! {
            static EVENTS: std::cell::RefCell<Vec<crate::GuestWriteEvent>> = Default::default();
        }
        fn record(event: crate::GuestWriteEvent) {
            EVENTS.with(|e| e.borrow_mut().push(event));
        }

        // Reference single-unit run
        crate::cpi::reset_caches();
        EVENTS.with(|e| e.borrow_mut().clear());
        let prev = crate::set_write_observer(Some(record));
        let mut cat_ref = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let mut pc = GuestPc::new(0x8000_2000);
        while pc != end_pc {
            let r = cat_ref
                .activate_and_run_fast(
                    ExecutionKey::new(ATTEMPT_BANK, pc),
                    budget,
                    &mut ctx_ref,
                    &mut mem_ref,
                    |_| false,
                )
                .unwrap();
            pc = match r.run.exit {
                BlockExit::ResolveTransfer { target_pc, .. } => target_pc,
                other => panic!("unexpected ref exit: {other:?}"),
            };
        }
        let ref_events = EVENTS.with(|e| e.borrow().clone());
        let ref_dcache = crate::cpi::dcache_tags();

        // Basic-block direct_word run
        crate::cpi::reset_caches();
        EVENTS.with(|e| e.borrow_mut().clear());
        let mut cat_bb = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let mut pc = GuestPc::new(0x8000_2000);
        while pc != end_pc {
            let r = cat_bb
                .activate_and_run_basic_block_view_at_revision(
                    ExecutionKey::new(ATTEMPT_BANK, pc),
                    budget,
                    &mut ctx_bb,
                    &mut mem_bb,
                    StaticCatalogRevision::new(1),
                    |_| false,
                    |_| false,
                )
                .unwrap();
            pc = match r.run.exit {
                BlockExit::ResolveTransfer { target_pc, .. } => target_pc,
                other => panic!("unexpected bb exit: {other:?}"),
            };
        }
        let bb_events = EVENTS.with(|e| e.borrow().clone());
        let bb_dcache = crate::cpi::dcache_tags();
        crate::set_write_observer(prev);

        assert_eq!(ctx_ref.evidence_snapshot_v1(), ctx_bb.evidence_snapshot_v1());
        assert_eq!(mem_ref.as_slice(), mem_bb.as_slice());
        assert_eq!(ref_events, bb_events);
        assert!(
            bb_events
                .iter()
                .any(|e| matches!(e, crate::GuestWriteEvent::NonRdpWrite16 { logical_offset: 0x3012, value: 0x9abc, .. })),
            "SH must emit NonRdpWrite16 observer event"
        );
        assert_eq!(ref_dcache, bb_dcache);

        // With STATUS_CU1=0, LWC1 must fall back and raise CoprocessorUnusable.
        let mut cu1_off_ctx = RecompContext::new();
        cu1_off_ctx.cop0_status = STATUS_KX;
        cu1_off_ctx.set_r(10, 0xffff_ffff_8000_3000);
        let mut cu1_bytes = vec![0u8; 0x4000];
        put_word(&mut cu1_bytes, 0x2000, encode_i(0x31, 10, 8, 0x18)); // lwc1 f8, 0x18(r10)
        let mut cu1_mem = Rdram::new(&mut cu1_bytes);
        let r = cat_bb
            .activate_and_run_basic_block_fast(
                ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_2000)),
                budget,
                &mut cu1_off_ctx,
                &mut cu1_mem,
                |_| false,
                |_| false,
            )
            .unwrap();
        assert!(matches!(
            r.run.exit,
            BlockExit::Fault(CpuFault {
                kind: CpuFaultKind::Exception {
                    exception: CpuException::CoprocessorUnusable { .. },
                    ..
                },
                ..
            })
        ));
    }

    #[test]
    fn fast_control_transfers_and_chain_match_single_unit_reference() {
        const STATUS_CU1: u32 = 1 << 29;
        // Program exercising: Blez, Bgtz, Bltz, Bgez, Beql (taken & untaken), Bc1t, Bc1fl (untaken),
        // J, Jal (with direct_word SW in delay slot), Jalr (rd == rs and rd != rs), Jr (with LW in delay slot),
        // plus a small loop that runs across multiple blocks in `run_proven_direct_chain_inner`.
        let encode_i = |op: u32, rs: u32, rt: u32, imm: i16| -> u32 {
            (op << 26) | (rs << 21) | (rt << 16) | ((imm as u16) as u32)
        };
        let encode_j = |op: u32, target_pc: u32| -> u32 {
            (op << 26) | ((target_pc >> 2) & 0x03ff_ffff)
        };
        let encode_r = |rs: u32, rt: u32, rd: u32, funct: u32| -> u32 {
            (rs << 21) | (rt << 16) | (rd << 11) | funct
        };

        let mut storage_ref = vec![0u8; 0x6000];
        // 0x8000_2000: Entry -> BGTZ r4 (+2 -> 0x200c) with delay addiu r2, r2, 1
        put_word(&mut storage_ref, 0x2000, encode_i(0x07, 4, 0, 2)); // bgtz r4, +2 -> 0x200c
        put_word(&mut storage_ref, 0x2004, 0x2442_0001); // addiu r2, r2, 1
        put_word(&mut storage_ref, 0x2008, 0x2442_03e7); // skipped
        // 0x8000_200c: BEQL r4, r0 (+2) -> NOT taken (annuls delay slot!)
        put_word(&mut storage_ref, 0x200c, encode_i(0x14, 4, 0, 2)); // beql r4, r0, +2
        put_word(&mut storage_ref, 0x2010, 0x2442_03e7); // annulled!
        // 0x8000_2014: BC1T (+2 -> 0x2020) with delay sw r2, 0(r10)
        put_word(&mut storage_ref, 0x2014, 0x4501_0002); // bc1t +2 -> 0x2020
        put_word(&mut storage_ref, 0x2018, encode_i(0x2b, 10, 2, 0)); // sw r2, 0(r10)
        put_word(&mut storage_ref, 0x201c, 0x2442_03e7); // skipped
        // 0x8000_2020: BC1FL (+2) -> NOT taken (since fpu_cond=true, annuls delay!)
        put_word(&mut storage_ref, 0x2020, 0x4502_0002); // bc1fl +2
        put_word(&mut storage_ref, 0x2024, 0x2442_03e7); // annulled!
        // 0x8000_2028: JAL 0x8000_2100 with delay addiu r5, r5, 10
        put_word(&mut storage_ref, 0x2028, encode_j(0x03, 0x8000_2100)); // jal 0x8000_2100
        put_word(&mut storage_ref, 0x202c, 0x24a5_000a); // addiu r5, r5, 10
        // 0x8000_2030: JALR r6, r6 (rd == rs == 6 -> target 0x8000_2120) with delay lw r7, 0(r10)
        put_word(&mut storage_ref, 0x2030, encode_r(6, 0, 6, 0x09)); // jalr r6, r6
        put_word(&mut storage_ref, 0x2034, encode_i(0x23, 10, 7, 0)); // lw r7, 0(r10)
        // 0x8000_2038: loop 4 times (addiu r4, r4, -1; bne r4, r0, -2 -> 0x2038; addiu r2, r2, 3)
        put_word(&mut storage_ref, 0x2038, 0x2484_ffff); // addiu r4, r4, -1
        put_word(&mut storage_ref, 0x203c, encode_i(0x05, 4, 0, -2)); // bne r4, r0, 0x2038
        put_word(&mut storage_ref, 0x2040, 0x2442_0003); // addiu r2, r2, 3
        // 0x8000_2044: J 0x8000_2200 (end)
        put_word(&mut storage_ref, 0x2044, encode_j(0x02, 0x8000_2200));
        put_word(&mut storage_ref, 0x2048, 0x2442_0005); // addiu r2, r2, 5

        // Helper 1 at 0x8000_2100: addiu r2, r2, 7; jr r31; sw r5, 4(r10)
        put_word(&mut storage_ref, 0x2100, 0x2442_0007);
        put_word(&mut storage_ref, 0x2104, encode_r(31, 0, 0, 0x08)); // jr r31
        put_word(&mut storage_ref, 0x2108, encode_i(0x2b, 10, 5, 4)); // sw r5, 4(r10)

        // Helper 2 at 0x8000_2120: addiu r2, r2, 11; jr r6; nop
        put_word(&mut storage_ref, 0x2120, 0x2442_000b);
        put_word(&mut storage_ref, 0x2124, encode_r(6, 0, 0, 0x08)); // jr r6
        put_word(&mut storage_ref, 0x2128, 0x0000_0000); // nop

        let mut storage_chain = storage_ref.clone();
        let make_ctx = || {
            let mut c = RecompContext::new();
            c.cop0_status = STATUS_CU1;
            c.fpu_cond = true;
            c.set_r(4, 4);
            c.set_r(6, 0xffff_ffff_8000_2120);
            c.set_r(10, 0xffff_ffff_8000_3000);
            c
        };
        let end_pc = GuestPc::new(0x8000_2200);
        let budget = InstructionBudget::new(4096).unwrap();

        // 1. Single-instruction reference
        crate::cpi::reset_caches();
        let _ = crate::take_mmio_stall_cycles();
        let mut ctx_ref = make_ctx();
        let mut mem_ref = Rdram::new(&mut storage_ref);
        let mut cat_ref = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let mut pc = GuestPc::new(0x8000_2000);
        let mut ref_insns = 0u32;
        while pc != end_pc {
            let r = cat_ref
                .activate_and_run_fast(
                    ExecutionKey::new(ATTEMPT_BANK, pc),
                    budget,
                    &mut ctx_ref,
                    &mut mem_ref,
                    |_| false,
                )
                .unwrap();
            ref_insns += r.run.instructions;
            pc = match r.run.exit {
                BlockExit::ResolveTransfer { target_pc, .. }
                | BlockExit::ResolveCall { target_pc, .. } => target_pc,
                other => panic!("unexpected ref exit: {other:?}"),
            };
        }

        // 2. Warm blocks once via basic-block admission, then run the full program through
        // `run_proven_direct_chain_inner` with `static_pc_bounds = Some((0x8000_2200, 0x8000_2300))`
        // so the chain stops cleanly at `end_pc`!
        let mut cat_chain = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let rev = StaticCatalogRevision::new(1);
        {
            let mut warm_ctx = make_ctx();
            let mut warm_storage = storage_chain.clone();
            let mut warm_mem = Rdram::new(&mut warm_storage);
            let mut wpc = GuestPc::new(0x8000_2000);
            while wpc != end_pc {
                let r = cat_chain
                    .activate_and_run_basic_block_view_at_revision(
                        ExecutionKey::new(ATTEMPT_BANK, wpc),
                        budget,
                        &mut warm_ctx,
                        &mut warm_mem,
                        rev,
                        |_| false,
                        |_| false,
                    )
                    .unwrap();
                wpc = match r.run.exit {
                    BlockExit::ResolveTransfer { target_pc, .. }
                    | BlockExit::ResolveCall { target_pc, .. } => target_pc,
                    other => panic!("unexpected warm exit: {other:?}"),
                };
            }
        }
        crate::cpi::reset_caches();
        let _ = crate::take_mmio_stall_cycles();
        let mut ctx_chain = make_ctx();
        let mut mem_chain = Rdram::new(&mut storage_chain);
        let outcome = cat_chain
            .run_proven_direct_chain_inner(
                ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_2000)),
                false,
                budget,
                0,
                Some((0x8000_2200, 0x8000_2300)),
                false,
                rev,
                &mut ctx_chain,
                &mut mem_chain,
                |_| false,
                || true,
            )
            .expect("warmed blocks must execute as one proven direct chain");

        assert_eq!(outcome.instructions, ref_insns);
        assert!(outcome.blocks >= 8, "expected multi-block chain, got {}", outcome.blocks);
        assert!(outcome.deferred_writes);
        assert!(!outcome.external_writer_changed);
        assert!(
            matches!(
                outcome.exit,
                BlockExit::ResolveTransfer { target_pc, .. } if target_pc == end_pc
            ),
            "expected chain to stop at static_pc_bounds {end_pc}, got {:?}",
            outcome.exit
        );
        assert_eq!(ctx_ref.evidence_snapshot_v1(), ctx_chain.evidence_snapshot_v1());
        assert_eq!(mem_ref.as_slice(), mem_chain.as_slice());

        // 3. Test JAL delay-slot rollback when delay slot faults (unaligned LW):
        // basic-block fast path must fall back cleanly and match single-unit stepping bit-for-bit.
        let mut fault_storage = vec![0u8; 0x4000];
        put_word(&mut fault_storage, 0x2000, encode_j(0x03, 0x8000_2100)); // jal 0x8000_2100
        put_word(&mut fault_storage, 0x2004, encode_i(0x23, 10, 2, 1)); // lw r2, 1(r10) -> AdEL!
        let mut fault_storage_ref = fault_storage.clone();
        let mut fault_mem = Rdram::new(&mut fault_storage);
        let mut fault_mem_ref = Rdram::new(&mut fault_storage_ref);
        let mut fault_ctx = RecompContext::new();
        fault_ctx.set_r(10, 0xffff_ffff_8000_3000);
        fault_ctx.set_r(31, 0x1234_5678);
        let mut fault_ctx_ref = fault_ctx.clone();
        let mut cat_fault = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let fault_run = cat_fault
            .activate_and_run_basic_block_fast(
                ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_2000)),
                budget,
                &mut fault_ctx,
                &mut fault_mem,
                |_| false,
                |_| false,
            )
            .unwrap();
        let mut cat_fault_ref = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let fault_run_ref = cat_fault_ref
            .activate_and_run_fast(
                ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_2000)),
                budget,
                &mut fault_ctx_ref,
                &mut fault_mem_ref,
                |_| false,
            )
            .unwrap();
        assert!(matches!(fault_run.run.exit, BlockExit::Fault(_)));
        assert_eq!(fault_run.run.instructions, fault_run_ref.run.instructions);
        assert_eq!(fault_ctx.evidence_snapshot_v1(), fault_ctx_ref.evidence_snapshot_v1());
        assert_eq!(fault_ctx.r_u32(31), 0x8000_2008);
    }

    #[test]
    fn self_reporting_mmio_hooks_avoid_spurious_external_writer_bumps() {
        fn dummy_read(_vaddr: u64) -> Option<u32> {
            Some(0xdead_beef)
        }
        fn dummy_write(_vaddr: u64, _val: u32) -> bool {
            true
        }
        let mut bytes = vec![0u8; 0x1000];
        let mut mem = Rdram::new(&mut bytes);

        // Ordinary set_mmio_hooks bumps external_rdram_writer_epoch on every MMIO access.
        let prev = crate::set_mmio_hooks(Some(dummy_read), Some(dummy_write));
        let e0 = crate::external_rdram_writer_epoch();
        assert_eq!(mem.load_w(0xffff_ffff_a404_0010), 0xdead_beefu32 as i32);
        let e1 = crate::external_rdram_writer_epoch();
        assert!(e1 > e0, "ordinary MMIO read must bump external writer epoch");

        // Self-reporting hooks leave external_rdram_writer_epoch untouched unless callback notes one.
        crate::set_mmio_hooks_self_reporting(Some(dummy_read), Some(dummy_write));
        let e2 = crate::external_rdram_writer_epoch();
        assert_eq!(mem.load_w(0xffff_ffff_a404_0010), 0xdead_beefu32 as i32);
        mem.store_w(0xffff_ffff_a404_0010, 0x1234);
        let e3 = crate::external_rdram_writer_epoch();
        assert_eq!(e2, e3, "self-reporting MMIO hooks must not spuriously bump epoch");

        // Re-installing via ordinary set_mmio_hooks resets self-reporting back to false.
        crate::set_mmio_hooks(Some(dummy_read), Some(dummy_write));
        let e4 = crate::external_rdram_writer_epoch();
        assert_eq!(mem.load_w(0xffff_ffff_a404_0010), 0xdead_beefu32 as i32);
        assert!(crate::external_rdram_writer_epoch() > e4);
        crate::set_mmio_hooks(prev.0, prev.1);
    }

    #[test]
    fn uncached_k0_kseg0_stores_honor_mi_repeat() {
        thread_local! {
            static REPEAT_LEN: std::cell::Cell<Option<u8>> = const { std::cell::Cell::new(None) };
        }
        fn take_repeat() -> Option<u8> {
            REPEAT_LEN.with(std::cell::Cell::take)
        }
        fn noop_mmio_write(_vaddr: u64, _val: u32) -> bool {
            false
        }

        let prev_mmio = crate::set_mmio_hooks(None, Some(noop_mmio_write));
        crate::runtime::set_mi_repeat_hook(take_repeat);

        // Config.K0 = 2 makes KSEG0 uncached so stores must honor MI Repeat.
        let mut ctx = RecompContext::new();
        let mut snap = ctx.evidence_snapshot_v1();
        snap.cop0_config = 0x0000_8002;
        ctx.restore_evidence_snapshot_v1(&snap);

        // 1. Direct translated KSEG0 store (`try_store_w_translated`) with MI Repeat = 16 bytes.
        let mut bytes = vec![0u8; 0x4000];
        let mut mem = Rdram::new(&mut bytes);
        REPEAT_LEN.with(|r| r.set(Some(16)));
        mem.try_store_w_translated(&ctx, 0xffff_ffff_8000_3000, 0x1122_3344)
            .unwrap();
        assert_eq!(REPEAT_LEN.with(std::cell::Cell::get), None);
        for off in [0x3000u64, 0x3004, 0x3008, 0x300c] {
            assert_eq!(
                mem.load_w(0xffff_ffff_8000_0000 + off) as u32,
                0x1122_3344,
                "MI Repeat must fill word at {off:#x}"
            );
        }

        // 2. Dynamic basic block `direct_word` SW to KSEG0 under K0 == 2 must fall back and honor MI Repeat.
        put_word(mem.as_mut_slice(), 0x2000, (0x2bu32 << 26) | (10 << 21) | (11 << 16)); // sw r11, 0(r10)
        put_word(mem.as_mut_slice(), 0x2004, 0x1000_0001); // beq r0, r0, +1
        put_word(mem.as_mut_slice(), 0x2008, 0x0000_0000); // nop
        ctx.set_r(10, 0xffff_ffff_8000_3100);
        ctx.set_r(11, 0x5566_7788);
        let mut catalog = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        REPEAT_LEN.with(|r| r.set(Some(16)));
        catalog
            .activate_and_run_basic_block_view_at_revision(
                ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_2000)),
                InstructionBudget::new(32).unwrap(),
                &mut ctx,
                &mut mem,
                StaticCatalogRevision::new(1),
                |_| false,
                |_| false,
            )
            .unwrap();
        assert_eq!(REPEAT_LEN.with(std::cell::Cell::get), None);
        for off in [0x3100u64, 0x3104, 0x3108, 0x310c] {
            assert_eq!(
                mem.load_w(0xffff_ffff_8000_0000 + off) as u32,
                0x5566_7788,
                "dynamic SW under K0 == 2 must honor MI Repeat at {off:#x}"
            );
        }

        crate::set_mmio_hooks(prev_mmio.0, prev_mmio.1);
    }

    #[test]
    fn cop0_random_and_wired_in_delay_slot_match_single_unit_stepping() {
        // 1. `j 0x8000_2100; mfc0 $2, $1` (Random): branch advances Random
        //    before the delay slot reads it.
        let mut bytes_fast = vec![0u8; 0x4000];
        let mut bytes_block = vec![0u8; 0x4000];
        let j_2100 = (0x02u32 << 26) | (0x0000_2100 >> 2);
        let mfc0_r2_random = (0x10u32 << 26) | (2 << 16) | (1 << 11);
        for buf in [&mut bytes_fast, &mut bytes_block] {
            put_word(buf, 0x2000, j_2100);
            put_word(buf, 0x2004, mfc0_r2_random);
        }
        let mut mem_fast = Rdram::new(&mut bytes_fast);
        let mut mem_block = Rdram::new(&mut bytes_block);
        let mut ctx_fast = RecompContext::new();
        let mut ctx_block = RecompContext::new();
        let entry = ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_2000));
        let budget = InstructionBudget::new(16).unwrap();

        let mut cat_fast = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let mut cat_block = DynamicMappedUnitCatalogV1::new(SEMANTICS).unwrap();
        let fast_run = cat_fast
            .activate_and_run_fast(entry, budget, &mut ctx_fast, &mut mem_fast, |_| false)
            .unwrap();
        let block_run = cat_block
            .activate_and_run_basic_block_view_at_revision(
                entry,
                budget,
                &mut ctx_block,
                &mut mem_block,
                StaticCatalogRevision::new(1),
                |_| false,
                |_| false,
            )
            .unwrap();
        assert_eq!(block_run.run, fast_run.run);
        assert_eq!(
            ctx_block.r(2),
            ctx_fast.r(2),
            "mfc0 Random in delay slot must observe post-branch Random"
        );
        assert_eq!(
            ctx_block.evidence_snapshot_v1(),
            ctx_fast.evidence_snapshot_v1()
        );

        // 2. `j 0x8000_2100; mtc0 $3, $6` (Wired): writing Wired in the delay
        //    slot resets Random to 31, then the delay slot retires and advances
        //    Random by 1 to 30 (not 29 from a deferred advance_cop0_random(2)).
        let mtc0_r3_wired = (0x10u32 << 26) | (0x04 << 21) | (3 << 16) | (6 << 11);
        for buf in [mem_fast.as_mut_slice(), mem_block.as_mut_slice()] {
            put_word(buf, 0x2200, j_2100);
            put_word(buf, 0x2204, mtc0_r3_wired);
        }
        let mut ctx_fast = RecompContext::new();
        let mut ctx_block = RecompContext::new();
        ctx_fast.set_r(3, 4);
        ctx_block.set_r(3, 4);
        let entry_wired = ExecutionKey::new(ATTEMPT_BANK, GuestPc::new(0x8000_2200));
        let fast_wired = cat_fast
            .activate_and_run_fast(entry_wired, budget, &mut ctx_fast, &mut mem_fast, |_| false)
            .unwrap();
        let block_wired = cat_block
            .activate_and_run_basic_block_view_at_revision(
                entry_wired,
                budget,
                &mut ctx_block,
                &mut mem_block,
                StaticCatalogRevision::new(1),
                |_| false,
                |_| false,
            )
            .unwrap();
        assert_eq!(block_wired.run, fast_wired.run);
        assert_eq!(
            ctx_block.cop0_random(),
            ctx_fast.cop0_random(),
            "mtc0 Wired in delay slot must match single-unit Random countdown"
        );
        assert_eq!(
            ctx_block.evidence_snapshot_v1(),
            ctx_fast.evidence_snapshot_v1()
        );
    }
}

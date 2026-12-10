//! Post-DMA / post-decompression dynamic host-binding recognition and
//! installation for the `dynamic-mapped-runtime` lane.
//!
//! Static boot-bank host bindings live immutably in [`CatalogResolverInstallV1`].
//! Compressed-code titles (such as Yaz0-bootstrapped titles whose resident boot
//! bank holds only the loader) install additional executable generations into
//! RDRAM via PI DMA and CPU decompression after boot.
//!
//! This module tracks mutated 64-byte physical RDRAM lines written through
//! code-producing channels (`CpuInstructionStore`, `PiDma`, `HostAbi`,
//! `BootstrapOrImport`) on the live thread (zero cost when no recognizer is
//! installed; non-code device channels `RdpRenderer`,
//! `RspExecutionOrHleWriteback`, `SiDma`, and `SpDma` are ignored). When
//! dynamic execution first transfers to, calls, or spawns an entry inside a
//! dirty KSEG0 line — or reaches an active dynamic binding whose primary,
//! auxiliary, or transitive-dependency backing words were mutated — the
//! runtime:
//!
//! 1. Expands across contiguous dirty 4 KiB pages into one newly installed
//!    physical generation `[physical_start, physical_end)`.
//! 2. Evicts any previously installed dynamic host binding whose primary or
//!    auxiliary backing words changed, cascades eviction to any dependent
//!    dynamic bindings, and re-arms the entry lines of evicted bindings outside
//!    the scanned span so they cannot be permanently dropped without rescan.
//! 3. Passes a read-only big-endian word snapshot plus all currently active
//!    `AbiHostShimBindingV1`s to the installed [`DynamicHostBindingRecognizerV1`].
//! 4. Validates every proposal against static immutability, alignment, range,
//!    dependency, and conflict rules, maps each [`AbiHostShimV1`] privately to
//!    its audited callable and conservative [`WriterChannel`] effects, hashes
//!    its primary and auxiliary backing words, and installs it BEFORE the
//!    target instruction executes.
//!
//! Boundary notes:
//! - Ambiguous matches are never guessed and never silently execute guest code:
//!   ambiguity candidate addresses are recorded and trap loudly if execution
//!   ever reaches one (until that address range is overwritten and re-scanned
//!   cleanly).
//! - Conflicts and static-override attempts trap loudly.
//! - Matching static host bindings, dynamic host bindings intercept calls
//!   (`ResolveCall` / `ExecutableWriteResolveCall` / `HostCall`), not plain
//!   jumps (`ResolveTransfer` / tail-call `j`).
//! - Only KSEG0 RDRAM addresses (`0x8000_0000..0xa000_0000`) are scanned and
//!   bound; KSEG1 aliases and TLB-mapped dynamic code are outside this lane.
//! - Static writer/release authority remains fail-closed under
//!   `dynamic-mapped-runtime`.

use super::*;

const DIRTY_LINE_SHIFT: usize = 6;
const DIRTY_PAGE_BYTES: usize = 4096;
const DIRTY_PAGE_SHIFT: usize = 12;
const DIRTY_PAGE_COUNT: usize = fn64_cpu_runtime::RDRAM_LEN / DIRTY_PAGE_BYTES;

pub const DYNAMIC_HOST_BINDING_EVIDENCE_SCHEMA_V1: &str = "fn64.dynamic-host-binding-evidence.v1";
const DYNAMIC_HOST_BINDING_SCAN_HISTORY_CAPACITY: usize = 4096;

thread_local! {
    /// Fast-path gate consulted by `observe_renderer_write`. Stays `false` on
    /// every static AOT run and every dynamic run without a recognizer so
    /// unrelated runs pay only one thread-local bool check.
    static DYNAMIC_HOST_BINDING_DIRTY_TRACKING_ARMED: Cell<bool> = const { Cell::new(false) };

    /// Per-4KiB-page 64-bit dirty bitmap (1 bit per 64-byte line across 8 MiB
    /// RDRAM = 16 KiB total).
    static DYNAMIC_HOST_BINDING_DIRTY_LINES: RefCell<Box<[u64; DIRTY_PAGE_COUNT]>> =
        RefCell::new(Box::new([0u64; DIRTY_PAGE_COUNT]));
}

/// Only channels capable of installing or mutating executable CPU code mark
/// dirty lines. Note that `CpuInstructionStore` includes all CPU data stores
/// (so a boot-time RDRAM clear still dirties the cleared span until scanned),
/// while non-code device channels (RDP framebuffer, RSP/audio writeback,
/// SI/controller, and SP DMA) are excluded.
#[inline]
const fn is_code_generation_writer_channel(channel: WriterChannel) -> bool {
    match channel {
        WriterChannel::CpuInstructionStore
        | WriterChannel::PiDma
        | WriterChannel::HostAbi
        | WriterChannel::BootstrapOrImport => true,
        WriterChannel::SiDma
        | WriterChannel::SpDma
        | WriterChannel::RspExecutionOrHleWriteback
        | WriterChannel::RdpRenderer => false,
    }
}

/// Reset and arm/disarm the thread-local dirty-line tracker.
pub(super) fn reset_dirty_line_tracker(armed: bool) {
    DYNAMIC_HOST_BINDING_DIRTY_TRACKING_ARMED.with(|flag| flag.set(armed));
    DYNAMIC_HOST_BINDING_DIRTY_LINES.with(|lines| lines.borrow_mut().fill(0));
}

/// Record one committed physical RDRAM write into the 64-byte dirty-line
/// bitmap when dynamic host-binding tracking is armed and the writer channel
/// can install or mutate executable CPU code.
#[inline]
pub(super) fn note_physical_write_if_armed(event: GuestWriteEvent) {
    if !DYNAMIC_HOST_BINDING_DIRTY_TRACKING_ARMED.with(Cell::get) {
        return;
    }
    if !is_code_generation_writer_channel(event.channel()) {
        return;
    }
    let (offset, len) = event.range();
    if len == 0 {
        return;
    }
    let rdram_len = fn64_cpu_runtime::RDRAM_LEN as u32;
    if offset >= rdram_len {
        return;
    }
    let end = offset.saturating_add(len).min(rdram_len);
    if end <= offset {
        return;
    }
    let first_line = (offset as usize) >> DIRTY_LINE_SHIFT;
    let last_line = ((end - 1) as usize) >> DIRTY_LINE_SHIFT;
    DYNAMIC_HOST_BINDING_DIRTY_LINES.with(|lines| {
        let mut lines = lines.borrow_mut();
        if first_line == last_line {
            let page = first_line >> 6;
            let bit = first_line & 63;
            lines[page] |= 1u64 << bit;
            return;
        }
        let first_page = first_line >> 6;
        let last_page = last_line >> 6;
        for (page, slot) in lines
            .iter_mut()
            .enumerate()
            .take(last_page + 1)
            .skip(first_page)
        {
            let lo = if page == first_page {
                first_line & 63
            } else {
                0
            };
            let hi = if page == last_page {
                last_line & 63
            } else {
                63
            };
            let width = hi - lo + 1;
            let mask = if width == 64 {
                u64::MAX
            } else {
                ((1u64 << width) - 1) << lo
            };
            *slot |= mask;
        }
    });
}

fn mark_line_dirty(physical_address: u32) {
    if physical_address as usize >= fn64_cpu_runtime::RDRAM_LEN {
        return;
    }
    let line = (physical_address as usize) >> DIRTY_LINE_SHIFT;
    let page = line >> 6;
    let bit = line & 63;
    DYNAMIC_HOST_BINDING_DIRTY_LINES.with(|lines| {
        lines.borrow_mut()[page] |= 1u64 << bit;
    });
}

fn is_line_dirty(physical_address: u32) -> bool {
    if physical_address as usize >= fn64_cpu_runtime::RDRAM_LEN {
        return false;
    }
    let line = (physical_address as usize) >> DIRTY_LINE_SHIFT;
    let page = line >> 6;
    let bit = line & 63;
    DYNAMIC_HOST_BINDING_DIRTY_LINES.with(|lines| (lines.borrow()[page] & (1u64 << bit)) != 0)
}

fn has_dirty_line_in_range(physical_start: u32, physical_end: u32) -> bool {
    if physical_start >= physical_end || physical_start as usize >= fn64_cpu_runtime::RDRAM_LEN {
        return false;
    }
    let clamped_end = physical_end.min(fn64_cpu_runtime::RDRAM_LEN as u32);
    let first_line = (physical_start as usize) >> DIRTY_LINE_SHIFT;
    let last_line = ((clamped_end - 1) as usize) >> DIRTY_LINE_SHIFT;
    let first_page = first_line >> 6;
    let last_page = last_line >> 6;
    DYNAMIC_HOST_BINDING_DIRTY_LINES.with(|lines| {
        let lines = lines.borrow();
        for (page, &bits) in lines
            .iter()
            .enumerate()
            .take(last_page + 1)
            .skip(first_page)
        {
            if bits == 0 {
                continue;
            }
            let lo = if page == first_page {
                first_line & 63
            } else {
                0
            };
            let hi = if page == last_page {
                last_line & 63
            } else {
                63
            };
            let width = hi - lo + 1;
            let mask = if width == 64 {
                u64::MAX
            } else {
                ((1u64 << width) - 1) << lo
            };
            if (bits & mask) != 0 {
                return true;
            }
        }
        false
    })
}

fn expand_contiguous_dirty_pages(target_physical: u32, rdram_len: usize) -> (usize, usize) {
    let max_pages = rdram_len.div_ceil(DIRTY_PAGE_BYTES).min(DIRTY_PAGE_COUNT);
    let target_page = (target_physical as usize) >> DIRTY_PAGE_SHIFT;
    assert!(
        target_page < max_pages,
        "dirty expansion target {target_physical:#010x} exceeds RDRAM length {rdram_len:#x}"
    );
    DYNAMIC_HOST_BINDING_DIRTY_LINES.with(|lines| {
        let lines = lines.borrow();
        let mut start_page = target_page;
        while start_page > 0 && lines[start_page - 1] != 0 {
            start_page -= 1;
        }
        let mut end_page = target_page + 1;
        while end_page < max_pages && lines[end_page] != 0 {
            end_page += 1;
        }
        (start_page, end_page)
    })
}

fn clear_dirty_pages(start_page: usize, end_page: usize) {
    DYNAMIC_HOST_BINDING_DIRTY_LINES.with(|lines| {
        let mut lines = lines.borrow_mut();
        for slot in &mut lines[start_page..end_page] {
            *slot = 0;
        }
    });
}

/// Read-only snapshot of one newly written KSEG0 physical RDRAM code
/// generation passed to a [`DynamicHostBindingRecognizerV1`] before first
/// execution.
pub struct DynamicHostBindingScanInputV1<'a> {
    pub physical_start: u32,
    pub physical_end: u32,
    pub va_start: u32,
    pub words: &'a [u32],
    /// Sorted union of immutable static ABI host bindings and currently valid
    /// dynamic host bindings active before this scan.
    pub active_bindings: &'a [AbiHostShimBindingV1],
}

/// One proposed dynamic host shim binding returned by a recognizer.
///
/// The recognizer names only the closed [`AbiHostShimV1`] enum, the primary
/// physical routine-body span `[backing_physical_start, backing_physical_end)`,
/// any secondary in-generation physical spans inspected to establish the match
/// (`auxiliary_backing_ranges`, e.g. a raw EPI callee body), and any anchor
/// binding target PCs whose validity this proof depended on
/// (`depends_on_targets`). `fn64-abi` privately selects the callable and
/// conservative [`WriterChannel`] effects and hashes the backing words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DynamicHostBindingProposalV1 {
    pub target_pc: u32,
    pub shim: AbiHostShimV1,
    pub backing_physical_start: u32,
    pub backing_physical_end: u32,
    pub auxiliary_backing_ranges: Vec<(u32, u32)>,
    pub depends_on_targets: Vec<u32>,
}

/// Non-binding diagnostic recorded when a recognizer found two or more
/// structural candidates for a role and deliberately left it unbound.
///
/// Reaching any recorded candidate address at runtime traps loudly rather than
/// silently executing guest code until that region is overwritten and cleanly
/// re-scanned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DynamicHostBindingAmbiguityV1 {
    pub shim: AbiHostShimV1,
    pub candidates: Vec<u32>,
}

/// Complete outcome returned by one [`DynamicHostBindingRecognizerV1`] scan.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DynamicHostBindingScanOutcomeV1 {
    pub proposals: Vec<DynamicHostBindingProposalV1>,
    pub ambiguities: Vec<DynamicHostBindingAmbiguityV1>,
}

/// Pure, deterministic structural recognizer invoked by `fn64-abi`'s
/// `dynamic-mapped-runtime` lane when execution first reaches a newly written
/// KSEG0 code generation.
///
/// Implementations must not embed per-game address tables, mutate guest memory,
/// or fall back silently on ambiguity or conflict. Returning `Err(detail)`
/// traps loudly at the recognition boundary.
pub trait DynamicHostBindingRecognizerV1: 'static {
    /// Stable identifier for evidence and receipts.
    fn recognizer_id(&self) -> &'static str;

    fn recognize(
        &self,
        input: &DynamicHostBindingScanInputV1<'_>,
    ) -> Result<DynamicHostBindingScanOutcomeV1, String>;
}

/// Reason a previously installed dynamic host binding was evicted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DynamicHostBindingInvalidationReasonV1 {
    /// One or more words in the binding's primary or auxiliary backing span
    /// changed in RDRAM.
    BackingMutated,
    /// An anchor dynamic host binding (`dependency_pc`) whose proof this
    /// binding depended on was evicted.
    DependencyEvicted { dependency_pc: u32 },
}

/// Pointer-free evidence for one installed dynamic host binding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DynamicHostBindingEvidenceV1 {
    pub scan_sequence: u64,
    pub target_pc: u32,
    pub shim: AbiHostShimV1,
    pub backing_physical_start: u32,
    pub backing_physical_end: u32,
    pub auxiliary_backing_ranges: Vec<(u32, u32)>,
    pub depends_on_targets: Vec<u32>,
    pub backing_sha256: [u8; 32],
    pub generation_sha256: [u8; 32],
    pub writer_effects: Vec<WriterChannel>,
}

/// Pointer-free evidence recorded when a previously installed dynamic host
/// binding is evicted during a recognition scan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DynamicHostBindingInvalidationEvidenceV1 {
    pub scan_sequence: u64,
    pub target_pc: u32,
    pub shim: AbiHostShimV1,
    pub reason: DynamicHostBindingInvalidationReasonV1,
    pub backing_physical_start: u32,
    pub backing_physical_end: u32,
    pub previous_backing_sha256: [u8; 32],
    pub observed_backing_sha256: [u8; 32],
}

/// Pointer-free evidence for one deterministic post-DMA / post-decompression
/// recognition scan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DynamicHostBindingScanEventV1 {
    pub scan_sequence: u64,
    pub trigger_pc: GuestPc,
    pub physical_start: u32,
    pub physical_end: u32,
    pub generation_sha256: [u8; 32],
    pub installed: Vec<DynamicHostBindingEvidenceV1>,
    pub ambiguities: Vec<DynamicHostBindingAmbiguityV1>,
    pub invalidated: Vec<DynamicHostBindingInvalidationEvidenceV1>,
}

/// Complete bounded, pointer-free, content-addressed snapshot of dynamic
/// host-binding recognition activity on the live canonical dynamic install.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DynamicHostBindingEvidenceSnapshotV1 {
    pub schema: String,
    pub resolver_install_sha256: [u8; 32],
    pub recognizer_id: String,
    pub total_scans: u64,
    pub active_bindings: Vec<DynamicHostBindingEvidenceV1>,
    pub scan_events: Vec<DynamicHostBindingScanEventV1>,
    pub scan_history_capacity: u64,
    pub dropped_scan_events: u64,
    pub total_invalidations: u64,
    pub invalidations: Vec<DynamicHostBindingInvalidationEvidenceV1>,
    pub dropped_invalidations: u64,
    pub receipt_sha256: [u8; 32],
}

impl DynamicHostBindingEvidenceSnapshotV1 {
    pub fn has_valid_evidence_hash(&self) -> bool {
        self.schema == DYNAMIC_HOST_BINDING_EVIDENCE_SCHEMA_V1
            && self.receipt_sha256 == dynamic_host_binding_evidence_receipt_sha256(self)
    }
}

#[derive(Clone)]
struct ActiveDynamicHostBindingV1 {
    callable: RecompFunc,
    evidence: DynamicHostBindingEvidenceV1,
}

impl ActiveDynamicHostBindingV1 {
    fn has_dirty_backing(&self) -> bool {
        if has_dirty_line_in_range(
            self.evidence.backing_physical_start,
            self.evidence.backing_physical_end,
        ) {
            return true;
        }
        self.evidence
            .auxiliary_backing_ranges
            .iter()
            .any(|&(start, end)| has_dirty_line_in_range(start, end))
    }

    fn compute_live_backing_sha256(&self, mem: &Rdram<'_>) -> [u8; 32] {
        hash_backing_spans_from_rdram(
            mem,
            (
                self.evidence.backing_physical_start,
                self.evidence.backing_physical_end,
            ),
            &self.evidence.auxiliary_backing_ranges,
        )
    }
}

pub(super) struct DynamicHostBindingStateV1 {
    recognizer: Rc<dyn DynamicHostBindingRecognizerV1>,
    next_scan_sequence: u64,
    active_bindings: BTreeMap<u32, ActiveDynamicHostBindingV1>,
    /// Ambiguous candidate target PCs recorded by scans and not yet cleared by
    /// an overwrite + clean rescan. Reaching any PC here traps loudly.
    ambiguous_candidates: BTreeMap<u32, Vec<AbiHostShimV1>>,
    scan_events: Vec<DynamicHostBindingScanEventV1>,
    dropped_scan_events: u64,
    invalidations: Vec<DynamicHostBindingInvalidationEvidenceV1>,
    dropped_invalidations: u64,
    total_invalidations: u64,
}

impl DynamicHostBindingStateV1 {
    pub(super) fn new(recognizer: Box<dyn DynamicHostBindingRecognizerV1>) -> Self {
        Self {
            recognizer: Rc::from(recognizer),
            next_scan_sequence: 0,
            active_bindings: BTreeMap::new(),
            ambiguous_candidates: BTreeMap::new(),
            scan_events: Vec::new(),
            dropped_scan_events: 0,
            invalidations: Vec::new(),
            dropped_invalidations: 0,
            total_invalidations: 0,
        }
    }

    fn record_invalidations(&mut self, evicted: &[DynamicHostBindingInvalidationEvidenceV1]) {
        if evicted.is_empty() {
            return;
        }
        self.total_invalidations = self
            .total_invalidations
            .checked_add(evicted.len() as u64)
            .expect("dynamic host-binding invalidation count overflow");
        for inv in evicted {
            if self.invalidations.len() < DYNAMIC_HOST_BINDING_SCAN_HISTORY_CAPACITY {
                self.invalidations.push(inv.clone());
            } else {
                self.dropped_invalidations = self
                    .dropped_invalidations
                    .checked_add(1)
                    .expect("dropped dynamic host-binding invalidation count overflow");
            }
        }
    }

    pub(super) fn resolve_callable(&self, target_pc: u32) -> Option<RecompFunc> {
        self.active_bindings
            .get(&target_pc)
            .map(|entry| entry.callable)
    }

    /// Whether `target_pc` or any transitive dynamic dependency in
    /// `active_bindings` has a dirty backing span whose words actually changed.
    fn target_or_dependency_mutated(&self, target_pc: u32, mem: &Rdram<'_>) -> bool {
        let Some(root) = self.active_bindings.get(&target_pc) else {
            return false;
        };
        if root.has_dirty_backing()
            && root.compute_live_backing_sha256(mem) != root.evidence.backing_sha256
        {
            return true;
        }
        if root.evidence.depends_on_targets.is_empty() {
            return false;
        }
        let mut stack: Vec<u32> = root.evidence.depends_on_targets.clone();
        let mut visited = std::collections::BTreeSet::from([target_pc]);
        while let Some(pc) = stack.pop() {
            if !visited.insert(pc) {
                continue;
            }
            let Some(active) = self.active_bindings.get(&pc) else {
                continue;
            };
            if active.has_dirty_backing()
                && active.compute_live_backing_sha256(mem) != active.evidence.backing_sha256
            {
                return true;
            }
            for &dep in &active.evidence.depends_on_targets {
                stack.push(dep);
            }
        }
        false
    }

    pub(super) fn evidence_snapshot(
        &self,
        resolver_install_sha256: [u8; 32],
    ) -> DynamicHostBindingEvidenceSnapshotV1 {
        let mut snapshot = DynamicHostBindingEvidenceSnapshotV1 {
            schema: DYNAMIC_HOST_BINDING_EVIDENCE_SCHEMA_V1.to_string(),
            resolver_install_sha256,
            recognizer_id: self.recognizer.recognizer_id().to_string(),
            total_scans: self.next_scan_sequence,
            active_bindings: self
                .active_bindings
                .values()
                .map(|entry| entry.evidence.clone())
                .collect(),
            scan_events: self.scan_events.clone(),
            scan_history_capacity: DYNAMIC_HOST_BINDING_SCAN_HISTORY_CAPACITY as u64,
            dropped_scan_events: self.dropped_scan_events,
            total_invalidations: self.total_invalidations,
            invalidations: self.invalidations.clone(),
            dropped_invalidations: self.dropped_invalidations,
            receipt_sha256: [0; 32],
        };
        snapshot.receipt_sha256 = dynamic_host_binding_evidence_receipt_sha256(&snapshot);
        snapshot
    }
}

fn sha256_words(words: &[u32]) -> [u8; 32] {
    let mut hasher = sha2::Sha256::new();
    for &word in words {
        hasher.update(word.to_be_bytes());
    }
    hasher.finalize().into()
}

fn hash_backing_spans_from_snapshot(
    physical_start: u32,
    words: &[u32],
    primary: (u32, u32),
    auxiliary: &[(u32, u32)],
) -> [u8; 32] {
    let mut hasher = sha2::Sha256::new();
    let slice_start = ((primary.0 - physical_start) / 4) as usize;
    let slice_end = ((primary.1 - physical_start) / 4) as usize;
    for &word in &words[slice_start..slice_end] {
        hasher.update(word.to_be_bytes());
    }
    if !auxiliary.is_empty() {
        hasher.update(b"aux\0");
        hasher.update((auxiliary.len() as u64).to_be_bytes());
        for &(start, end) in auxiliary {
            hasher.update(start.to_be_bytes());
            hasher.update(end.to_be_bytes());
            let aux_start = ((start - physical_start) / 4) as usize;
            let aux_end = ((end - physical_start) / 4) as usize;
            for &word in &words[aux_start..aux_end] {
                hasher.update(word.to_be_bytes());
            }
        }
    }
    hasher.finalize().into()
}

fn hash_backing_spans_from_rdram(
    mem: &Rdram<'_>,
    primary: (u32, u32),
    auxiliary: &[(u32, u32)],
) -> [u8; 32] {
    let mut hasher = sha2::Sha256::new();
    let view = fn64_runtime::RdramView::from_storage(mem.as_slice());
    let mut offset = primary.0;
    while offset < primary.1 {
        hasher.update(view.read_u32(RdramAddr::from_offset(offset)).to_be_bytes());
        offset += 4;
    }
    if !auxiliary.is_empty() {
        hasher.update(b"aux\0");
        hasher.update((auxiliary.len() as u64).to_be_bytes());
        for &(start, end) in auxiliary {
            hasher.update(start.to_be_bytes());
            hasher.update(end.to_be_bytes());
            let mut aux_offset = start;
            while aux_offset < end {
                hasher.update(
                    view.read_u32(RdramAddr::from_offset(aux_offset))
                        .to_be_bytes(),
                );
                aux_offset += 4;
            }
        }
    }
    hasher.finalize().into()
}

fn read_physical_words(mem: &Rdram<'_>, physical_start: u32, physical_end: u32) -> Vec<u32> {
    assert!(
        physical_start <= physical_end
            && physical_start.is_multiple_of(4)
            && physical_end.is_multiple_of(4),
        "dynamic host-binding scan range [{physical_start:#010x}, {physical_end:#010x}) is invalid"
    );
    let view = fn64_runtime::RdramView::from_storage(mem.as_slice());
    let word_count = ((physical_end - physical_start) / 4) as usize;
    let mut words = Vec::with_capacity(word_count);
    let mut offset = physical_start;
    while offset < physical_end {
        words.push(view.read_u32(RdramAddr::from_offset(offset)));
        offset += 4;
    }
    words
}

fn kseg0_physical_for_rdram(target_pc: GuestPc, rdram_len: usize) -> Option<u32> {
    let raw = target_pc.get();
    if !(0x8000_0000..0xa000_0000).contains(&raw) || !raw.is_multiple_of(4) {
        return None;
    }
    let physical = raw & 0x1fff_ffff;
    ((physical as usize).checked_add(4)? <= rdram_len).then_some(physical)
}

fn dynamic_host_binding_evidence_receipt_sha256(
    snapshot: &DynamicHostBindingEvidenceSnapshotV1,
) -> [u8; 32] {
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"fn64.dynamic-host-binding-evidence.receipt.v1\0");
    hasher.update((snapshot.schema.len() as u64).to_be_bytes());
    hasher.update(snapshot.schema.as_bytes());
    hasher.update(snapshot.resolver_install_sha256);
    hasher.update((snapshot.recognizer_id.len() as u64).to_be_bytes());
    hasher.update(snapshot.recognizer_id.as_bytes());
    hasher.update(snapshot.total_scans.to_be_bytes());
    hasher.update(snapshot.scan_history_capacity.to_be_bytes());
    hasher.update(snapshot.dropped_scan_events.to_be_bytes());
    hasher.update(snapshot.total_invalidations.to_be_bytes());
    hasher.update(snapshot.dropped_invalidations.to_be_bytes());
    hasher.update((snapshot.invalidations.len() as u64).to_be_bytes());
    for inv in &snapshot.invalidations {
        hash_invalidation_evidence(&mut hasher, inv);
    }
    hasher.update((snapshot.active_bindings.len() as u64).to_be_bytes());
    for binding in &snapshot.active_bindings {
        hash_binding_evidence(&mut hasher, binding);
    }
    hasher.update((snapshot.scan_events.len() as u64).to_be_bytes());
    for event in &snapshot.scan_events {
        hasher.update(event.scan_sequence.to_be_bytes());
        hasher.update(event.trigger_pc.get().to_be_bytes());
        hasher.update(event.physical_start.to_be_bytes());
        hasher.update(event.physical_end.to_be_bytes());
        hasher.update(event.generation_sha256);
        hasher.update((event.installed.len() as u64).to_be_bytes());
        for binding in &event.installed {
            hash_binding_evidence(&mut hasher, binding);
        }
        hasher.update((event.ambiguities.len() as u64).to_be_bytes());
        for ambiguity in &event.ambiguities {
            hasher.update([ambiguity.shim as u8]);
            hasher.update((ambiguity.candidates.len() as u64).to_be_bytes());
            for &candidate in &ambiguity.candidates {
                hasher.update(candidate.to_be_bytes());
            }
        }
        hasher.update((event.invalidated.len() as u64).to_be_bytes());
        for inv in &event.invalidated {
            hash_invalidation_evidence(&mut hasher, inv);
        }
    }
    hasher.finalize().into()
}

fn hash_invalidation_evidence(
    hasher: &mut sha2::Sha256,
    inv: &DynamicHostBindingInvalidationEvidenceV1,
) {
    hasher.update(inv.scan_sequence.to_be_bytes());
    hasher.update(inv.target_pc.to_be_bytes());
    hasher.update([inv.shim as u8]);
    match inv.reason {
        DynamicHostBindingInvalidationReasonV1::BackingMutated => {
            hasher.update([0u8]);
        }
        DynamicHostBindingInvalidationReasonV1::DependencyEvicted { dependency_pc } => {
            hasher.update([1u8]);
            hasher.update(dependency_pc.to_be_bytes());
        }
    }
    hasher.update(inv.backing_physical_start.to_be_bytes());
    hasher.update(inv.backing_physical_end.to_be_bytes());
    hasher.update(inv.previous_backing_sha256);
    hasher.update(inv.observed_backing_sha256);
}

fn hash_binding_evidence(hasher: &mut sha2::Sha256, binding: &DynamicHostBindingEvidenceV1) {
    hasher.update(binding.scan_sequence.to_be_bytes());
    hasher.update(binding.target_pc.to_be_bytes());
    hasher.update([binding.shim as u8]);
    hasher.update(binding.backing_physical_start.to_be_bytes());
    hasher.update(binding.backing_physical_end.to_be_bytes());
    hasher.update((binding.auxiliary_backing_ranges.len() as u64).to_be_bytes());
    for &(start, end) in &binding.auxiliary_backing_ranges {
        hasher.update(start.to_be_bytes());
        hasher.update(end.to_be_bytes());
    }
    hasher.update((binding.depends_on_targets.len() as u64).to_be_bytes());
    for &dep in &binding.depends_on_targets {
        hasher.update(dep.to_be_bytes());
    }
    hasher.update(binding.backing_sha256);
    hasher.update(binding.generation_sha256);
    hasher.update((binding.writer_effects.len() as u64).to_be_bytes());
    for &channel in &binding.writer_effects {
        hasher.update([channel as u8]);
    }
}

impl CanonicalLiveBlockProgramV1 {
    /// Install a post-DMA / post-decompression dynamic host-binding recognizer
    /// onto this dynamic-mapped canonical program.
    pub(super) fn install_dynamic_host_binding_recognizer(
        &self,
        recognizer: Box<dyn DynamicHostBindingRecognizerV1>,
    ) {
        assert!(
            self.dynamic_execution_installed(),
            "dynamic host-binding recognition requires dynamic mapped execution"
        );
        assert_eq!(
            self.canonical_charged_instructions.get(),
            0,
            "dynamic host-binding recognizer must be installed before guest execution starts"
        );
        let mut slot = self.dynamic_host_bindings.borrow_mut();
        assert!(
            slot.is_none(),
            "dynamic host-binding recognizer is already installed"
        );
        *slot = Some(DynamicHostBindingStateV1::new(recognizer));
        reset_dirty_line_tracker(true);
    }

    /// Resolve an already-installed static or dynamic host shim callable
    /// without triggering a new scan.
    pub(super) fn resolve_active_host(&self, target_pc: u32) -> Option<RecompFunc> {
        if let Some(host) = self.install.resolve_host(target_pc) {
            return Some(host);
        }
        self.dynamic_host_bindings
            .borrow()
            .as_ref()
            .and_then(|state| state.resolve_callable(target_pc))
    }

    fn trap_if_ambiguous_dynamic_host_target(&self, target_pc: GuestPc) {
        let ambiguous = self.dynamic_host_bindings.borrow().as_ref().and_then(|s| {
            if s.ambiguous_candidates.is_empty() {
                None
            } else {
                s.ambiguous_candidates.get(&target_pc.get()).cloned()
            }
        });
        if let Some(shims) = ambiguous {
            recompiled_gap_panic(format!(
                "dynamic host-binding transfer reached ambiguous candidate {target_pc} for shim(s) {shims:?}; refusing silent guest fallback"
            ));
        }
    }

    /// Validate any active dynamic host binding at `target_pc` against dirty
    /// lines and, if `target_pc` lies in a newly written KSEG0 code line or
    /// its backing/dependency words were mutated, run the installed recognizer
    /// before `target_pc` executes.
    ///
    /// Returns `true` if `target_pc` was an active dynamic host binding that
    /// was evicted during this refresh and not re-bound by the fresh scan.
    pub(super) fn refresh_dynamic_host_bindings_at(
        &self,
        target_pc: GuestPc,
        mem: &Rdram<'_>,
    ) -> bool {
        if !DYNAMIC_HOST_BINDING_DIRTY_TRACKING_ARMED.with(Cell::get) {
            return false;
        }
        let Some(target_physical) = kseg0_physical_for_rdram(target_pc, mem.as_slice().len())
        else {
            return false;
        };

        // Fast path: if `target_pc`'s 64-byte line is clean, check whether
        // `target_pc` is an active dynamic binding whose primary/auxiliary
        // backing or transitive dependencies actually changed. If unchanged,
        // return without scanning; if changed, mark `target_physical` dirty
        // and fall through to the slow scan path so eviction and re-recognition
        // happen atomically in one scan event.
        if !is_line_dirty(target_physical) {
            let needs_rescan = {
                let state_ref = self.dynamic_host_bindings.borrow();
                let Some(state) = state_ref.as_ref() else {
                    return false;
                };
                state.target_or_dependency_mutated(target_pc.get(), mem)
            };
            if !needs_rescan {
                self.trap_if_ambiguous_dynamic_host_target(target_pc);
                return false;
            }
            mark_line_dirty(target_physical);
        }

        let (start_page, end_page) =
            expand_contiguous_dirty_pages(target_physical, mem.as_slice().len());
        let physical_start = (start_page * DIRTY_PAGE_BYTES) as u32;
        let physical_end = (end_page * DIRTY_PAGE_BYTES).min(mem.as_slice().len() & !3) as u32;
        let va_start = 0x8000_0000u32
            .checked_add(physical_start)
            .expect("KSEG0 dynamic generation start overflow");
        let va_end = 0x8000_0000u32
            .checked_add(physical_end)
            .expect("KSEG0 dynamic generation end overflow");

        // Snapshot words and capture recognizer handle while keeping the
        // RefCell borrow short and non-reentrant across `recognize()`.
        let words = read_physical_words(mem, physical_start, physical_end);
        let generation_sha256 = sha256_words(&words);

        let (recognizer, scan_sequence, invalidated, active_bindings) = {
            let mut state_ref = self.dynamic_host_bindings.borrow_mut();
            let Some(state) = state_ref.as_mut() else {
                return false;
            };
            let scan_sequence = state.next_scan_sequence;
            state.next_scan_sequence = state
                .next_scan_sequence
                .checked_add(1)
                .expect("dynamic host-binding scan sequence overflow");

            // Evict any mutated dynamic bindings (and their transitive
            // dependents) BEFORE clearing dirty pages or feeding
            // `active_bindings` to the recognizer.
            let invalidated = Self::evict_mutated_dynamic_bindings(state, mem, scan_sequence);
            state.record_invalidations(&invalidated);

            let mut active = Vec::new();
            if let Some(catalog) = self.install.evidence().abi_host_catalog.as_ref() {
                active.extend(catalog.bindings.iter().map(|b| AbiHostShimBindingV1 {
                    target_pc: b.target_pc,
                    shim: b.shim,
                }));
            }
            active.extend(
                state
                    .active_bindings
                    .values()
                    .map(|b| AbiHostShimBindingV1 {
                        target_pc: b.evidence.target_pc,
                        shim: b.evidence.shim,
                    }),
            );
            active.sort_unstable_by_key(|b| b.target_pc);
            active.dedup();

            (
                Rc::clone(&state.recognizer),
                scan_sequence,
                invalidated,
                active,
            )
        };

        // Clear dirty lines for the scanned span now that its exact image has
        // been captured and mutated dynamic bindings have been evicted.
        clear_dirty_pages(start_page, end_page);

        // Re-arm any evicted dynamic binding whose entry lies outside this
        // scanned span so reaching it later triggers a fresh scan rather than
        // silently dropping the binding forever.
        for inv in &invalidated {
            if inv.target_pc < va_start || inv.target_pc >= va_end {
                mark_line_dirty(inv.target_pc & 0x1fff_ffff);
            }
        }

        let evicted_target = invalidated
            .iter()
            .any(|inv| inv.target_pc == target_pc.get());

        let input = DynamicHostBindingScanInputV1 {
            physical_start,
            physical_end,
            va_start,
            words: &words,
            active_bindings: &active_bindings,
        };
        let outcome = recognizer.recognize(&input).unwrap_or_else(|error| {
            recompiled_gap_panic(format!(
                "dynamic host-binding recognizer `{}` failed on KSEG0 generation [{va_start:#010x}, {va_end:#010x}) triggered at {target_pc}: {error}",
                recognizer.recognizer_id()
            ))
        });

        let mut installed = Vec::new();
        {
            let mut state_ref = self.dynamic_host_bindings.borrow_mut();
            let state = state_ref
                .as_mut()
                .expect("dynamic host-binding state disappeared during scan");

            // Clear stale ambiguity records covered by this freshly scanned span.
            state
                .ambiguous_candidates
                .retain(|&pc, _| pc < va_start || pc >= va_end);

            let mut seen_in_scan: BTreeMap<u32, AbiHostShimV1> = BTreeMap::new();
            let mut pending_installs = Vec::new();
            for mut proposal in outcome.proposals {
                if !proposal.target_pc.is_multiple_of(4)
                    || proposal.target_pc < va_start
                    || proposal.target_pc >= va_end
                {
                    recompiled_gap_panic(format!(
                        "dynamic host-binding proposal {:?}@{:#010x} is misaligned or outside scanned generation [{va_start:#010x}, {va_end:#010x})",
                        proposal.shim, proposal.target_pc
                    ));
                }
                let proposal_pa = proposal.target_pc & 0x1fff_ffff;
                if !proposal.backing_physical_start.is_multiple_of(4)
                    || !proposal.backing_physical_end.is_multiple_of(4)
                    || proposal.backing_physical_start >= proposal.backing_physical_end
                    || proposal.backing_physical_start < physical_start
                    || proposal.backing_physical_end > physical_end
                    || proposal_pa < proposal.backing_physical_start
                    || proposal_pa >= proposal.backing_physical_end
                {
                    recompiled_gap_panic(format!(
                        "dynamic host-binding proposal {:?}@{:#010x} has invalid backing range [{:#010x}, {:#010x}) for scanned physical span [{physical_start:#010x}, {physical_end:#010x})",
                        proposal.shim,
                        proposal.target_pc,
                        proposal.backing_physical_start,
                        proposal.backing_physical_end
                    ));
                }
                proposal.auxiliary_backing_ranges.sort_unstable();
                proposal.auxiliary_backing_ranges.dedup();
                for &(aux_start, aux_end) in &proposal.auxiliary_backing_ranges {
                    if !aux_start.is_multiple_of(4)
                        || !aux_end.is_multiple_of(4)
                        || aux_start >= aux_end
                        || aux_start < physical_start
                        || aux_end > physical_end
                    {
                        recompiled_gap_panic(format!(
                            "dynamic host-binding proposal {:?}@{:#010x} has invalid auxiliary backing range [{aux_start:#010x}, {aux_end:#010x}) for scanned physical span [{physical_start:#010x}, {physical_end:#010x})",
                            proposal.shim, proposal.target_pc
                        ));
                    }
                }
                proposal.depends_on_targets.sort_unstable();
                proposal.depends_on_targets.dedup();
                for &dep_pc in &proposal.depends_on_targets {
                    if !dep_pc.is_multiple_of(4) {
                        recompiled_gap_panic(format!(
                            "dynamic host-binding proposal {:?}@{:#010x} has misaligned dependency target {dep_pc:#010x}",
                            proposal.shim, proposal.target_pc
                        ));
                    }
                }
                if let Some(&previous) = seen_in_scan.get(&proposal.target_pc) {
                    if previous != proposal.shim {
                        recompiled_gap_panic(format!(
                            "dynamic host-binding scan produced conflicting shims {previous:?} and {:?} at {:#010x}",
                            proposal.shim, proposal.target_pc
                        ));
                    }
                    continue;
                }
                seen_in_scan.insert(proposal.target_pc, proposal.shim);

                // Static boot-time bindings are immutable and cannot be overridden.
                if self.install.resolve_host(proposal.target_pc).is_some() {
                    let matches_static_abi = self
                        .install
                        .evidence()
                        .abi_host_catalog
                        .as_ref()
                        .is_some_and(|catalog| {
                            catalog.bindings.iter().any(|b| {
                                b.target_pc == proposal.target_pc && b.shim == proposal.shim
                            })
                        });
                    if matches_static_abi {
                        continue;
                    }
                    recompiled_gap_panic(format!(
                        "dynamic host-binding proposal {:?}@{:#010x} conflicts with immutable static host catalog",
                        proposal.shim, proposal.target_pc
                    ));
                }

                if let Some(existing) = state.active_bindings.get(&proposal.target_pc) {
                    if existing.evidence.shim == proposal.shim {
                        continue;
                    }
                    recompiled_gap_panic(format!(
                        "dynamic host-binding proposal {:?}@{:#010x} conflicts with active dynamic shim {:?}",
                        proposal.shim, proposal.target_pc, existing.evidence.shim
                    ));
                }

                let backing_sha256 = hash_backing_spans_from_snapshot(
                    physical_start,
                    &words,
                    (
                        proposal.backing_physical_start,
                        proposal.backing_physical_end,
                    ),
                    &proposal.auxiliary_backing_ranges,
                );
                pending_installs.push((proposal, backing_sha256));
            }

            // Reject contradictory recognizer output where the same scan both
            // proposes a binding at `target_pc` and reports `target_pc` as an
            // ambiguity candidate.
            for ambiguity in &outcome.ambiguities {
                for &candidate_pc in &ambiguity.candidates {
                    if let Some(&proposed_shim) = seen_in_scan.get(&candidate_pc) {
                        recompiled_gap_panic(format!(
                            "dynamic host-binding scan produced contradictory proposal {:?} and ambiguity {:?} at {candidate_pc:#010x}",
                            proposed_shim, ambiguity.shim
                        ));
                    }
                }
            }

            // Validate that every declared dependency target refers to an
            // active static/dynamic binding or a binding installed in this
            // scan.
            for (proposal, _) in &pending_installs {
                for &dep_pc in &proposal.depends_on_targets {
                    let dep_exists = self.install.resolve_host(dep_pc).is_some()
                        || state.active_bindings.contains_key(&dep_pc)
                        || seen_in_scan.contains_key(&dep_pc);
                    if !dep_exists {
                        recompiled_gap_panic(format!(
                            "dynamic host-binding proposal {:?}@{:#010x} depends on unbound target {dep_pc:#010x}",
                            proposal.shim, proposal.target_pc
                        ));
                    }
                }
            }

            for (proposal, backing_sha256) in pending_installs {
                let evidence = DynamicHostBindingEvidenceV1 {
                    scan_sequence,
                    target_pc: proposal.target_pc,
                    shim: proposal.shim,
                    backing_physical_start: proposal.backing_physical_start,
                    backing_physical_end: proposal.backing_physical_end,
                    auxiliary_backing_ranges: proposal.auxiliary_backing_ranges,
                    depends_on_targets: proposal.depends_on_targets,
                    backing_sha256,
                    generation_sha256,
                    writer_effects: abi_host_shim_writer_effects(proposal.shim),
                };
                state.active_bindings.insert(
                    proposal.target_pc,
                    ActiveDynamicHostBindingV1 {
                        callable: abi_host_shim_callable(proposal.shim),
                        evidence: evidence.clone(),
                    },
                );
                installed.push(evidence);
            }

            installed.sort_unstable_by_key(|b| (b.target_pc, b.shim));
            let mut ambiguities = outcome.ambiguities;
            for ambiguity in &mut ambiguities {
                ambiguity.candidates.sort_unstable();
                ambiguity.candidates.dedup();
                for &candidate_pc in &ambiguity.candidates {
                    let entry = state.ambiguous_candidates.entry(candidate_pc).or_default();
                    if !entry.contains(&ambiguity.shim) {
                        entry.push(ambiguity.shim);
                        entry.sort_unstable();
                    }
                }
            }
            ambiguities.sort_unstable_by_key(|a| a.shim);

            if state.scan_events.len() < DYNAMIC_HOST_BINDING_SCAN_HISTORY_CAPACITY {
                state.scan_events.push(DynamicHostBindingScanEventV1 {
                    scan_sequence,
                    trigger_pc: target_pc,
                    physical_start,
                    physical_end,
                    generation_sha256,
                    installed,
                    ambiguities,
                    invalidated,
                });
            } else {
                state.dropped_scan_events = state
                    .dropped_scan_events
                    .checked_add(1)
                    .expect("dropped dynamic host-binding scan event count overflow");
            }
        }

        self.trap_if_ambiguous_dynamic_host_target(target_pc);
        evicted_target && self.resolve_active_host(target_pc.get()).is_none()
    }

    fn evict_mutated_dynamic_bindings(
        state: &mut DynamicHostBindingStateV1,
        mem: &Rdram<'_>,
        scan_sequence: u64,
    ) -> Vec<DynamicHostBindingInvalidationEvidenceV1> {
        let mut evicted_pcs: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
        let mut invalidations = Vec::new();

        // Phase 1: direct primary or auxiliary backing-span mutations.
        for (&pc, active) in &state.active_bindings {
            if !active.has_dirty_backing() {
                continue;
            }
            let observed_sha256 = active.compute_live_backing_sha256(mem);
            if observed_sha256 != active.evidence.backing_sha256 {
                evicted_pcs.insert(pc);
                invalidations.push(DynamicHostBindingInvalidationEvidenceV1 {
                    scan_sequence,
                    target_pc: pc,
                    shim: active.evidence.shim,
                    reason: DynamicHostBindingInvalidationReasonV1::BackingMutated,
                    backing_physical_start: active.evidence.backing_physical_start,
                    backing_physical_end: active.evidence.backing_physical_end,
                    previous_backing_sha256: active.evidence.backing_sha256,
                    observed_backing_sha256: observed_sha256,
                });
            }
        }

        // Phase 2: transitive dependency cascade so evicting an anchor (e.g.
        // `osSpTaskLoad` or `osEPiWriteIo`) evicts every dependent dynamic
        // binding (`osSpTaskStartGo`, `osSpTaskYield`, Flash command roles).
        loop {
            let mut newly_evicted = Vec::new();
            for (&pc, active) in &state.active_bindings {
                if evicted_pcs.contains(&pc) {
                    continue;
                }
                if let Some(&dependency_pc) = active
                    .evidence
                    .depends_on_targets
                    .iter()
                    .find(|dep| evicted_pcs.contains(dep))
                {
                    newly_evicted.push((pc, dependency_pc));
                }
            }
            if newly_evicted.is_empty() {
                break;
            }
            for (pc, dependency_pc) in newly_evicted {
                let active = &state.active_bindings[&pc];
                let observed_sha256 = active.compute_live_backing_sha256(mem);
                evicted_pcs.insert(pc);
                invalidations.push(DynamicHostBindingInvalidationEvidenceV1 {
                    scan_sequence,
                    target_pc: pc,
                    shim: active.evidence.shim,
                    reason: DynamicHostBindingInvalidationReasonV1::DependencyEvicted {
                        dependency_pc,
                    },
                    backing_physical_start: active.evidence.backing_physical_start,
                    backing_physical_end: active.evidence.backing_physical_end,
                    previous_backing_sha256: active.evidence.backing_sha256,
                    observed_backing_sha256: observed_sha256,
                });
            }
        }

        for pc in evicted_pcs {
            state.active_bindings.remove(&pc);
        }
        invalidations
    }

    pub(super) fn dynamic_host_binding_evidence_snapshot(
        &self,
    ) -> Option<DynamicHostBindingEvidenceSnapshotV1> {
        let resolver_install_sha256 = resolver_install_definition_sha256(&self.install);
        self.dynamic_host_bindings
            .borrow()
            .as_ref()
            .map(|state| state.evidence_snapshot(resolver_install_sha256))
    }
}

/// Install a post-DMA / post-decompression dynamic host-binding recognizer on
/// the live `dynamic-mapped-runtime` canonical program.
///
/// Must be called after booting a dynamic-mapped canonical program and before
/// executing guest code that loads new generations. Static writer/release
/// authority remains rejected (`DynamicExecutionInstalled`).
pub fn install_dynamic_host_binding_recognizer_v1(
    recognizer: Box<dyn DynamicHostBindingRecognizerV1>,
) {
    let live = with_host(|host| host.canonical_recompiled_program.clone())
        .expect("dynamic host-binding recognizer requires an installed canonical catalog");
    live.install_dynamic_host_binding_recognizer(recognizer);
}

/// Copy the bounded, pointer-free, content-addressed evidence snapshot for
/// dynamic host-binding recognition on the live canonical program, or `None`
/// if no recognizer is installed.
pub fn copy_dynamic_host_binding_evidence_v1() -> Option<DynamicHostBindingEvidenceSnapshotV1> {
    let live = with_host(|host| host.canonical_recompiled_program.clone())?;
    live.dynamic_host_binding_evidence_snapshot()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_ENTRY_PC: u32 = 0x8000_7000;
    const DYNAMIC_SHIM_PC: u32 = 0x8000_9000;
    const DYNAMIC_SHIM_PA: u32 = DYNAMIC_SHIM_PC & 0x1fff_ffff;
    /// Synthetic marker word placed at the dynamically loaded routine entry;
    /// `0x4800_0000` (`mfc2`) is an unsupported instruction that faults loudly
    /// if guest dynamic execution ever enters it without binding the host shim.
    const SENTINEL_UNSUPPORTED_WORD: u32 = 0x4800_0000;
    const SENTINEL_SECOND_LINE_WORD: u32 = 0x2403_1234;
    const SENTINEL_REPLACEMENT_WORD: u32 = 0x2403_5678;

    fn jal_word(target: u32) -> u32 {
        (3 << 26) | ((target >> 2) & 0x03ff_ffff)
    }

    fn put_word_storage(storage: &mut [u8], physical: u32, word: u32) {
        let base = physical as usize;
        storage[base..base + 4].copy_from_slice(&word.to_le_bytes());
    }

    fn entry_handoff_runner(
        _entry: ExecutionKey,
        _budget: InstructionBudget,
        _ctx: &mut RsContext,
        _mem: &mut Rdram<'_>,
    ) -> fn64_cpu_runtime::BlockRun {
        fn64_cpu_runtime::BlockRun::new(
            BlockExit::ResolveTransfer {
                source_bank: BankId::new(0xd001),
                target_pc: GuestPc::new(TEST_ENTRY_PC),
            },
            1,
        )
    }

    fn test_boot_context(entry_pc: u32) -> BootContext {
        if with_host(|host| host.device_fabric.tv_type()).is_none() {
            crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
        }
        if with_host(|host| host.installed_rom).is_none() {
            crate::load_rom(vec![0; 0x100]);
        }
        let rom_sha256 = with_host(|host| {
            host.installed_rom
                .expect("test ROM was installed above")
                .sha256
        });
        let mut gprs = [0u64; 32];
        gprs[29] = 0xffff_ffff_8000_f000;
        gprs[31] = u64::from(THREAD_RETURN_SENTINEL);
        let mut cp0 = [0u64; 32];
        cp0[1] = 31;
        cp0[12] = 0x3400_0000;
        BootContext {
            schema: fn64_cpu_runtime::BOOT_CONTEXT_SCHEMA_V1.to_string(),
            producer: "dynamic-bindings-unit-test".to_string(),
            normalized_rom_sha256: fn64_cpu_runtime::Sha256Digest::from_bytes(rom_sha256),
            cic: fn64_cpu_runtime::BootCicIdentity {
                ipl3_sha256: fn64_cpu_runtime::Sha256Digest::from_bytes([0x22; 32]),
            },
            region: fn64_cpu_runtime::BootRegion {
                destination_code: b'E',
                tv_standard: BootTvStandard::Ntsc,
            },
            entry_pc,
            gprs,
            hi: 0,
            lo: 0,
            cp0: fn64_cpu_runtime::BootCop0Context { registers: cp0 },
        }
    }

    fn install_dynamic_test_program(
        static_bindings: Vec<AbiHostShimBindingV1>,
        storage: &mut [u8],
    ) {
        const BOOT_STUB_PC: u32 = 0x8000_6000;
        with_executor(|executor| *executor = fn64_runtime::Executor::new());
        with_host(|host| *host = crate::HostState::default());
        crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
        let bank = BankId::new(0xd001);
        let mut program = BlockProgram::new();
        program
            .register(
                CodeBank::new(bank, GuestPc::new(BOOT_STUB_PC), vec![0]).unwrap(),
                GeneratedBankRunner::new_with_artifact_identity(
                    bank,
                    entry_handoff_runner,
                    ProgramArtifactIdentity::new([0x33; 32]),
                ),
            )
            .unwrap();
        let entry = ExecutionKey::new(bank, GuestPc::new(BOOT_STUB_PC));
        let catalog_program =
            CatalogBlockProgramV1::new(program, entry, InstructionBudget::new(64).unwrap())
                .unwrap();
        let host_catalog = issue_abi_host_function_catalog_v1(static_bindings).unwrap();
        let resolver = CatalogResolverInstallV1::new_with_abi_host_catalog(
            catalog_program,
            host_catalog,
            ProgramArtifactIdentity::new([0x44; 32]),
        );
        // SAFETY: `storage` lives for the entire duration of the test below.
        unsafe {
            boot_thread0_catalog_program_with_dynamic_mapped_v1(
                storage.as_mut_ptr(),
                storage.len(),
                resolver,
                test_boot_context(BOOT_STUB_PC),
                0xd100,
                10,
            );
        }
    }

    struct SentinelRecognizer {
        shim: AbiHostShimV1,
        backing_bytes: u32,
    }

    impl DynamicHostBindingRecognizerV1 for SentinelRecognizer {
        fn recognizer_id(&self) -> &'static str {
            "test.sentinel-recognizer.v1"
        }

        fn recognize(
            &self,
            input: &DynamicHostBindingScanInputV1<'_>,
        ) -> Result<DynamicHostBindingScanOutcomeV1, String> {
            let mut proposals = Vec::new();
            for (idx, &word) in input.words.iter().enumerate() {
                if word == SENTINEL_UNSUPPORTED_WORD {
                    let target_pc = input.va_start + (idx as u32) * 4;
                    let backing_start = input.physical_start + (idx as u32) * 4;
                    let backing_end = (backing_start + self.backing_bytes).min(input.physical_end);
                    proposals.push(DynamicHostBindingProposalV1 {
                        target_pc,
                        shim: self.shim,
                        backing_physical_start: backing_start,
                        backing_physical_end: backing_end,
                        auxiliary_backing_ranges: Vec::new(),
                        depends_on_targets: Vec::new(),
                    });
                }
            }
            Ok(DynamicHostBindingScanOutcomeV1 {
                proposals,
                ambiguities: Vec::new(),
            })
        }
    }

    fn run_post_decompression_scenario() -> DynamicHostBindingEvidenceSnapshotV1 {
        let mut storage = vec![0u8; 0x10000];
        let code = [
            0x3c08_8000, // lui $t0, 0x8000
            0x3508_9000, // ori $t0, $t0, 0x9000
            0x3c09_4800, // lui $t1, 0x4800 (SENTINEL_UNSUPPORTED_WORD)
            0xad09_0000, // sw $t1, 0($t0)
            0x3c09_2403, // lui $t1, 0x2403
            0x3529_1234, // ori $t1, $t1, 0x1234 (SENTINEL_SECOND_LINE_WORD)
            0xad09_0040, // sw $t1, 0x40($t0)
            0x27bd_ffe8, // addiu $sp, $sp, -24
            0xafbf_0014, // sw $ra, 20($sp)
            jal_word(DYNAMIC_SHIM_PC),
            0x0000_0000, // nop
            jal_word(DYNAMIC_SHIM_PC),
            0x0000_0000, // nop
            0x8fbf_0014, // lw $ra, 20($sp)
            0x03e0_0008, // jr $ra
            0x27bd_0018, // addiu $sp, $sp, 24
        ];
        for (idx, &word) in code.iter().enumerate() {
            put_word_storage(
                &mut storage,
                (TEST_ENTRY_PC & 0x1fff_ffff) + (idx as u32) * 4,
                word,
            );
        }

        install_dynamic_test_program(Vec::new(), &mut storage);
        install_dynamic_host_binding_recognizer_v1(Box::new(SentinelRecognizer {
            shim: AbiHostShimV1::OsSiDeviceBusy,
            backing_bytes: 0x44,
        }));

        // Static writer authority must remain rejected with recognizer installed.
        let live = with_host(|host| host.canonical_recompiled_program.clone()).unwrap();
        assert_eq!(
            live.begin_cpu_writer_runtime_trace_epoch().unwrap_err(),
            CpuWriterRuntimeStateErrorV1::DynamicExecutionInstalled
        );

        crate::run_to_idle();
        assert!(crate::is_thread_dead(0xd100));

        let evidence = copy_dynamic_host_binding_evidence_v1()
            .expect("dynamic host-binding evidence must be present");
        assert!(evidence.has_valid_evidence_hash());
        assert_eq!(evidence.recognizer_id, "test.sentinel-recognizer.v1");
        assert_eq!(
            evidence.total_scans, 1,
            "second call must not rescan clean pages"
        );
        assert_eq!(evidence.total_invalidations, 0);
        assert_eq!(evidence.active_bindings.len(), 1);
        assert_eq!(evidence.active_bindings[0].target_pc, DYNAMIC_SHIM_PC);
        assert_eq!(
            evidence.active_bindings[0].shim,
            AbiHostShimV1::OsSiDeviceBusy
        );
        assert_eq!(
            evidence.active_bindings[0].backing_physical_start,
            DYNAMIC_SHIM_PA
        );
        assert_eq!(
            evidence.active_bindings[0].backing_physical_end,
            DYNAMIC_SHIM_PA + 0x44
        );
        assert_eq!(
            evidence.active_bindings[0].writer_effects,
            vec![WriterChannel::HostAbi]
        );
        assert_eq!(evidence.scan_events.len(), 1);
        assert_eq!(
            evidence.scan_events[0].trigger_pc,
            GuestPc::new(DYNAMIC_SHIM_PC)
        );
        assert_eq!(evidence.scan_events[0].installed.len(), 1);

        with_executor(|executor| *executor = fn64_runtime::Executor::new());
        with_host(|host| *host = crate::HostState::default());
        evidence
    }

    #[test]
    fn post_decompression_binding_installs_before_first_execution_and_is_deterministic() {
        let first = run_post_decompression_scenario();
        let second = run_post_decompression_scenario();
        assert_eq!(
            first, second,
            "dynamic host-binding evidence must be deterministic"
        );
    }

    #[test]
    fn overwriting_non_entry_backing_line_evicts_stale_dynamic_binding() {
        let mut storage = vec![0u8; 0x10000];
        let code = [
            0x3c08_8000, // lui $t0, 0x8000
            0x3508_9000, // ori $t0, $t0, 0x9000
            0x3c09_4800, // lui $t1, 0x4800
            0xad09_0000, // sw $t1, 0($t0)
            0x3c09_2403, // lui $t1, 0x2403
            0x3529_1234, // ori $t1, $t1, 0x1234
            0xad09_0040, // sw $t1, 0x40($t0)
            0x27bd_ffe8, // addiu $sp, $sp, -24
            0xafbf_0014, // sw $ra, 20($sp)
            jal_word(DYNAMIC_SHIM_PC),
            0x0000_0000, // nop
            // Overwrite 0x8000_9000..0x8000_900c with valid guest routine returning 0x42
            0x3c08_8000, // lui $t0, 0x8000
            0x3508_9000, // ori $t0, $t0, 0x9000
            0x3c09_2402, // lui $t1, 0x2402
            0x3529_0042, // ori $t1, $t1, 0x0042 (addiu $v0, $zero, 0x42)
            0xad09_0000, // sw $t1, 0($t0)
            0x3c09_03e0, // lui $t1, 0x03e0
            0x3529_0008, // ori $t1, $t1, 0x0008 (jr $ra)
            0xad09_0004, // sw $t1, 4($t0)
            0xad00_0008, // sw $zero, 8($t0) (nop)
            jal_word(DYNAMIC_SHIM_PC),
            0x0000_0000, // nop
            0x3c08_8000, // lui $t0, 0x8000
            0x3508_8000, // ori $t0, $t0, 0x8000
            0xad02_0000, // sw $v0, 0($t0)
            0x8fbf_0014, // lw $ra, 20($sp)
            0x03e0_0008, // jr $ra
            0x27bd_0018, // addiu $sp, $sp, 24
        ];
        for (idx, &word) in code.iter().enumerate() {
            put_word_storage(
                &mut storage,
                (TEST_ENTRY_PC & 0x1fff_ffff) + (idx as u32) * 4,
                word,
            );
        }

        install_dynamic_test_program(Vec::new(), &mut storage);
        install_dynamic_host_binding_recognizer_v1(Box::new(SentinelRecognizer {
            shim: AbiHostShimV1::OsSiDeviceBusy,
            backing_bytes: 0x44,
        }));

        crate::run_to_idle();
        assert!(crate::is_thread_dead(0xd100));

        let view = fn64_runtime::RdramView::from_storage(&storage);
        assert_eq!(
            view.read_u32(RdramAddr::from_offset(0x8000)),
            0x42,
            "mutated backing must evict stale dynamic host binding and execute new guest code"
        );
        let evidence = copy_dynamic_host_binding_evidence_v1().unwrap();
        assert!(evidence.has_valid_evidence_hash());
        assert_eq!(evidence.total_scans, 2);
        assert_eq!(evidence.total_invalidations, 1);
        assert!(evidence.active_bindings.is_empty());
        assert_eq!(evidence.invalidations.len(), 1);
        assert_eq!(evidence.invalidations[0].target_pc, DYNAMIC_SHIM_PC);
        assert_eq!(
            evidence.invalidations[0].reason,
            DynamicHostBindingInvalidationReasonV1::BackingMutated
        );

        with_executor(|executor| *executor = fn64_runtime::Executor::new());
        with_host(|host| *host = crate::HostState::default());
    }

    #[test]
    fn non_entry_backing_line_mutation_triggers_immediate_rescan_and_rebinds_or_evicts() {
        // Proves M1: when ONLY a non-entry line (+0x40) of an active binding's
        // backing span is mutated (leaving entry line +0x00 clean):
        // 1. If the new word at +0x40 matches a replacement shim, the eviction
        //    immediately re-scans and installs the replacement shim instead of
        //    permanently dropping the binding.
        // 2. If the new word at +0x40 matches no shim, the eviction + rescan
        //    leaves the address unbound and executes guest code cleanly.
        struct ReplacementSecondLineRecognizer;
        impl DynamicHostBindingRecognizerV1 for ReplacementSecondLineRecognizer {
            fn recognizer_id(&self) -> &'static str {
                "test.replacement-second-line-recognizer.v1"
            }

            fn recognize(
                &self,
                input: &DynamicHostBindingScanInputV1<'_>,
            ) -> Result<DynamicHostBindingScanOutcomeV1, String> {
                let mut proposals = Vec::new();
                for (idx, &word) in input.words.iter().enumerate() {
                    if word == 0x2402_0077 {
                        let second = input.words.get(idx + 16).copied();
                        let shim = match second {
                            Some(SENTINEL_SECOND_LINE_WORD) => Some(AbiHostShimV1::OsSiDeviceBusy),
                            Some(SENTINEL_REPLACEMENT_WORD) => Some(AbiHostShimV1::OsGetThreadPri),
                            _ => None,
                        };
                        if let Some(shim) = shim {
                            let target_pc = input.va_start + (idx as u32) * 4;
                            let start = input.physical_start + (idx as u32) * 4;
                            proposals.push(DynamicHostBindingProposalV1 {
                                target_pc,
                                shim,
                                backing_physical_start: start,
                                backing_physical_end: start + 0x44,
                                auxiliary_backing_ranges: Vec::new(),
                                depends_on_targets: Vec::new(),
                            });
                        }
                    }
                }
                Ok(DynamicHostBindingScanOutcomeV1 {
                    proposals,
                    ambiguities: Vec::new(),
                })
            }
        }

        let mut storage = vec![0u8; 0x10000];
        let code = [
            0x3c08_8000, // lui $t0, 0x8000
            0x3508_9000, // ori $t0, $t0, 0x9000
            0x3c09_2402, // lui $t1, 0x2402
            0x3529_0077, // ori $t1, $t1, 0x0077 (addiu $v0, $zero, 0x77)
            0xad09_0000, // sw $t1, 0($t0)
            0x3c09_03e0, // lui $t1, 0x03e0
            0x3529_0008, // ori $t1, $t1, 0x0008 (jr $ra)
            0xad09_0004, // sw $t1, 4($t0)
            0xad00_0008, // sw $zero, 8($t0) (nop)
            0x3c09_2403, // lui $t1, 0x2403
            0x3529_1234, // ori $t1, $t1, 0x1234 (SENTINEL_SECOND_LINE_WORD)
            0xad09_0040, // sw $t1, 0x40($t0)
            0x27bd_ffe8, // addiu $sp, $sp, -24
            0xafbf_0014, // sw $ra, 20($sp)
            // Call 1: binds OsSiDeviceBusy -> returns 0
            jal_word(DYNAMIC_SHIM_PC),
            0x0000_0000, // nop
            0x3c08_8000, // lui $t0, 0x8000
            0x3508_8000, // ori $t0, $t0, 0x8000
            0xad02_0000, // sw $v0, 0($t0) (expect 0)
            // Mutate ONLY +0x40 to SENTINEL_REPLACEMENT_WORD (entry line stays clean!)
            0x3c08_8000, // lui $t0, 0x8000
            0x3508_9000, // ori $t0, $t0, 0x9000
            0x3c09_2403, // lui $t1, 0x2403
            0x3529_5678, // ori $t1, $t1, 0x5678 (SENTINEL_REPLACEMENT_WORD)
            0xad09_0040, // sw $t1, 0x40($t0)
            // Call 2: must evict OsSiDeviceBusy AND immediately rescan to bind
            // OsGetThreadPri (passing $a0 = 0 returns current thread priority = 10!)
            jal_word(DYNAMIC_SHIM_PC),
            0x0000_2021, // addu $a0, $zero, $zero
            0x3c08_8000, // lui $t0, 0x8000
            0x3508_8000, // ori $t0, $t0, 0x8000
            0xad02_0004, // sw $v0, 4($t0) (expect 10)
            // Mutate ONLY +0x40 to 0 (entry line stays clean!)
            0x3c08_8000, // lui $t0, 0x8000
            0x3508_9000, // ori $t0, $t0, 0x9000
            0xad00_0040, // sw $zero, 0x40($t0)
            // Call 3: must evict OsGetThreadPri, rescan -> unbound -> guest returns 0x77
            jal_word(DYNAMIC_SHIM_PC),
            0x0000_0000, // nop
            0x3c08_8000, // lui $t0, 0x8000
            0x3508_8000, // ori $t0, $t0, 0x8000
            0xad02_0008, // sw $v0, 8($t0) (expect 0x77)
            0x8fbf_0014, // lw $ra, 20($sp)
            0x03e0_0008, // jr $ra
            0x27bd_0018, // addiu $sp, $sp, 24
        ];
        for (idx, &word) in code.iter().enumerate() {
            put_word_storage(
                &mut storage,
                (TEST_ENTRY_PC & 0x1fff_ffff) + (idx as u32) * 4,
                word,
            );
        }

        install_dynamic_test_program(Vec::new(), &mut storage);
        install_dynamic_host_binding_recognizer_v1(Box::new(ReplacementSecondLineRecognizer));

        crate::run_to_idle();
        assert!(crate::is_thread_dead(0xd100));

        let view = fn64_runtime::RdramView::from_storage(&storage);
        assert_eq!(view.read_u32(RdramAddr::from_offset(0x8000)), 0);
        assert_eq!(
            view.read_u32(RdramAddr::from_offset(0x8004)),
            10,
            "fast-path eviction must immediately rescan and install replacement shim"
        );
        assert_eq!(view.read_u32(RdramAddr::from_offset(0x8008)), 0x77);
        let evidence = copy_dynamic_host_binding_evidence_v1().unwrap();
        assert!(evidence.has_valid_evidence_hash());
        assert_eq!(evidence.total_scans, 3);
        assert_eq!(evidence.total_invalidations, 2);
        assert_eq!(evidence.invalidations[0].scan_sequence, 1);
        assert_eq!(evidence.invalidations[1].scan_sequence, 2);
        assert!(evidence.active_bindings.is_empty());

        with_executor(|executor| *executor = fn64_runtime::Executor::new());
        with_host(|host| *host = crate::HostState::default());
    }

    #[test]
    fn auxiliary_backing_mutation_and_dependency_eviction_cascade_and_rearm() {
        // Proves M2 + M1:
        // - Anchor binding A at 0x8000_9000 declares auxiliary backing at 0x8000_9100.
        // - Dependent binding B at 0x8000_b000 (separate non-adjacent page!)
        //   declares `depends_on_targets: vec![0x8000_9000]`.
        // - Mutating A's auxiliary span (0x8000_9100) evicts A AND transitively
        //   evicts B when A is reached, and re-arms B's entry line so B rescans
        //   when called later.
        const DEP_SHIM_PC: u32 = 0x8000_b000;
        const DEP_SHIM_PA: u32 = DEP_SHIM_PC & 0x1fff_ffff;
        const AUX_PA: u32 = 0x9100;

        struct AnchorAndDependentRecognizer;
        impl DynamicHostBindingRecognizerV1 for AnchorAndDependentRecognizer {
            fn recognizer_id(&self) -> &'static str {
                "test.anchor-dependent-recognizer.v1"
            }

            fn recognize(
                &self,
                input: &DynamicHostBindingScanInputV1<'_>,
            ) -> Result<DynamicHostBindingScanOutcomeV1, String> {
                let mut proposals = Vec::new();
                // Anchor at DYNAMIC_SHIM_PC when word[0] == 0x2402_0011 and aux word == 0x1111_2222.
                if input.physical_start <= DYNAMIC_SHIM_PA && AUX_PA + 4 <= input.physical_end {
                    let idx = ((DYNAMIC_SHIM_PA - input.physical_start) / 4) as usize;
                    let aux_idx = ((AUX_PA - input.physical_start) / 4) as usize;
                    if input.words[idx] == 0x2402_0011 && input.words[aux_idx] == 0x1111_2222 {
                        proposals.push(DynamicHostBindingProposalV1 {
                            target_pc: DYNAMIC_SHIM_PC,
                            shim: AbiHostShimV1::OsSiDeviceBusy,
                            backing_physical_start: DYNAMIC_SHIM_PA,
                            backing_physical_end: DYNAMIC_SHIM_PA + 12,
                            auxiliary_backing_ranges: vec![(AUX_PA, AUX_PA + 4)],
                            depends_on_targets: Vec::new(),
                        });
                    }
                }
                // Dependent at DEP_SHIM_PC when anchor is active (or proposed) and word == 0x2402_0022.
                let anchor_active = input
                    .active_bindings
                    .iter()
                    .any(|b| b.target_pc == DYNAMIC_SHIM_PC)
                    || proposals.iter().any(|p| p.target_pc == DYNAMIC_SHIM_PC);
                if anchor_active
                    && input.physical_start <= DEP_SHIM_PA
                    && DEP_SHIM_PA + 12 <= input.physical_end
                {
                    let idx = ((DEP_SHIM_PA - input.physical_start) / 4) as usize;
                    if input.words[idx] == 0x2402_0022 {
                        proposals.push(DynamicHostBindingProposalV1 {
                            target_pc: DEP_SHIM_PC,
                            shim: AbiHostShimV1::OsGetThreadPri,
                            backing_physical_start: DEP_SHIM_PA,
                            backing_physical_end: DEP_SHIM_PA + 12,
                            auxiliary_backing_ranges: Vec::new(),
                            depends_on_targets: vec![DYNAMIC_SHIM_PC],
                        });
                    }
                }
                Ok(DynamicHostBindingScanOutcomeV1 {
                    proposals,
                    ambiguities: Vec::new(),
                })
            }
        }

        let mut storage = vec![0u8; 0x10000];
        // Pre-populate anchor routine (guest returns 0x11), aux word, and dependent (guest returns 0x22).
        put_word_storage(&mut storage, DYNAMIC_SHIM_PA, 0x2402_0011);
        put_word_storage(&mut storage, DYNAMIC_SHIM_PA + 4, 0x03e0_0008);
        put_word_storage(&mut storage, DYNAMIC_SHIM_PA + 8, 0x0000_0000);
        put_word_storage(&mut storage, AUX_PA, 0x1111_2222);
        put_word_storage(&mut storage, DEP_SHIM_PA, 0x2402_0022);
        put_word_storage(&mut storage, DEP_SHIM_PA + 4, 0x03e0_0008);
        put_word_storage(&mut storage, DEP_SHIM_PA + 8, 0x0000_0000);

        let code = [
            0x27bd_ffe8,
            0xafbf_0014,
            // Call A (binds A -> returns 0) and B (binds B depending on A -> returns 10)
            jal_word(DYNAMIC_SHIM_PC),
            0x0000_0000,
            jal_word(DEP_SHIM_PC),
            0x0000_2021, // $a0 = 0
            0x3c08_8000,
            0x3508_8000,
            0xad02_0000, // store B bound result (10)
            // Mutate ONLY A's auxiliary backing word at 0x8000_9100!
            0x3c08_8000,
            0x3508_9100,
            0xad00_0000, // sw $zero, 0($t0)
            // Call B directly (B's own bytes on page 0xb are untouched, but its
            // dependency A's auxiliary backing mutated -> must cascade-evict A
            // and B, so B runs as guest and returns 0x22!).
            jal_word(DEP_SHIM_PC),
            0x0000_2021,
            0x3c08_8000,
            0x3508_8000,
            0xad02_0004, // store B evicted guest result (0x22)
            // Call A -> A was evicted and re-armed, so it rescans and runs guest returning 0x11.
            jal_word(DYNAMIC_SHIM_PC),
            0x0000_0000,
            0x3c08_8000,
            0x3508_8000,
            0xad02_0008, // store A evicted guest result (0x11)
            0x8fbf_0014,
            0x03e0_0008,
            0x27bd_0018,
        ];
        for (idx, &word) in code.iter().enumerate() {
            put_word_storage(
                &mut storage,
                (TEST_ENTRY_PC & 0x1fff_ffff) + (idx as u32) * 4,
                word,
            );
        }

        install_dynamic_test_program(Vec::new(), &mut storage);
        install_dynamic_host_binding_recognizer_v1(Box::new(AnchorAndDependentRecognizer));
        fn64_cpu_runtime::notify_pi_dma_write(DYNAMIC_SHIM_PA, 0x104);
        fn64_cpu_runtime::notify_pi_dma_write(DEP_SHIM_PA, 12);

        crate::run_to_idle();
        assert!(crate::is_thread_dead(0xd100));

        let view = fn64_runtime::RdramView::from_storage(&storage);
        assert_eq!(view.read_u32(RdramAddr::from_offset(0x8000)), 10);
        assert_eq!(view.read_u32(RdramAddr::from_offset(0x8004)), 0x22);
        assert_eq!(view.read_u32(RdramAddr::from_offset(0x8008)), 0x11);
        let evidence = copy_dynamic_host_binding_evidence_v1().unwrap();
        assert!(evidence.has_valid_evidence_hash());
        assert_eq!(evidence.total_invalidations, 2);
        assert!(evidence
            .invalidations
            .iter()
            .any(|inv| inv.target_pc == DYNAMIC_SHIM_PC
                && inv.reason == DynamicHostBindingInvalidationReasonV1::BackingMutated));
        assert!(evidence
            .invalidations
            .iter()
            .any(|inv| inv.target_pc == DEP_SHIM_PC
                && inv.reason
                    == DynamicHostBindingInvalidationReasonV1::DependencyEvicted {
                        dependency_pc: DYNAMIC_SHIM_PC
                    }));
        assert!(evidence.active_bindings.is_empty());

        with_executor(|executor| *executor = fn64_runtime::Executor::new());
        with_host(|host| *host = crate::HostState::default());
    }

    #[test]
    fn non_code_writer_channels_do_not_dirty_lines() {
        // Proves M4: RDP framebuffer, RSP writeback, SI DMA, and SP DMA writes
        // must not dirty code-generation lines, while CPU/PI/HostAbi/Bootstrap
        // writes do.
        reset_dirty_line_tracker(true);
        for channel in [
            WriterChannel::RdpRenderer,
            WriterChannel::RspExecutionOrHleWriteback,
            WriterChannel::SiDma,
            WriterChannel::SpDma,
        ] {
            note_physical_write_if_armed(GuestWriteEvent::Range {
                channel,
                physical_offset: 0x4000,
                len: 0x100,
            });
            assert!(
                !is_line_dirty(0x4000),
                "non-code channel {channel:?} must not mark dirty lines"
            );
        }
        for (idx, channel) in [
            WriterChannel::CpuInstructionStore,
            WriterChannel::PiDma,
            WriterChannel::HostAbi,
            WriterChannel::BootstrapOrImport,
        ]
        .into_iter()
        .enumerate()
        {
            let pa = 0x5000 + (idx as u32) * 0x100;
            note_physical_write_if_armed(GuestWriteEvent::Range {
                channel,
                physical_offset: pa,
                len: 4,
            });
            assert!(
                is_line_dirty(pa),
                "code-producing channel {channel:?} must mark dirty lines"
            );
        }
        reset_dirty_line_tracker(false);
    }

    #[test]
    fn post_pi_dma_notification_triggers_dynamic_recognition_before_first_call() {
        let mut storage = vec![0u8; 0x10000];
        let code = [
            0x27bd_ffe8, // addiu $sp, $sp, -24
            0xafbf_0014, // sw $ra, 20($sp)
            jal_word(DYNAMIC_SHIM_PC),
            0x0000_0000, // nop
            0x8fbf_0014, // lw $ra, 20($sp)
            0x03e0_0008, // jr $ra
            0x27bd_0018, // addiu $sp, $sp, 24
        ];
        for (idx, &word) in code.iter().enumerate() {
            put_word_storage(
                &mut storage,
                (TEST_ENTRY_PC & 0x1fff_ffff) + (idx as u32) * 4,
                word,
            );
        }
        // Simulate a PI DMA writing the sentinel routine into 0x8000_9000 after boot.
        put_word_storage(&mut storage, DYNAMIC_SHIM_PA, SENTINEL_UNSUPPORTED_WORD);

        install_dynamic_test_program(Vec::new(), &mut storage);
        install_dynamic_host_binding_recognizer_v1(Box::new(SentinelRecognizer {
            shim: AbiHostShimV1::OsSiDeviceBusy,
            backing_bytes: 4,
        }));
        fn64_cpu_runtime::notify_pi_dma_write(DYNAMIC_SHIM_PA, 4);

        crate::run_to_idle();
        assert!(crate::is_thread_dead(0xd100));
        let evidence = copy_dynamic_host_binding_evidence_v1().unwrap();
        assert!(evidence.has_valid_evidence_hash());
        assert_eq!(evidence.total_scans, 1);
        assert_eq!(evidence.active_bindings.len(), 1);
        assert_eq!(evidence.active_bindings[0].target_pc, DYNAMIC_SHIM_PC);

        with_executor(|executor| *executor = fn64_runtime::Executor::new());
        with_host(|host| *host = crate::HostState::default());
    }

    #[test]
    fn ambiguity_allows_unrelated_calls_traps_on_ambiguous_candidate_and_static_override_traps() {
        const UNRELATED_PC: u32 = 0x8000_9800;
        const UNRELATED_PA: u32 = UNRELATED_PC & 0x1fff_ffff;

        struct AmbiguityRecognizer;
        impl DynamicHostBindingRecognizerV1 for AmbiguityRecognizer {
            fn recognizer_id(&self) -> &'static str {
                "test.ambiguity-recognizer.v1"
            }

            fn recognize(
                &self,
                _input: &DynamicHostBindingScanInputV1<'_>,
            ) -> Result<DynamicHostBindingScanOutcomeV1, String> {
                Ok(DynamicHostBindingScanOutcomeV1 {
                    proposals: Vec::new(),
                    ambiguities: vec![DynamicHostBindingAmbiguityV1 {
                        shim: AbiHostShimV1::OsSpTaskLoad,
                        candidates: vec![DYNAMIC_SHIM_PC, 0x8000_9400],
                    }],
                })
            }
        }

        // Part 1: Calling an UNRELATED routine in the same generation succeeds
        // and records the ambiguity without guessing.
        let mut storage = vec![0u8; 0x10000];
        let unrelated_caller = [
            0x27bd_ffe8,
            0xafbf_0014,
            jal_word(UNRELATED_PC),
            0x0000_0000,
            0x3c08_8000,
            0x3508_8000,
            0xad02_0000,
            0x8fbf_0014,
            0x03e0_0008,
            0x27bd_0018,
        ];
        for (idx, &word) in unrelated_caller.iter().enumerate() {
            put_word_storage(
                &mut storage,
                (TEST_ENTRY_PC & 0x1fff_ffff) + (idx as u32) * 4,
                word,
            );
        }
        put_word_storage(&mut storage, UNRELATED_PA, 0x2402_0055);
        put_word_storage(&mut storage, UNRELATED_PA + 4, 0x03e0_0008);
        put_word_storage(&mut storage, UNRELATED_PA + 8, 0x0000_0000);

        install_dynamic_test_program(Vec::new(), &mut storage);
        install_dynamic_host_binding_recognizer_v1(Box::new(AmbiguityRecognizer));
        fn64_cpu_runtime::notify_pi_dma_write(UNRELATED_PA, 12);

        crate::run_to_idle();
        assert!(crate::is_thread_dead(0xd100));
        let view = fn64_runtime::RdramView::from_storage(&storage);
        assert_eq!(view.read_u32(RdramAddr::from_offset(0x8000)), 0x55);
        let evidence = copy_dynamic_host_binding_evidence_v1().unwrap();
        assert!(evidence.has_valid_evidence_hash());
        assert!(evidence.active_bindings.is_empty());
        assert_eq!(
            evidence.scan_events[0].ambiguities,
            vec![DynamicHostBindingAmbiguityV1 {
                shim: AbiHostShimV1::OsSpTaskLoad,
                candidates: vec![DYNAMIC_SHIM_PC, 0x8000_9400],
            }]
        );

        // Part 2 (M3): Calling an AMBIGUOUS candidate PC must trap loudly
        // instead of silently falling back to guest execution.
        let mut storage_ambig = vec![0u8; 0x10000];
        let ambig_caller = [
            0x27bd_ffe8,
            0xafbf_0014,
            jal_word(DYNAMIC_SHIM_PC),
            0x0000_0000,
            0x8fbf_0014,
            0x03e0_0008,
            0x27bd_0018,
        ];
        for (idx, &word) in ambig_caller.iter().enumerate() {
            put_word_storage(
                &mut storage_ambig,
                (TEST_ENTRY_PC & 0x1fff_ffff) + (idx as u32) * 4,
                word,
            );
        }
        put_word_storage(&mut storage_ambig, DYNAMIC_SHIM_PA, 0x2402_0055);
        put_word_storage(&mut storage_ambig, DYNAMIC_SHIM_PA + 4, 0x03e0_0008);
        put_word_storage(&mut storage_ambig, DYNAMIC_SHIM_PA + 8, 0x0000_0000);

        install_dynamic_test_program(Vec::new(), &mut storage_ambig);
        install_dynamic_host_binding_recognizer_v1(Box::new(AmbiguityRecognizer));
        fn64_cpu_runtime::notify_pi_dma_write(DYNAMIC_SHIM_PA, 12);

        let ambig_result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(crate::run_to_idle));
        assert!(
            ambig_result.is_err(),
            "calling an ambiguous dynamic host-binding candidate must trap loudly"
        );

        // Part 3: Attempting to override an immutable static binding traps loudly.
        let mut storage2 = vec![0u8; 0x10000];
        for (idx, &word) in ambig_caller.iter().enumerate() {
            put_word_storage(
                &mut storage2,
                (TEST_ENTRY_PC & 0x1fff_ffff) + (idx as u32) * 4,
                word,
            );
        }
        put_word_storage(&mut storage2, DYNAMIC_SHIM_PA, SENTINEL_UNSUPPORTED_WORD);
        install_dynamic_test_program(
            vec![AbiHostShimBindingV1 {
                target_pc: DYNAMIC_SHIM_PC,
                shim: AbiHostShimV1::OsGetThreadPri,
            }],
            &mut storage2,
        );
        install_dynamic_host_binding_recognizer_v1(Box::new(SentinelRecognizer {
            shim: AbiHostShimV1::OsSiDeviceBusy,
            backing_bytes: 4,
        }));
        fn64_cpu_runtime::notify_pi_dma_write(DYNAMIC_SHIM_PA, 4);

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(crate::run_to_idle));
        assert!(
            result.is_err(),
            "conflicting dynamic proposal against immutable static binding must trap loudly"
        );

        with_executor(|executor| *executor = fn64_runtime::Executor::new());
        with_host(|host| *host = crate::HostState::default());
    }

    #[test]
    fn host_call_suspended_at_checkpoint_evicts_overwritten_dynamic_binding_before_invoke() {
        // Forces the exact interleaving closed at `runners.rs` `BlockExit::HostCall`:
        // 1. Slice resolves `jal DYNAMIC_SHIM_PC` to the active dynamic binding and
        //    yields at `InstructionCheckpoint` before invoking the host shim.
        // 2. While parked, an external writer overwrites `DYNAMIC_SHIM_PC` with
        //    plain guest code returning `0x99`.
        // 3. On resume, `BlockExit::HostCall` re-validates `DYNAMIC_SHIM_PC`,
        //    evicts the stale dynamic binding, and executes the new guest routine.
        let mut storage = vec![0u8; 0x10000];
        let code = [
            0x27bd_ffe8, // addiu $sp, $sp, -24
            0xafbf_0014, // sw $ra, 20($sp)
            jal_word(DYNAMIC_SHIM_PC),
            0x0000_0000, // nop
            0x3c08_8000, // lui $t0, 0x8000
            0x3508_8000, // ori $t0, $t0, 0x8000
            0xad02_0000, // sw $v0, 0($t0)
            0x8fbf_0014, // lw $ra, 20($sp)
            0x03e0_0008, // jr $ra
            0x27bd_0018, // addiu $sp, $sp, 24
        ];
        for (idx, &word) in code.iter().enumerate() {
            put_word_storage(
                &mut storage,
                (TEST_ENTRY_PC & 0x1fff_ffff) + (idx as u32) * 4,
                word,
            );
        }
        put_word_storage(&mut storage, DYNAMIC_SHIM_PA, SENTINEL_UNSUPPORTED_WORD);

        install_dynamic_test_program(Vec::new(), &mut storage);
        install_dynamic_host_binding_recognizer_v1(Box::new(SentinelRecognizer {
            shim: AbiHostShimV1::OsSiDeviceBusy,
            backing_bytes: 4,
        }));
        fn64_cpu_runtime::notify_pi_dma_write(DYNAMIC_SHIM_PA, 4);

        // Step 1 stops at the `InstructionCheckpoint` right before invoking
        // `BlockExit::HostCall { vram: DYNAMIC_SHIM_PC, .. }`.
        assert!(crate::run_one_step());
        let pubs = copy_canonical_thread_publications_v1();
        assert!(
            matches!(
                pubs.as_slice(),
                [CanonicalThreadPublicationV1::Exact(ep)]
                    if matches!(ep.pending_exit, BlockExit::HostCall { vram, .. } if vram.get() == DYNAMIC_SHIM_PC)
            ),
            "expected parked HostCall checkpoint, got {pubs:?}"
        );

        // Overwrite `DYNAMIC_SHIM_PC` while the calling coroutine is parked.
        let replacement: [u32; 3] = [0x2402_0099, 0x03e0_0008, 0x0000_0000];
        let mut replacement_bytes = Vec::with_capacity(12);
        for word in replacement {
            replacement_bytes.extend_from_slice(&word.to_be_bytes());
        }
        assert!(write_guest_physical(DYNAMIC_SHIM_PA, &replacement_bytes));

        crate::run_to_idle();
        assert!(crate::is_thread_dead(0xd100));

        let view = fn64_runtime::RdramView::from_storage(&storage);
        assert_eq!(
            view.read_u32(RdramAddr::from_offset(0x8000)),
            0x99,
            "resumed HostCall must evict overwritten dynamic binding and run guest code"
        );
        let evidence = copy_dynamic_host_binding_evidence_v1().unwrap();
        assert!(evidence.has_valid_evidence_hash());
        assert_eq!(evidence.total_invalidations, 1);
        assert!(evidence.active_bindings.is_empty());

        with_executor(|executor| *executor = fn64_runtime::Executor::new());
        with_host(|host| *host = crate::HostState::default());
    }

    #[test]
    fn contradictory_proposal_and_ambiguity_at_same_pc_traps_up_front() {
        struct ContradictoryRecognizer;
        impl DynamicHostBindingRecognizerV1 for ContradictoryRecognizer {
            fn recognizer_id(&self) -> &'static str {
                "test.contradictory-recognizer.v1"
            }

            fn recognize(
                &self,
                _input: &DynamicHostBindingScanInputV1<'_>,
            ) -> Result<DynamicHostBindingScanOutcomeV1, String> {
                Ok(DynamicHostBindingScanOutcomeV1 {
                    proposals: vec![DynamicHostBindingProposalV1 {
                        target_pc: DYNAMIC_SHIM_PC,
                        shim: AbiHostShimV1::OsSiDeviceBusy,
                        backing_physical_start: DYNAMIC_SHIM_PA,
                        backing_physical_end: DYNAMIC_SHIM_PA + 4,
                        auxiliary_backing_ranges: Vec::new(),
                        depends_on_targets: Vec::new(),
                    }],
                    ambiguities: vec![DynamicHostBindingAmbiguityV1 {
                        shim: AbiHostShimV1::OsSpTaskLoad,
                        candidates: vec![DYNAMIC_SHIM_PC, 0x8000_9400],
                    }],
                })
            }
        }

        let mut storage = vec![0u8; 0x10000];
        let code = [
            0x27bd_ffe8,
            0xafbf_0014,
            jal_word(DYNAMIC_SHIM_PC),
            0x0000_0000,
            0x8fbf_0014,
            0x03e0_0008,
            0x27bd_0018,
        ];
        for (idx, &word) in code.iter().enumerate() {
            put_word_storage(
                &mut storage,
                (TEST_ENTRY_PC & 0x1fff_ffff) + (idx as u32) * 4,
                word,
            );
        }
        put_word_storage(&mut storage, DYNAMIC_SHIM_PA, SENTINEL_UNSUPPORTED_WORD);

        install_dynamic_test_program(Vec::new(), &mut storage);
        install_dynamic_host_binding_recognizer_v1(Box::new(ContradictoryRecognizer));
        fn64_cpu_runtime::notify_pi_dma_write(DYNAMIC_SHIM_PA, 4);

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(crate::run_to_idle));
        assert!(
            result.is_err(),
            "same-scan proposal and ambiguity overlapping at one PC must trap up front"
        );
        // Must have rejected before installing into active_bindings.
        let evidence = copy_dynamic_host_binding_evidence_v1().unwrap();
        assert!(evidence.active_bindings.is_empty());

        with_executor(|executor| *executor = fn64_runtime::Executor::new());
        with_host(|host| *host = crate::HostState::default());
    }
}

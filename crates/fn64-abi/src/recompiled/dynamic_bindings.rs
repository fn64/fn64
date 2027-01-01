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
//! dirty code line — or reaches an active dynamic binding whose primary,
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
//! - KSEG0 and TLB-mapped code (KUSEG/KSSEG/KSEG3) are scanned and bound; a
//!   mapped target is translated through the live TLB and the scan covers only
//!   pages that map linearly around it. KSEG1 aliases and the last page of
//!   KSEG3 are not scanned. Bindings are keyed by physical entry; a call
//!   reaches one only while its VA translates to that entry and every page of
//!   the bound code, and every VA the routine itself reaches, still translates
//!   where it did. Otherwise the call runs whatever guest code is there now.
//! - Static writer/release authority remains fail-closed under
//!   `dynamic-mapped-runtime`.

use super::*;

const DIRTY_LINE_SHIFT: usize = 6;
const DIRTY_PAGE_BYTES: usize = 4096;
const DIRTY_PAGE_SHIFT: usize = 12;
const DIRTY_PAGE_COUNT: usize = fn64_cpu_runtime::RDRAM_LEN / DIRTY_PAGE_BYTES;

pub const DYNAMIC_HOST_BINDING_EVIDENCE_SCHEMA_V1: &str = "fn64.dynamic-host-binding-evidence.v1";
const DYNAMIC_HOST_BINDING_SCAN_HISTORY_CAPACITY: usize = 4096;

use super::DYNAMIC_HOST_BINDING_DIRTY_TRACKING_ARMED;

thread_local! {
    /// A scan moved the host running-thread mirror and the running thread's
    /// handle is not in the new global yet. Checked between guest blocks.
    static RUNNING_THREAD_PUBLISH_PENDING: Cell<bool> = const { Cell::new(false) };

    /// The running-thread global the host mirror points at, as
    /// `(vaddr, physical)`, when the dynamic runtime installed it: a scan
    /// moved it there, or a boot-discovered mapped global was translated.
    static RUNNING_THREAD_GLOBAL_MAPPING: Cell<Option<(u32, u32)>> = const { Cell::new(None) };
}

#[inline]
fn dirty_lines_in(tls: &RecompiledTls) -> &[Cell<u64>; DIRTY_PAGE_COUNT] {
    tls.dynamic_host_binding_dirty_lines
        .get_or_init(|| Box::new([const { Cell::new(0) }; DIRTY_PAGE_COUNT]))
}

/// Forget the dynamic runtime's running-thread global state for a new session.
pub(super) fn reset_running_thread_global_tracking() {
    RUNNING_THREAD_PUBLISH_PENDING.with(|pending| pending.set(false));
    RUNNING_THREAD_GLOBAL_MAPPING.with(|mapping| mapping.set(None));
}

/// The span past a static binding's entry that a TLB alias must map linearly
/// before the alias reaches the shim: the longest routine any host binding
/// covers (`osSpTaskLoad`, 131 words), rounded up.
const STATIC_ALIAS_CHECKED_BYTES: u32 = 0x240;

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
    RECOMPILED_TLS.with(|tls| {
        tls.dynamic_host_binding_dirty_tracking_armed.set(armed);
        if let Some(lines) = tls.dynamic_host_binding_dirty_lines.get() {
            for slot in lines.iter() {
                slot.set(0);
            }
        } else if armed {
            let _ = dirty_lines_in(tls);
        }
    });
    reset_running_thread_global_tracking();
}

/// Record one committed physical RDRAM write into the 64-byte dirty-line
/// bitmap inside an already-open `RECOMPILED_TLS` borrow (zero extra TLS lookup,
/// zero `RefCell` borrow, skips cache-line write if the bit is already set).
#[inline(always)]
pub(super) fn note_physical_write_in_tls(tls: &RecompiledTls, event: GuestWriteEvent) {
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
    let lines = dirty_lines_in(tls);
    if first_line == last_line {
        let page = first_line >> 6;
        let bit = 1u64 << (first_line & 63);
        let slot = &lines[page];
        let old = slot.get();
        if (old & bit) == 0 {
            slot.set(old | bit);
        }
        return;
    }
    let first_page = first_line >> 6;
    let last_page = last_line >> 6;
    for (page, slot) in lines
        .iter()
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
        let old = slot.get();
        if (old & mask) != mask {
            slot.set(old | mask);
        }
    }
}

/// Record one committed physical RDRAM write into the 64-byte dirty-line
/// bitmap when dynamic host-binding tracking is armed and the writer channel
/// can install or mutate executable CPU code.
#[inline]
pub(super) fn note_physical_write_if_armed(event: GuestWriteEvent) {
    RECOMPILED_TLS.with(|tls| {
        if tls.dynamic_host_binding_dirty_tracking_armed.get() {
            note_physical_write_in_tls(tls, event);
        }
    });
}

/// Fast 1-bit check that `pc`'s 64-byte KSEG0 code line is clean in the
/// dynamic host-binding dirty-line tracker.
#[inline]
pub(super) fn kseg0_line_is_clean(pc: u32) -> bool {
    let phys = pc.wrapping_sub(0x8000_0000);
    if phys >= fn64_cpu_runtime::RDRAM_LEN as u32 {
        return false;
    }
    !is_line_dirty(phys)
}

/// Fast check that every 64-byte KSEG0 code line overlapping `[start_pc, end_pc)`
/// is clean in the dynamic host-binding dirty-line tracker (used to authorize
/// intra-shard chaining inside one small C shard).
#[inline]
pub(super) fn kseg0_span_is_clean(start_pc: u32, end_pc: u32) -> bool {
    if start_pc >= end_pc || start_pc < 0x8000_0000 || end_pc > 0xA000_0000 {
        return false;
    }
    let phys_start = start_pc - 0x8000_0000;
    let phys_end = end_pc - 0x8000_0000;
    if phys_end > fn64_cpu_runtime::RDRAM_LEN as u32 {
        return false;
    }
    let start_page = (phys_start as usize) >> DIRTY_PAGE_SHIFT;
    let end_page = ((phys_end - 1) as usize) >> DIRTY_PAGE_SHIFT;
    let first_line = ((phys_start as usize) >> DIRTY_LINE_SHIFT) & 63;
    let last_line = (((phys_end - 1) as usize) >> DIRTY_LINE_SHIFT) & 63;
    RECOMPILED_TLS.with(|tls| {
        let Some(lines) = tls.dynamic_host_binding_dirty_lines.get() else {
            return true;
        };
        if start_page == end_page {
            let hi_mask = if last_line == 63 {
                u64::MAX
            } else {
                (1u64 << (last_line + 1)) - 1
            };
            let mask = hi_mask & !((1u64 << first_line) - 1);
            lines[start_page].get() & mask == 0
        } else {
            let first_mask = !((1u64 << first_line) - 1);
            if lines[start_page].get() & first_mask != 0 {
                return false;
            }
            let last_mask = if last_line == 63 {
                u64::MAX
            } else {
                (1u64 << (last_line + 1)) - 1
            };
            if lines[end_page].get() & last_mask != 0 {
                return false;
            }
            lines[start_page + 1..end_page]
                .iter()
                .all(|slot| slot.get() == 0)
        }
    })
}

fn mark_line_dirty(physical_address: u32) {
    if physical_address as usize >= fn64_cpu_runtime::RDRAM_LEN {
        return;
    }
    let line = (physical_address as usize) >> DIRTY_LINE_SHIFT;
    let page = line >> 6;
    let bit = 1u64 << (line & 63);
    RECOMPILED_TLS.with(|tls| {
        let slot = &dirty_lines_in(tls)[page];
        slot.set(slot.get() | bit);
    });
}

#[inline]
fn is_line_dirty(physical_address: u32) -> bool {
    if physical_address as usize >= fn64_cpu_runtime::RDRAM_LEN {
        return false;
    }
    let line = (physical_address as usize) >> DIRTY_LINE_SHIFT;
    let page = line >> 6;
    let bit = line & 63;
    RECOMPILED_TLS.with(|tls| {
        tls.dynamic_host_binding_dirty_lines
            .get()
            .is_some_and(|lines| (lines[page].get() & (1u64 << bit)) != 0)
    })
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
    RECOMPILED_TLS.with(|tls| {
        let Some(lines) = tls.dynamic_host_binding_dirty_lines.get() else {
            return false;
        };
        for (page, slot) in lines
            .iter()
            .enumerate()
            .take(last_page + 1)
            .skip(first_page)
        {
            let bits = slot.get();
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
    RECOMPILED_TLS.with(|tls| {
        let Some(lines) = tls.dynamic_host_binding_dirty_lines.get() else {
            return (target_page, target_page + 1);
        };
        let mut start_page = target_page;
        while start_page > 0 && lines[start_page - 1].get() != 0 {
            start_page -= 1;
        }
        let mut end_page = target_page + 1;
        while end_page < max_pages && lines[end_page].get() != 0 {
            end_page += 1;
        }
        (start_page, end_page)
    })
}

fn clear_dirty_pages(start_page: usize, end_page: usize) {
    RECOMPILED_TLS.with(|tls| {
        if let Some(lines) = tls.dynamic_host_binding_dirty_lines.get() {
            for slot in &lines[start_page..end_page] {
                slot.set(0);
            }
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
    /// Guest VA of the running-thread global (`__osRunningThread`) that this
    /// generation's newly proposed thread-priority routines read. The host
    /// mirrors the running `OSThread` there from now on: the newest libultra
    /// copy is the one the title runs, and an older copy's global may since
    /// have been reused as ordinary data.
    pub running_thread_global: Option<u32>,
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
    /// VA of `physical_start` in the scanned mapping: its KSEG0 alias, or the
    /// TLB-mapped VA the trigger was reached through.
    pub va_start: u32,
    pub generation_sha256: [u8; 32],
    pub installed: Vec<DynamicHostBindingEvidenceV1>,
    pub ambiguities: Vec<DynamicHostBindingAmbiguityV1>,
    pub invalidated: Vec<DynamicHostBindingInvalidationEvidenceV1>,
    /// The running-thread global this scan's thread-priority routines named,
    /// as `(vaddr, physical)`, when the host mirror moved to it.
    pub running_thread_global: Option<(u32, u32)>,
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

/// Code a bound routine reaches by absolute VA, as the scan that bound it saw
/// it: a jump to its raw callee or a call to a routine it depends on.
#[derive(Clone, Copy)]
struct VaProof {
    vaddr: u32,
    physical: u32,
    bytes: u32,
}

#[derive(Clone)]
struct ActiveDynamicHostBindingV1 {
    callable: RecompFunc,
    /// Physical entry of the routine; the binding's key.
    target_physical: u32,
    /// Physical entries of the dynamic bindings this one depends on.
    depends_on_physical: Vec<u32>,
    /// Holds only while each VA still translates where it did.
    reached_by_va: Vec<VaProof>,
    evidence: DynamicHostBindingEvidenceV1,
}

impl ActiveDynamicHostBindingV1 {
    /// Whether a call through `vaddr` reaches the code this binding was
    /// recognized from: a mapped call must reach the whole primary backing
    /// linearly, and every VA the routine itself reaches must still translate
    /// where it did. Otherwise the guest's code there is not the routine bound.
    fn reached_from(&self, vaddr: u32, ctx: &RsContext) -> bool {
        let start = self.evidence.backing_physical_start;
        let primary = is_kseg0(vaddr)
            || vaddr
                .checked_sub(self.target_physical - start)
                .is_some_and(|first| {
                    maps_linearly(
                        first,
                        start,
                        self.evidence.backing_physical_end - start,
                        ctx,
                    )
                });
        // The routine reaches its callees by pseudo-direct `j`/`jal`, which
        // keep the top four bits of the calling PC: through an alias in
        // another 256 MiB region they land in that region.
        let region = vaddr & 0xf000_0000;
        primary
            && self.reached_by_va.iter().all(|proof| {
                let callee = region | (proof.vaddr & 0x0fff_ffff);
                maps_linearly(callee, proof.physical, proof.bytes, ctx)
            })
    }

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

    fn mutated(&self, mem: &Rdram<'_>) -> bool {
        self.has_dirty_backing()
            && self.compute_live_backing_sha256(mem) != self.evidence.backing_sha256
    }
}

/// Whether `[vaddr, vaddr + bytes)` translates, word for word, to
/// `[physical, physical + bytes)` inside one segment. Each page it touches is
/// checked, so a remap of any of them is seen.
fn maps_linearly(vaddr: u32, physical: u32, bytes: u32, ctx: &RsContext) -> bool {
    let Some(last) = bytes.checked_sub(4).and_then(|last| vaddr.checked_add(last)) else {
        return false;
    };
    if mapped_segment(last) != mapped_segment(vaddr) {
        return false;
    }
    if is_kseg0(vaddr) {
        return vaddr & 0x1fff_ffff == physical;
    }
    let page = DIRTY_PAGE_BYTES as u64;
    let mut probe = vaddr;
    loop {
        if code_physical(probe, ctx) != Some(physical + (probe - vaddr)) {
            return false;
        }
        if probe == last || u64::from(probe) / page == u64::from(last) / page {
            // One page translates as one unit.
            return true;
        }
        probe = ((u64::from(probe) / page + 1) * page).min(u64::from(last)) as u32;
    }
}

/// Every VA proof a binding being installed relies on: its own auxiliary
/// callees, then for each dependency the dependency's whole primary backing at
/// the VA the routine calls it by plus, transitively, everything the
/// dependency relies on. A static dependency covers the longest bound routine
/// from its entry, as a static TLB alias must.
fn closure_proofs(
    physical: u32,
    pending: &BTreeMap<u32, (u32, u32, Vec<VaProof>)>,
    dependencies: &BTreeMap<u32, Vec<(u32, Option<u32>, u32)>>,
    active: &BTreeMap<u32, ActiveDynamicHostBindingV1>,
    done: &mut BTreeMap<u32, Vec<VaProof>>,
    visiting: &mut Vec<u32>,
) {
    if done.contains_key(&physical) {
        return;
    }
    if visiting.contains(&physical) {
        recompiled_gap_panic(format!(
            "dynamic host-binding proposals form a dependency cycle through physical {physical:#010x}"
        ));
    }
    visiting.push(physical);
    let (_, _, aux) = &pending[&physical];
    let mut proofs = aux.clone();
    for &(dep_pc, owner, dep_physical) in &dependencies[&physical] {
        let Some(owner) = owner else {
            proofs.push(VaProof {
                vaddr: dep_pc,
                physical: dep_physical,
                bytes: STATIC_ALIAS_CHECKED_BYTES,
            });
            continue;
        };
        let (start, end, inherited) = if let Some(dep) = active.get(&owner) {
            (
                dep.evidence.backing_physical_start,
                dep.evidence.backing_physical_end,
                dep.reached_by_va.clone(),
            )
        } else {
            closure_proofs(owner, pending, dependencies, active, done, visiting);
            let (start, end, _) = pending[&owner];
            (start, end, done[&owner].clone())
        };
        match dep_pc.checked_sub(owner - start) {
            Some(first) => proofs.push(VaProof {
                vaddr: first,
                physical: start,
                bytes: end - start,
            }),
            None => proofs.push(VaProof {
                vaddr: dep_pc,
                physical: dep_physical,
                bytes: 4,
            }),
        }
        proofs.extend(inherited);
    }
    visiting.pop();
    done.insert(physical, proofs);
}

pub(super) struct DynamicHostBindingStateV1 {
    recognizer: Rc<dyn DynamicHostBindingRecognizerV1>,
    next_scan_sequence: u64,
    /// Keyed by physical entry: a routine is bound once, whatever VA found it.
    active_bindings: BTreeMap<u32, ActiveDynamicHostBindingV1>,
    /// Physical entries of the dynamic thread-priority bindings that named
    /// the running-thread global the host mirror points at.
    running_thread_global_owners: Vec<u32>,
    /// Physical entries of ambiguous candidates recorded by scans and not yet
    /// cleared by an overwrite + clean rescan. Reaching one traps loudly.
    ambiguous_candidates: BTreeMap<u32, Vec<AbiHostShimV1>>,
    /// Sorted KSEG0 PCs (`0x8000_0000 | pa`) for all active dynamic bindings
    /// and ambiguous candidates, shared with `c_turn::run_bank_chain` so local
    /// chaining exits whenever a transfer or call targets one.
    blocked_kseg0_pcs: std::sync::Arc<[u32]>,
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
            running_thread_global_owners: Vec::new(),
            ambiguous_candidates: BTreeMap::new(),
            blocked_kseg0_pcs: std::sync::Arc::from([]),
            scan_events: Vec::new(),
            dropped_scan_events: 0,
            invalidations: Vec::new(),
            dropped_invalidations: 0,
            total_invalidations: 0,
        }
    }

    fn record_invalidations(&mut self, evicted: &[(u32, DynamicHostBindingInvalidationEvidenceV1)]) {
        if evicted.is_empty() {
            return;
        }
        self.total_invalidations = self
            .total_invalidations
            .checked_add(evicted.len() as u64)
            .expect("dynamic host-binding invalidation count overflow");
        for (_, inv) in evicted {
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

    /// Whether the binding at physical entry `root` or any transitive dynamic
    /// dependency has a dirty backing span whose words actually changed.
    fn rebuild_blocked_kseg0_pcs(&mut self) {
        let mut pcs = Vec::with_capacity(
            self.active_bindings.len() + self.ambiguous_candidates.len(),
        );
        for &pa in self.active_bindings.keys() {
            pcs.push(0x8000_0000 | pa);
        }
        for &pa in self.ambiguous_candidates.keys() {
            pcs.push(0x8000_0000 | pa);
        }
        pcs.sort_unstable();
        pcs.dedup();
        self.blocked_kseg0_pcs = std::sync::Arc::from(pcs);
    }

    fn target_or_dependency_mutated(&self, root: u32, mem: &Rdram<'_>) -> bool {
        let Some(active) = self.active_bindings.get(&root) else {
            return false;
        };
        if active.mutated(mem) {
            return true;
        }
        if active.depends_on_physical.is_empty() {
            return false;
        }
        let mut stack = active.depends_on_physical.clone();
        let mut visited = std::collections::BTreeSet::from([root]);
        while let Some(physical) = stack.pop() {
            if !visited.insert(physical) {
                continue;
            }
            let Some(active) = self.active_bindings.get(&physical) else {
                continue;
            };
            if active.mutated(mem) {
                return true;
            }
            stack.extend_from_slice(&active.depends_on_physical);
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

pub(super) fn is_kseg0(vaddr: u32) -> bool {
    (0x8000_0000..0xa000_0000).contains(&vaddr)
}

/// The segment `vaddr` lies in, for keeping VA arithmetic inside one: KUSEG,
/// KSEG0, KSEG1, KSSEG or KSEG3.
fn mapped_segment(vaddr: u32) -> u32 {
    match vaddr {
        0..=0x7fff_ffff => 0,
        _ => vaddr >> 29,
    }
}

/// Physical address of the code word at `vaddr`: KSEG0 directly, and
/// KUSEG/KSSEG/KSEG3 through the live TLB. KSEG1 aliases are not scanned, and
/// neither is the last page of KSEG3, whose scan window end would not fit.
fn code_physical(vaddr: u32, ctx: &RsContext) -> Option<u32> {
    if !vaddr.is_multiple_of(4) || vaddr >= 0u32.wrapping_sub(DIRTY_PAGE_BYTES as u32) {
        return None;
    }
    match vaddr {
        0x8000_0000..=0x9fff_ffff => Some(vaddr & 0x1fff_ffff),
        0xa000_0000..=0xbfff_ffff => None,
        _ => ctx
            .translate_instruction_address_diagnostic_v1(vaddr)
            .ok()
            .map(|physical| physical.get()),
    }
}

/// [`code_physical`], limited to words inside RDRAM.
fn code_physical_for_rdram(vaddr: u32, ctx: &RsContext, rdram_len: usize) -> Option<u32> {
    let physical = code_physical(vaddr, ctx)?;
    ((physical as usize).checked_add(4)? <= rdram_len).then_some(physical)
}

/// Physical RDRAM address of the data word at `vaddr` (KSEG0/KSEG1 directly,
/// mapped segments through the live TLB).
fn data_physical_for_rdram(vaddr: u32, ctx: &RsContext, rdram_len: usize) -> Option<u32> {
    match vaddr {
        0xa000_0000..=0xbfff_ffff if vaddr.is_multiple_of(4) => {
            let physical = vaddr & 0x1fff_ffff;
            ((physical as usize).checked_add(4)? <= rdram_len).then_some(physical)
        }
        _ => code_physical_for_rdram(vaddr, ctx, rdram_len),
    }
}

/// Shrink `[start_page, end_page)` to the pages around `target_physical`
/// whose VA, at the target's fixed VA-to-PA offset, still translates to that
/// same page. KSEG0 is linear everywhere; a TLB mapping is linear only within
/// the entries that map it.
fn clamp_to_linear_mapping(
    target_pc: u32,
    target_physical: u32,
    (start_page, end_page): (usize, usize),
    ctx: &RsContext,
    rdram_len: usize,
) -> (usize, usize) {
    let segment = mapped_segment(target_pc);
    let va_of = |physical: u64| {
        let vaddr = i64::from(target_pc) + (physical as i64 - i64::from(target_physical));
        u32::try_from(vaddr)
            .ok()
            .filter(|&vaddr| mapped_segment(vaddr) == segment)
    };
    let maps_linearly = |page: usize| {
        let physical = (page * DIRTY_PAGE_BYTES) as u64;
        let last_physical = physical + DIRTY_PAGE_BYTES as u64 - 4;
        let (Some(vaddr), Some(last)) = (va_of(physical), va_of(last_physical)) else {
            return false;
        };
        code_physical_for_rdram(vaddr, ctx, rdram_len) == Some(physical as u32)
            && code_physical_for_rdram(last, ctx, rdram_len) == Some(last_physical as u32)
    };
    let target_page = target_physical as usize >> DIRTY_PAGE_SHIFT;
    let mut low = target_page;
    while low > start_page && maps_linearly(low - 1) {
        low -= 1;
    }
    let mut high = target_page + 1;
    while high < end_page && maps_linearly(high) {
        high += 1;
    }
    (low, high)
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
        // Hashed only when they carry information, so receipts of KSEG0 scans
        // that moved no global stay byte-identical to earlier ones.
        if event.va_start != 0x8000_0000 | event.physical_start {
            hasher.update(b"va\0");
            hasher.update(event.va_start.to_be_bytes());
        }
        if let Some((vaddr, physical)) = event.running_thread_global {
            hasher.update(b"rtg\0");
            hasher.update(vaddr.to_be_bytes());
            hasher.update(physical.to_be_bytes());
        }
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
    ///
    /// A dynamic binding belongs to the routine, not to the VA it was found
    /// through, so a call resolves by the physical entry its VA translates to
    /// now, and only while that VA still reaches the code that was recognized.
    /// Nothing is cached per VA: a remapped or unmapped VA cannot reach a
    /// stale binding.
    pub(super) fn resolve_active_host(
        &self,
        target_pc: u32,
        ctx: &RsContext,
    ) -> Option<RecompFunc> {
        if let Some(host) = self.install.resolve_host(target_pc) {
            return Some(host);
        }
        self.resolve_active_host_beyond_catalog(target_pc, ctx)
    }

    /// [`Self::resolve_active_host`] for a target the installed catalog
    /// already failed to list: static aliases and dynamic bindings.
    pub(super) fn resolve_active_host_beyond_catalog(
        &self,
        target_pc: u32,
        ctx: &RsContext,
    ) -> Option<RecompFunc> {
        // Only KSEG0 has an alias for a physical address; one past its 512
        // MiB window is not RDRAM code and reaches no binding.
        let physical = code_physical(target_pc, ctx).filter(|&pa| pa < 0x2000_0000)?;
        if !is_kseg0(target_pc) {
            if let Some(host) = self.install.resolve_host(0x8000_0000 | physical) {
                return maps_linearly(target_pc, physical, STATIC_ALIAS_CHECKED_BYTES, ctx)
                    .then_some(host);
            }
        }
        let state_ref = self.dynamic_host_bindings.borrow();
        let active = state_ref.as_ref()?.active_bindings.get(&physical)?;
        active.reached_from(target_pc, ctx).then_some(active.callable)
    }

    /// A scan moved the running-thread global; the next block boundary
    /// publishes the running thread's handle there.
    pub(super) fn running_thread_publish_pending(&self) -> bool {
        RUNNING_THREAD_PUBLISH_PENDING.with(Cell::get)
    }

    pub(super) fn local_bindings_quiet(&self) -> bool {
        !self.running_thread_publish_pending() && !DYNAMIC_HOST_BINDING_DIRTY_TRACKING_ARMED.get()
    }

    pub(super) fn dynamic_host_bindings_installed(&self) -> bool {
        self.dynamic_host_bindings.borrow().is_some()
    }

    /// Returns `Some(blocked_kseg0_pcs)` when `range` is in KSEG0 RDRAM and no
    /// running-thread publish is pending, so local bank chaining can safely
    /// follow clean non-blocked transfers and calls directly.
    pub(super) fn dynamic_host_blocked_kseg0_pcs_for_range(
        &self,
        range: std::ops::Range<u32>,
    ) -> Option<Option<std::sync::Arc<[u32]>>> {
        if range.start >= range.end
            || range.start < 0x8000_0000
            || range.end > 0xA000_0000
            || self.running_thread_publish_pending()
        {
            return None;
        }
        let phys_end = range.end - 0x8000_0000;
        if phys_end > fn64_cpu_runtime::RDRAM_LEN as u32 {
            return None;
        }
        let state_ref = self.dynamic_host_bindings.borrow();
        let Some(state) = state_ref.as_ref() else {
            return Some(None);
        };
        if state.blocked_kseg0_pcs.is_empty() {
            Some(None)
        } else {
            Some(Some(std::sync::Arc::clone(&state.blocked_kseg0_pcs)))
        }
    }

    #[inline]
    pub(super) fn kseg0_range_ready_for_per_target(&self, range: std::ops::Range<u32>) -> bool {
        range.start < range.end
            && range.start >= 0x8000_0000
            && range.end <= 0x8000_0000 + fn64_cpu_runtime::RDRAM_LEN as u32
            && !self.running_thread_publish_pending()
    }

    /// Install a boot-discovered running-thread global at a TLB-mapped VA
    /// once the TLB maps it, then publish and revalidate it like one a scan
    /// moved the mirror to.
    pub(super) fn install_mapped_running_thread_global(&self, ctx: &RsContext, rdram_len: usize) {
        let Some(global) = crate::host::install_mapped_running_thread_global(|vaddr| {
            data_physical_for_rdram(vaddr, ctx, rdram_len)
        }) else {
            return;
        };
        RUNNING_THREAD_GLOBAL_MAPPING.with(|mapping| mapping.set(Some(global)));
        RUNNING_THREAD_PUBLISH_PENDING.with(|pending| pending.set(true));
    }

    /// Write the running thread's handle into a running-thread global a scan
    /// just moved the host mirror to. Until the scheduler next switches
    /// threads nothing else would, and guest code reading it would see the
    /// new copy's initial value. Called only between guest blocks; the store
    /// goes through the slice's own RDRAM borrow as an attributed CPU store.
    pub(super) fn publish_retargeted_running_thread(&self, mem: &mut Rdram<'_>) {
        if !RUNNING_THREAD_PUBLISH_PENDING.with(|pending| pending.replace(false)) {
            return;
        }
        if let Some((global, handle)) = crate::host::active_running_thread_mirror() {
            mem.store_w(fn64_cpu_runtime::RDRAM_VBASE + u64::from(global.offset()), handle);
            // The global can lie in a watched executable range (a boot bank
            // is watched whole). Commit the store here, so no attributed write
            // or executable-write boundary outlives this data publication.
            self.invalidate_pending_physical_writes(mem);
            fn64_cpu_runtime::discard_executable_write_boundary();
        }
    }

    /// After a TLB write: the host mirror writes the running-thread global by
    /// physical address, so a write that moves the global's VA elsewhere would
    /// leave it writing into what is now other data. That traps.
    pub(super) fn revalidate_running_thread_global(&self, ctx: &RsContext, rdram_len: usize) {
        let Some((vaddr, physical)) = RUNNING_THREAD_GLOBAL_MAPPING.with(Cell::get) else {
            return;
        };
        let now = data_physical_for_rdram(vaddr, ctx, rdram_len);
        if now != Some(physical) {
            recompiled_gap_panic(format!(
                "a TLB write moved running-thread global {vaddr:#010x} from physical {physical:#010x} to {now:#x?}; refusing to keep mirroring the running thread into the old page"
            ));
        }
    }

    fn trap_if_ambiguous_dynamic_host_target(&self, target_pc: GuestPc, target_physical: u32) {
        let ambiguous = self
            .dynamic_host_bindings
            .borrow()
            .as_ref()
            .and_then(|s| s.ambiguous_candidates.get(&target_physical).cloned());
        if let Some(shims) = ambiguous {
            recompiled_gap_panic(format!(
                "dynamic host-binding transfer reached ambiguous candidate {target_pc} (physical {target_physical:#010x}) for shim(s) {shims:?}; refusing silent guest fallback"
            ));
        }
    }

    /// Whether resolving `target_pc` would leave host bindings alone:
    /// [`Self::refresh_dynamic_host_bindings_at`] would neither scan, evict nor
    /// trap, and no running-thread handle is waiting to be published.
    pub(super) fn dynamic_host_bindings_settled_at(
        &self,
        target_pc: GuestPc,
        ctx: &RsContext,
        mem: &Rdram<'_>,
    ) -> bool {
        if self.running_thread_publish_pending() {
            return false;
        }
        if !DYNAMIC_HOST_BINDING_DIRTY_TRACKING_ARMED.with(Cell::get) {
            return true;
        }
        let Some(physical) = code_physical_for_rdram(target_pc.get(), ctx, mem.as_slice().len())
        else {
            return true;
        };
        !is_line_dirty(physical)
            && self
                .dynamic_host_bindings
                .borrow()
                .as_ref()
                .is_none_or(|state| {
                    !state.ambiguous_candidates.contains_key(&physical)
                        && !state.target_or_dependency_mutated(physical, mem)
                })
    }

    /// Validate the dynamic host binding that owns `target_pc`'s physical
    /// entry against dirty lines and, if `target_pc` lies in a newly written
    /// code line or that binding's backing/dependency words were mutated, run
    /// the installed recognizer before `target_pc` executes.
    ///
    /// Returns `true` if the binding owning `target_pc` was evicted during
    /// this refresh and `target_pc` resolves to no host shim afterwards.
    pub(super) fn refresh_dynamic_host_bindings_at(
        &self,
        target_pc: GuestPc,
        ctx: &RsContext,
        mem: &Rdram<'_>,
    ) -> bool {
        if !DYNAMIC_HOST_BINDING_DIRTY_TRACKING_ARMED.with(Cell::get) {
            return false;
        }
        let rdram_len = mem.as_slice().len();
        let Some(target_physical) = code_physical_for_rdram(target_pc.get(), ctx, rdram_len) else {
            return false;
        };
        // Fast path: if the target's 64-byte line is clean, check whether the
        // binding owning its physical entry has primary/auxiliary backing or
        // transitive dependencies that actually changed. If unchanged, return
        // without scanning; if changed, mark the line dirty and fall through
        // so eviction and re-recognition happen in one scan event.
        if !is_line_dirty(target_physical) {
            let needs_rescan = {
                let state_ref = self.dynamic_host_bindings.borrow();
                let Some(state) = state_ref.as_ref() else {
                    return false;
                };
                state.target_or_dependency_mutated(target_physical, mem)
            };
            if !needs_rescan {
                self.trap_if_ambiguous_dynamic_host_target(target_pc, target_physical);
                return false;
            }
            mark_line_dirty(target_physical);
        }

        let (start_page, end_page) = clamp_to_linear_mapping(
            target_pc.get(),
            target_physical,
            expand_contiguous_dirty_pages(target_physical, rdram_len),
            ctx,
            rdram_len,
        );
        let physical_start = (start_page * DIRTY_PAGE_BYTES) as u32;
        let physical_end = (end_page * DIRTY_PAGE_BYTES).min(rdram_len & !3) as u32;
        // The clamp keeps every scanned page in the target's segment, and
        // `code_physical` never maps the last page of the address space, so
        // the window end is representable.
        let va_start = target_pc.get() - (target_physical - physical_start);
        let va_end = va_start
            .checked_add(physical_end - physical_start)
            .expect("dynamic generation window ends past the address space");
        let pa_of = |vaddr: u32| physical_start + (vaddr - va_start);
        let va_of = |physical: u32| va_start + (physical - physical_start);
        let in_window = |physical: u32| (physical_start..physical_end).contains(&physical);
        let in_va_window = |vaddr: u32| (va_start..va_end).contains(&vaddr);

        // Snapshot words and capture recognizer handle while keeping the
        // RefCell borrow short and non-reentrant across `recognize()`.
        let words = read_physical_words(mem, physical_start, physical_end);
        let generation_sha256 = sha256_words(&words);

        // What each already-bound VA handed to the recognizer is: `None` for
        // a static binding, or the physical entry of a dynamic one.
        let mut bound_by_va: BTreeMap<u32, Option<u32>> = BTreeMap::new();
        let (recognizer, scan_sequence, invalidated, active_bindings, global_owner_evicted) = {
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
            let global_owner_evicted = invalidated
                .iter()
                .any(|(physical, _)| state.running_thread_global_owners.contains(physical));

            // Already-bound routines, at the VA each has in this scan's
            // mapping. A binding outside the window keeps the VA it was found
            // at, unless that VA now lies in the window and so reaches other
            // code.
            let mut active = Vec::new();
            let mut note = |vaddr: u32, shim: AbiHostShimV1, owner: Option<u32>| {
                active.push(AbiHostShimBindingV1 {
                    target_pc: vaddr,
                    shim,
                });
                bound_by_va.insert(vaddr, owner);
            };
            if let Some(catalog) = self.install.evidence().abi_host_catalog.as_ref() {
                for binding in &catalog.bindings {
                    note(binding.target_pc, binding.shim, None);
                    let physical = binding.target_pc & 0x1fff_ffff;
                    if is_kseg0(binding.target_pc) && in_window(physical) {
                        note(va_of(physical), binding.shim, None);
                    }
                }
            }
            for (&physical, binding) in &state.active_bindings {
                let vaddr = if in_window(physical) {
                    va_of(physical)
                } else if in_va_window(binding.evidence.target_pc)
                    || code_physical(binding.evidence.target_pc, ctx) != Some(physical)
                {
                    // Its found VA now reaches other code.
                    continue;
                } else {
                    binding.evidence.target_pc
                };
                note(vaddr, binding.evidence.shim, Some(physical));
            }
            active.sort_unstable_by_key(|b| (b.target_pc, b.shim));
            active.dedup();

            (
                Rc::clone(&state.recognizer),
                scan_sequence,
                invalidated,
                active,
                global_owner_evicted,
            )
        };

        // Clear dirty lines for the scanned span now that its exact image has
        // been captured and mutated dynamic bindings have been evicted.
        clear_dirty_pages(start_page, end_page);

        // Re-arm any evicted dynamic binding whose entry lies outside this
        // scanned span so reaching it later triggers a fresh scan rather than
        // silently dropping the binding forever.
        for &(physical, _) in &invalidated {
            if !in_window(physical) {
                mark_line_dirty(physical);
            }
        }

        let evicted_target = invalidated
            .iter()
            .any(|&(physical, _)| physical == target_physical);
        let invalidated: Vec<_> = invalidated.into_iter().map(|(_, inv)| inv).collect();

        let input = DynamicHostBindingScanInputV1 {
            physical_start,
            physical_end,
            va_start,
            words: &words,
            active_bindings: &active_bindings,
        };
        let outcome = recognizer.recognize(&input).unwrap_or_else(|error| {
            recompiled_gap_panic(format!(
                "dynamic host-binding recognizer `{}` failed on generation [{va_start:#010x}, {va_end:#010x}) triggered at {target_pc}: {error}",
                recognizer.recognizer_id()
            ))
        });

        let reported_global = outcome.running_thread_global.map(|vaddr| {
            let physical = data_physical_for_rdram(vaddr, ctx, rdram_len).unwrap_or_else(|| {
                recompiled_gap_panic(format!(
                    "dynamic generation at {target_pc} names running-thread global {vaddr:#010x}, which does not translate to RDRAM"
                ))
            });
            (vaddr, physical)
        });
        let names_global = |shim| {
            matches!(
                shim,
                AbiHostShimV1::OsGetThreadPri | AbiHostShimV1::OsSetThreadPri
            )
        };
        let mut running_thread_global = None;
        let mut installed = Vec::new();
        {
            let mut state_ref = self.dynamic_host_bindings.borrow_mut();
            let state = state_ref
                .as_mut()
                .expect("dynamic host-binding state disappeared during scan");

            // Clear stale ambiguity records covered by this freshly scanned span.
            state
                .ambiguous_candidates
                .retain(|&physical, _| !in_window(physical));

            let mut seen_in_scan: BTreeMap<u32, AbiHostShimV1> = BTreeMap::new();
            // Proposals for a routine that is already bound: `None` when a
            // static binding owns it, else the owning physical entry.
            let mut already_owned: BTreeMap<u32, Option<u32>> = BTreeMap::new();
            let mut pending_installs = Vec::new();
            for mut proposal in outcome.proposals {
                if !proposal.target_pc.is_multiple_of(4) || !in_va_window(proposal.target_pc) {
                    recompiled_gap_panic(format!(
                        "dynamic host-binding proposal {:?}@{:#010x} is misaligned or outside scanned generation [{va_start:#010x}, {va_end:#010x})",
                        proposal.shim, proposal.target_pc
                    ));
                }
                let proposal_pa = pa_of(proposal.target_pc);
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

                // Static boot-time bindings are immutable and cannot be
                // overridden, whether the proposal names them directly or
                // through a TLB alias of their KSEG0 entry.
                let static_key = [proposal.target_pc, 0x8000_0000 | proposal_pa]
                    .into_iter()
                    .find(|&vram| self.install.resolve_host(vram).is_some());
                if let Some(static_key) = static_key {
                    let matches_static_abi = self
                        .install
                        .evidence()
                        .abi_host_catalog
                        .as_ref()
                        .is_some_and(|catalog| {
                            catalog.bindings.iter().any(|b| {
                                b.target_pc == static_key && b.shim == proposal.shim
                            })
                        });
                    if matches_static_abi {
                        already_owned.insert(proposal.target_pc, None);
                        continue;
                    }
                    recompiled_gap_panic(format!(
                        "dynamic host-binding proposal {:?}@{:#010x} conflicts with immutable static host catalog",
                        proposal.shim, proposal.target_pc
                    ));
                }

                if let Some(existing) = state.active_bindings.get(&proposal_pa) {
                    if existing.evidence.shim == proposal.shim {
                        already_owned.insert(proposal.target_pc, Some(proposal_pa));
                        continue;
                    }
                    recompiled_gap_panic(format!(
                        "dynamic host-binding proposal {:?}@{:#010x} conflicts with active dynamic shim {:?} bound at physical {proposal_pa:#010x}",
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
                pending_installs.push((proposal, proposal_pa, backing_sha256));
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

            // Every declared dependency must name an active static/dynamic
            // binding or one installed in this scan. Dynamic dependencies are
            // tracked by physical entry; every dependency VA, like every
            // auxiliary callee, must keep translating where it does now.
            let owner_of_dependency = |dep_pc: u32| -> Option<Option<u32>> {
                if let Some(&owner) = already_owned.get(&dep_pc) {
                    Some(owner)
                } else if seen_in_scan.contains_key(&dep_pc) {
                    Some(Some(pa_of(dep_pc)))
                } else if let Some(&owner) = bound_by_va.get(&dep_pc) {
                    Some(owner)
                } else {
                    self.install.resolve_host(dep_pc).map(|_| None)
                }
            };
            // A dependency must stay the code it was: its whole primary backing
            // at the VA the routine calls it by, and everything it reaches.
            // Each dependency: its VA, its owner (`None` for a static
            // binding), and the physical entry that VA reaches now.
            let mut dependencies: BTreeMap<u32, Vec<(u32, Option<u32>, u32)>> = BTreeMap::new();
            for (proposal, target_physical, _) in &pending_installs {
                let resolved = proposal
                    .depends_on_targets
                    .iter()
                    .map(|&dep_pc| {
                        let owner = owner_of_dependency(dep_pc).unwrap_or_else(|| {
                            recompiled_gap_panic(format!(
                                "dynamic host-binding proposal {:?}@{:#010x} depends on unbound target {dep_pc:#010x}",
                                proposal.shim, proposal.target_pc
                            ))
                        });
                        let dep_physical = if in_va_window(dep_pc) {
                            pa_of(dep_pc)
                        } else {
                            owner.unwrap_or(dep_pc & 0x1fff_ffff)
                        };
                        (dep_pc, owner, dep_physical)
                    })
                    .collect();
                dependencies.insert(*target_physical, resolved);
            }
            let pending_backing: BTreeMap<u32, (u32, u32, Vec<VaProof>)> = pending_installs
                .iter()
                .map(|(proposal, physical, _)| {
                    let aux = proposal
                        .auxiliary_backing_ranges
                        .iter()
                        .map(|&(start, end)| VaProof {
                            vaddr: va_of(start),
                            physical: start,
                            bytes: end - start,
                        })
                        .collect();
                    (
                        *physical,
                        (proposal.backing_physical_start, proposal.backing_physical_end, aux),
                    )
                })
                .collect();
            let mut proofs_by_physical: BTreeMap<u32, Vec<VaProof>> = BTreeMap::new();
            for &physical in pending_backing.keys() {
                closure_proofs(
                    physical,
                    &pending_backing,
                    &dependencies,
                    &state.active_bindings,
                    &mut proofs_by_physical,
                    &mut Vec::new(),
                );
            }
            let mut resolved_installs = Vec::with_capacity(pending_installs.len());
            for (proposal, target_physical, backing_sha256) in pending_installs {
                let mut depends_on_physical: Vec<u32> = dependencies[&target_physical]
                    .iter()
                    .filter_map(|&(_, owner, _)| owner)
                    .collect();
                depends_on_physical.sort_unstable();
                depends_on_physical.dedup();
                let reached_by_va = proofs_by_physical
                    .remove(&target_physical)
                    .expect("every pending install has its proofs");
                resolved_installs.push((
                    proposal,
                    target_physical,
                    backing_sha256,
                    depends_on_physical,
                    reached_by_va,
                ));
            }

            for (proposal, target_physical, backing_sha256, depends_on_physical, reached_by_va) in
                resolved_installs
            {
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
                    target_physical,
                    ActiveDynamicHostBindingV1 {
                        callable: abi_host_shim_callable(proposal.shim),
                        target_physical,
                        depends_on_physical,
                        reached_by_va,
                        evidence: evidence.clone(),
                    },
                );
                installed.push(evidence);
            }

            // Only routines this scan newly bound can move the global: a
            // reported global from an already-bound copy, reached through a
            // new mapping, is the one the mirror had before.
            let newly_bound_owners: Vec<u32> = installed
                .iter()
                .filter(|binding| names_global(binding.shim))
                .map(|binding| pa_of(binding.target_pc))
                .collect();
            if let Some(global) = reported_global.filter(|_| !newly_bound_owners.is_empty()) {
                running_thread_global = Some(global);
                RUNNING_THREAD_GLOBAL_MAPPING.with(|mapping| mapping.set(Some(global)));
                state.running_thread_global_owners = newly_bound_owners;
                RUNNING_THREAD_PUBLISH_PENDING.with(|pending| pending.set(true));
            } else if global_owner_evicted {
                recompiled_gap_panic(format!(
                    "dynamic generation at {target_pc} evicted the thread-priority routines that named the running-thread global without binding new ones; refusing to keep mirroring the running thread into what may now be ordinary data"
                ));
            }

            installed.sort_unstable_by_key(|b| (b.target_pc, b.shim));
            let mut ambiguities = outcome.ambiguities;
            for ambiguity in &mut ambiguities {
                ambiguity.candidates.sort_unstable();
                ambiguity.candidates.dedup();
                for &candidate_pc in &ambiguity.candidates {
                    if !in_va_window(candidate_pc) {
                        recompiled_gap_panic(format!(
                            "dynamic host-binding ambiguity {:?} names candidate {candidate_pc:#010x} outside scanned generation [{va_start:#010x}, {va_end:#010x})",
                            ambiguity.shim
                        ));
                    }
                    let entry = state
                        .ambiguous_candidates
                        .entry(pa_of(candidate_pc))
                        .or_default();
                    if !entry.contains(&ambiguity.shim) {
                        entry.push(ambiguity.shim);
                        entry.sort_unstable();
                    }
                }
            }
            ambiguities.sort_unstable_by_key(|a| a.shim);
            state.rebuild_blocked_kseg0_pcs();

            if state.scan_events.len() < DYNAMIC_HOST_BINDING_SCAN_HISTORY_CAPACITY {
                state.scan_events.push(DynamicHostBindingScanEventV1 {
                    scan_sequence,
                    trigger_pc: target_pc,
                    physical_start,
                    physical_end,
                    va_start,
                    generation_sha256,
                    installed,
                    ambiguities,
                    invalidated,
                    running_thread_global,
                });
            } else {
                state.dropped_scan_events = state
                    .dropped_scan_events
                    .checked_add(1)
                    .expect("dropped dynamic host-binding scan event count overflow");
            }
        }

        if let Some((_, physical)) = running_thread_global {
            crate::host::retarget_guest_running_thread_global(RdramAddr::from_offset(physical));
        }

        self.trap_if_ambiguous_dynamic_host_target(target_pc, target_physical);
        evicted_target && self.resolve_active_host(target_pc.get(), ctx).is_none()
    }

    /// Evict bindings whose backing words changed, then their transitive
    /// dependents. Returns each eviction's physical entry with its evidence.
    fn evict_mutated_dynamic_bindings(
        state: &mut DynamicHostBindingStateV1,
        mem: &Rdram<'_>,
        scan_sequence: u64,
    ) -> Vec<(u32, DynamicHostBindingInvalidationEvidenceV1)> {
        let mut evicted: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
        let mut invalidations = Vec::new();
        let record = |active: &ActiveDynamicHostBindingV1,
                      reason: DynamicHostBindingInvalidationReasonV1,
                      observed_backing_sha256: [u8; 32]| {
            DynamicHostBindingInvalidationEvidenceV1 {
                scan_sequence,
                target_pc: active.evidence.target_pc,
                shim: active.evidence.shim,
                reason,
                backing_physical_start: active.evidence.backing_physical_start,
                backing_physical_end: active.evidence.backing_physical_end,
                previous_backing_sha256: active.evidence.backing_sha256,
                observed_backing_sha256,
            }
        };

        // Phase 1: direct primary or auxiliary backing-span mutations.
        for (&physical, active) in &state.active_bindings {
            if !active.has_dirty_backing() {
                continue;
            }
            let observed_sha256 = active.compute_live_backing_sha256(mem);
            if observed_sha256 != active.evidence.backing_sha256 {
                evicted.insert(physical);
                invalidations.push((
                    physical,
                    record(
                        active,
                        DynamicHostBindingInvalidationReasonV1::BackingMutated,
                        observed_sha256,
                    ),
                ));
            }
        }

        // Phase 2: transitive dependency cascade so evicting an anchor (e.g.
        // `osSpTaskLoad` or `osEPiWriteIo`) evicts every dependent dynamic
        // binding (`osSpTaskStartGo`, `osSpTaskYield`, Flash command roles).
        loop {
            let mut newly_evicted = Vec::new();
            for (&physical, active) in &state.active_bindings {
                if evicted.contains(&physical) {
                    continue;
                }
                if let Some(&dependency) = active
                    .depends_on_physical
                    .iter()
                    .find(|dep| evicted.contains(dep))
                {
                    newly_evicted.push((physical, dependency));
                }
            }
            if newly_evicted.is_empty() {
                break;
            }
            for (physical, dependency) in newly_evicted {
                let active = &state.active_bindings[&physical];
                let dependency_pc = state.active_bindings[&dependency].evidence.target_pc;
                evicted.insert(physical);
                invalidations.push((
                    physical,
                    record(
                        active,
                        DynamicHostBindingInvalidationReasonV1::DependencyEvicted { dependency_pc },
                        active.compute_live_backing_sha256(mem),
                    ),
                ));
            }
        }

        let changed = !evicted.is_empty();
        for physical in evicted {
            state.active_bindings.remove(&physical);
        }
        if changed {
            state.rebuild_blocked_kseg0_pcs();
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
    /// `0xc800_0000` (`lwc2`) is an unsupported instruction that faults loudly
    /// if guest dynamic execution ever enters it without binding the host shim.
    const SENTINEL_UNSUPPORTED_WORD: u32 = 0xc800_0000;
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
        gprs[31] = GuestPc::new(THREAD_RETURN_SENTINEL).sign_extended();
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
                running_thread_global: None,
            })
        }
    }

    fn run_post_decompression_scenario() -> DynamicHostBindingEvidenceSnapshotV1 {
        let mut storage = crate::test_support::process_lifetime_rdram_with_len(0x10000);
        let code = [
            0x3c08_8000, // lui $t0, 0x8000
            0x3508_9000, // ori $t0, $t0, 0x9000
            0x3c09_0000 | SENTINEL_UNSUPPORTED_WORD >> 16, // lui $t1, the sentinel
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

    /// Maps VA 0x0010_8000/0x0010_9000 (one even/odd 4 KiB pair) onto
    /// physical 0x8000/0x9000, then calls 0x0010_9000 through `jalr`.
    const MAPPED_SHIM_PC: u32 = 0x0010_9000;

    fn mapped_call_code(store_sentinel: bool) -> Vec<u32> {
        let mut code = vec![
            0x27bd_ffe8, // addiu $sp, $sp, -24
            0xafbf_0014, // sw $ra, 20($sp)
            0x3408_0000, // ori $t0, $zero, 0
            0x4088_0000, // mtc0 $t0, Index
            0x4088_2800, // mtc0 $t0, PageMask
            0x3c08_0010, // lui $t0, 0x0010
            0x3508_8000, // ori $t0, $t0, 0x8000
            0x4088_5000, // mtc0 $t0, EntryHi
            0x3408_0207, // ori $t0, $zero, PFN 8 | D | V | G
            0x4088_1000, // mtc0 $t0, EntryLo0
            0x3408_0247, // ori $t0, $zero, PFN 9 | D | V | G
            0x4088_1800, // mtc0 $t0, EntryLo1
            0x4200_0002, // tlbwi
        ];
        if store_sentinel {
            code.extend([
                0x3c08_8000, // lui $t0, 0x8000
                0x3508_9000, // ori $t0, $t0, 0x9000
                0x3c09_0000 | SENTINEL_UNSUPPORTED_WORD >> 16, // lui $t1, the sentinel
                0xad09_0000, // sw $t1, 0($t0)
            ]);
        }
        code.extend([
            0x3c19_0010, // lui $t9, 0x0010
            0x3739_9000, // ori $t9, $t9, 0x9000
            0x0320_f809, // jalr $t9
            0x0000_0000, // nop
            0x8fbf_0014, // lw $ra, 20($sp)
            0x03e0_0008, // jr $ra
            0x27bd_0018, // addiu $sp, $sp, 24
        ]);
        code
    }

    fn put_code(storage: &mut [u8], code: &[u32]) {
        for (idx, &word) in code.iter().enumerate() {
            put_word_storage(
                storage,
                (TEST_ENTRY_PC & 0x1fff_ffff) + (idx as u32) * 4,
                word,
            );
        }
    }

    struct MappedGenerationRecognizer;

    impl DynamicHostBindingRecognizerV1 for MappedGenerationRecognizer {
        fn recognizer_id(&self) -> &'static str {
            "test.mapped-generation-recognizer.v1"
        }

        fn recognize(
            &self,
            input: &DynamicHostBindingScanInputV1<'_>,
        ) -> Result<DynamicHostBindingScanOutcomeV1, String> {
            let mut outcome = SentinelRecognizer {
                shim: AbiHostShimV1::OsGetThreadPri,
                backing_bytes: 0x44,
            }
            .recognize(input)?;
            outcome.running_thread_global = Some(0x0010_8800);
            Ok(outcome)
        }
    }

    #[test]
    fn tlb_mapped_generation_binds_its_mapped_entry_and_running_thread_global() {
        let mut storage = crate::test_support::process_lifetime_rdram_with_len(0x10000);
        put_code(&mut storage, &mapped_call_code(true));

        install_dynamic_test_program(Vec::new(), &mut storage);
        install_dynamic_host_binding_recognizer_v1(Box::new(MappedGenerationRecognizer));
        const THREAD_HANDLE: u32 = 0x8000_4000;
        with_host(|host| host.thread_handle_vrams.insert(0xd100, THREAD_HANDLE));
        crate::run_to_idle();
        assert!(crate::is_thread_dead(0xd100));

        let evidence = copy_dynamic_host_binding_evidence_v1().unwrap();
        assert!(evidence.has_valid_evidence_hash());
        assert_eq!(evidence.scan_events.len(), 1);
        let scan = &evidence.scan_events[0];
        assert_eq!(scan.trigger_pc, GuestPc::new(MAPPED_SHIM_PC));
        assert_eq!(scan.va_start, 0x0010_9000);
        assert_eq!(scan.running_thread_global, Some((0x0010_8800, 0x8800)));
        assert_eq!(
            u32::from_le_bytes(storage[0x8800..0x8804].try_into().unwrap()),
            THREAD_HANDLE,
            "the running thread's handle is in the moved global"
        );

        let live = with_host(|host| host.canonical_recompiled_program.clone()).unwrap();
        let mapped_to = |entry_lo1: u32| {
            let mut ctx = RsContext::new();
            ctx.initialize_invalid_tlb_entries();
            ctx.tlb_entries.write(
                0,
                fn64_cpu_runtime::TlbEntryRaw {
                    page_mask: 0,
                    entry_hi: 0x0010_8000,
                    entry_lo0: 0x207,
                    entry_lo1,
                },
            );
            ctx
        };
        assert!(live.resolve_active_host(MAPPED_SHIM_PC, &mapped_to(0x247)).is_some());
        assert!(
            live.resolve_active_host(MAPPED_SHIM_PC, &mapped_to(0x287)).is_none(),
            "a VA remapped to other code no longer reaches the binding"
        );
        let mut unmapped = RsContext::new();
        unmapped.initialize_invalid_tlb_entries();
        assert!(
            live.resolve_active_host(MAPPED_SHIM_PC, &unmapped).is_none(),
            "an unmapped VA reaches no binding"
        );
        assert!(
            live.resolve_active_host(0x8000_0000 | DYNAMIC_SHIM_PA, &unmapped).is_some(),
            "the routine's KSEG0 alias reaches it without the TLB"
        );

        live.revalidate_running_thread_global(&mapped_to(0x247), storage.len());
        let mut global_moved = mapped_to(0x247);
        let mut changed = global_moved.tlb_entries[0];
        changed.entry_lo0 = 0x2c7;
        global_moved.tlb_entries.write(0, changed);
        let moved = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            live.revalidate_running_thread_global(&global_moved, storage.len());
        }));
        assert!(
            moved.is_err(),
            "a TLB write that moves the running-thread global's page traps"
        );
        assert_eq!(
            (scan.physical_start, scan.physical_end),
            (0x9000, 0xa000),
            "the scan stops at pages the TLB does not map at the same offset"
        );
        assert_eq!(evidence.active_bindings.len(), 1);
        assert_eq!(evidence.active_bindings[0].target_pc, MAPPED_SHIM_PC);
        assert_eq!(
            evidence.active_bindings[0].backing_physical_start,
            DYNAMIC_SHIM_PA
        );
        assert_eq!(
            with_host(|host| host.guest_running_thread_global),
            Some(RdramAddr::from_offset(0x8800))
        );

        with_executor(|executor| *executor = fn64_runtime::Executor::new());
        with_host(|host| *host = crate::HostState::default());
    }

    #[test]
    fn a_binding_relies_on_its_dependencies_dependencies() {
        // A (0x1000) depends on B (0x2000), which depends on C (0x3000) and a
        // static routine at 0x8000_5000; C reaches a raw callee at 0x4000.
        let va = |physical: u32| 0x0010_0000 + physical;
        let pending: BTreeMap<u32, (u32, u32, Vec<VaProof>)> = [
            (0x1000, (0x1000, 0x1040, Vec::new())),
            (0x2000, (0x2000, 0x2080, Vec::new())),
            (
                0x3000,
                (
                    0x3000,
                    0x3020,
                    vec![VaProof {
                        vaddr: va(0x4000),
                        physical: 0x4000,
                        bytes: 0x10,
                    }],
                ),
            ),
        ]
        .into();
        let dependencies: BTreeMap<u32, Vec<(u32, Option<u32>, u32)>> = [
            (0x1000, vec![(va(0x2000), Some(0x2000), 0x2000)]),
            (
                0x2000,
                vec![
                    (va(0x3000), Some(0x3000), 0x3000),
                    (0x8000_5000, None, 0x5000),
                ],
            ),
            (0x3000, Vec::new()),
        ]
        .into();
        let mut done = BTreeMap::new();
        closure_proofs(0x1000, &pending, &dependencies, &BTreeMap::new(), &mut done, &mut Vec::new());
        let proofs: Vec<(u32, u32, u32)> = done[&0x1000]
            .iter()
            .map(|p| (p.vaddr, p.physical, p.bytes))
            .collect();
        assert_eq!(
            proofs,
            vec![
                (va(0x2000), 0x2000, 0x80),
                (va(0x3000), 0x3000, 0x20),
                (va(0x4000), 0x4000, 0x10),
                (0x8000_5000, 0x5000, STATIC_ALIAS_CHECKED_BYTES),
            ]
        );
    }

    #[test]
    fn an_alias_in_another_region_must_reach_the_callee_its_jal_lands_on() {
        let binding = ActiveDynamicHostBindingV1 {
            callable: abi_host_shim_callable(AbiHostShimV1::OsGetThreadPri),
            target_physical: 0x9000,
            depends_on_physical: Vec::new(),
            reached_by_va: vec![VaProof {
                vaddr: 0x8000_a000,
                physical: 0xa000,
                bytes: 0x40,
            }],
            evidence: DynamicHostBindingEvidenceV1 {
                scan_sequence: 0,
                target_pc: 0x8000_9000,
                shim: AbiHostShimV1::OsGetThreadPri,
                backing_physical_start: 0x9000,
                backing_physical_end: 0x9040,
                auxiliary_backing_ranges: vec![(0xa000, 0xa040)],
                depends_on_targets: Vec::new(),
                backing_sha256: [0; 32],
                generation_sha256: [0; 32],
                writer_effects: Vec::new(),
            },
        };
        let entry = |entry_hi: u64, entry_lo0: u32, entry_lo1: u32| fn64_cpu_runtime::TlbEntryRaw {
            page_mask: 0,
            entry_hi,
            entry_lo0,
            entry_lo1,
        };
        let mut ctx = RsContext::new();
        ctx.initialize_invalid_tlb_entries();
        // VA 0x9000 reaches the routine's page.
        ctx.tlb_entries.write(0, entry(0x8000, 0x207, 0x247));
        assert!(binding.reached_from(0x8000_9000, &ctx));
        assert!(
            !binding.reached_from(0x0000_9000, &ctx),
            "its jal now lands on 0x0000a000, which reaches nothing"
        );
        ctx.tlb_entries.write(1, entry(0xa000, 0x287, 0x2c7));
        assert!(binding.reached_from(0x0000_9000, &ctx));
        ctx.tlb_entries.write(1, entry(0xa000, 0x307, 0x2c7));
        assert!(
            !binding.reached_from(0x0000_9000, &ctx),
            "the callee VA now reaches other code"
        );
    }

    #[test]
    fn a_tlb_alias_of_a_bound_kseg0_routine_calls_the_host_shim() {
        let mut storage = crate::test_support::process_lifetime_rdram_with_len(0x10000);
        put_code(&mut storage, &mapped_call_code(false));
        // Guest code at the bound routine would fault if it ever ran.
        put_word_storage(&mut storage, DYNAMIC_SHIM_PA, SENTINEL_UNSUPPORTED_WORD);

        install_dynamic_test_program(
            vec![AbiHostShimBindingV1 {
                target_pc: DYNAMIC_SHIM_PC,
                shim: AbiHostShimV1::OsSiDeviceBusy,
            }],
            &mut storage,
        );
        crate::run_to_idle();
        assert!(crate::is_thread_dead(0xd100));

        with_executor(|executor| *executor = fn64_runtime::Executor::new());
        with_host(|host| *host = crate::HostState::default());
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
    fn a_written_code_line_is_unsettled_until_the_next_resolution_scans_it() {
        let mut storage = crate::test_support::process_lifetime_rdram_with_len(0x10000);
        install_dynamic_test_program(Vec::new(), &mut storage);
        let live = with_host(|host| host.canonical_recompiled_program.clone()).unwrap();
        let ctx = RsContext::new();
        let mut bytes = vec![0u8; 0x10000];
        let mem = Rdram::new(&mut bytes);
        let at = GuestPc::new(DYNAMIC_SHIM_PC);
        assert!(
            live.dynamic_host_bindings_settled_at(at, &ctx, &mem),
            "no recognizer, nothing to scan"
        );

        install_dynamic_host_binding_recognizer_v1(Box::new(SentinelRecognizer {
            shim: AbiHostShimV1::OsSiDeviceBusy,
            backing_bytes: 0x44,
        }));
        fn64_cpu_runtime::notify_pi_dma_write(DYNAMIC_SHIM_PA, 4);
        assert!(!live.dynamic_host_bindings_settled_at(at, &ctx, &mem));
        live.refresh_dynamic_host_bindings_at(at, &ctx, &mem);
        assert!(live.dynamic_host_bindings_settled_at(at, &ctx, &mem));

        RUNNING_THREAD_PUBLISH_PENDING.with(|pending| pending.set(true));
        assert!(!live.dynamic_host_bindings_settled_at(at, &ctx, &mem));
        RUNNING_THREAD_PUBLISH_PENDING.with(|pending| pending.set(false));

        with_executor(|executor| *executor = fn64_runtime::Executor::new());
        with_host(|host| *host = crate::HostState::default());
    }

    #[test]
    fn overwriting_non_entry_backing_line_evicts_stale_dynamic_binding() {
        let mut storage = crate::test_support::process_lifetime_rdram_with_len(0x10000);
        let code = [
            0x3c08_8000, // lui $t0, 0x8000
            0x3508_9000, // ori $t0, $t0, 0x9000
            0x3c09_0000 | SENTINEL_UNSUPPORTED_WORD >> 16, // lui $t1, the sentinel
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
                    running_thread_global: None,
                })
            }
        }

        let mut storage = crate::test_support::process_lifetime_rdram_with_len(0x10000);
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
                    running_thread_global: None,
                })
            }
        }

        let mut storage = crate::test_support::process_lifetime_rdram_with_len(0x10000);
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
        let mut storage = crate::test_support::process_lifetime_rdram_with_len(0x10000);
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
                    running_thread_global: None,
                })
            }
        }

        // Part 1: Calling an UNRELATED routine in the same generation succeeds
        // and records the ambiguity without guessing.
        let mut storage = crate::test_support::process_lifetime_rdram_with_len(0x10000);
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
        let mut storage_ambig = crate::test_support::process_lifetime_rdram_with_len(0x10000);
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
        let mut storage2 = crate::test_support::process_lifetime_rdram_with_len(0x10000);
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
        let mut storage = crate::test_support::process_lifetime_rdram_with_len(0x10000);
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
                    running_thread_global: None,
                })
            }
        }

        let mut storage = crate::test_support::process_lifetime_rdram_with_len(0x10000);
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

    const AOT_CALLER_BANK: BankId = BankId::new(0xd002);
    const AOT_GUEST_COPY_BANK: BankId = BankId::new(0xd003);
    const AOT_CALLER_PC: u32 = 0x8000_6000;
    const AOT_RESUME_PC: u32 = AOT_CALLER_PC + 4;

    const AOT_THREAD_HANDLE: u32 = 0x8000_4000;
    const AOT_GLOBAL_PA: u32 = 0x8800;
    /// An ordinary routine on the same dirty page as the recognized one.
    const AOT_ORDINARY_PC: u32 = DYNAMIC_SHIM_PC + 0x100;

    thread_local! {
        static AOT_TRACE: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
        static AOT_TARGET: Cell<u32> = const { Cell::new(DYNAMIC_SHIM_PC) };
    }

    #[derive(Clone, Copy)]
    enum AotScenario {
        /// The call target's live bytes are recognized as a host routine.
        TargetRecognizedAfterInstall,
        /// No recognizer: the static guest copy is the routine.
        NoRecognizer,
        /// The call target is ordinary guest code, but its scan recognizes
        /// another routine on the page that names a running-thread global.
        ScanMovesRunningThreadGlobal,
    }

    struct KsegGlobalRecognizer;

    impl DynamicHostBindingRecognizerV1 for KsegGlobalRecognizer {
        fn recognizer_id(&self) -> &'static str {
            "test.kseg-global-recognizer.v1"
        }

        fn recognize(
            &self,
            input: &DynamicHostBindingScanInputV1<'_>,
        ) -> Result<DynamicHostBindingScanOutcomeV1, String> {
            let mut outcome = SentinelRecognizer {
                shim: AbiHostShimV1::OsGetThreadPri,
                backing_bytes: 0x44,
            }
            .recognize(input)?;
            outcome.running_thread_global = Some(0x8000_0000 | AOT_GLOBAL_PA);
            Ok(outcome)
        }
    }

    fn aot_caller_runner(
        entry: ExecutionKey,
        _budget: InstructionBudget,
        ctx: &mut RsContext,
        _mem: &mut Rdram<'_>,
    ) -> fn64_cpu_runtime::BlockRun {
        if entry.pc.get() == AOT_CALLER_PC {
            ctx.set_r(2, 0xdead);
            return fn64_cpu_runtime::BlockRun::new(
                BlockExit::ResolveCall {
                    source_bank: AOT_CALLER_BANK,
                    target_pc: GuestPc::new(AOT_TARGET.with(Cell::get)),
                    resume: ExecutionKey::new(AOT_CALLER_BANK, GuestPc::new(AOT_RESUME_PC)),
                },
                1,
            );
        }
        AOT_TRACE.with(|t| {
            t.borrow_mut()
                .push(format!("resumed v0={:#x}", ctx.r_u32(2)))
        });
        fn64_cpu_runtime::BlockRun::new(BlockExit::ThreadReturn, 1)
    }

    fn aot_guest_copy_runner(
        _entry: ExecutionKey,
        _budget: InstructionBudget,
        _ctx: &mut RsContext,
        mem: &mut Rdram<'_>,
    ) -> fn64_cpu_runtime::BlockRun {
        let global = mem.load_w(fn64_cpu_runtime::RDRAM_VBASE + u64::from(AOT_GLOBAL_PA)) as u32;
        AOT_TRACE.with(|t| {
            t.borrow_mut()
                .push(format!("guest copy saw global={global:#x}"))
        });
        fn64_cpu_runtime::BlockRun::new(BlockExit::ThreadReturn, 1)
    }

    /// An AOT caller whose call target is also a static guest bank. The
    /// live bytes at the target match a recognizer only after install, so
    /// the installed host catalog cannot list it. `generations` boots the
    /// way the reel does, with a (here empty) precompiled-generation catalog.
    fn install_aot_caller_program(storage: &mut [u8], target: u32, generations: bool) {
        with_executor(|executor| *executor = fn64_runtime::Executor::new());
        with_host(|host| *host = crate::HostState::default());
        crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
        put_word_storage(storage, DYNAMIC_SHIM_PA, SENTINEL_UNSUPPORTED_WORD);
        let target_word = if target == DYNAMIC_SHIM_PC {
            SENTINEL_UNSUPPORTED_WORD
        } else {
            0
        };
        let mut program = BlockProgram::new();
        program
            .register(
                CodeBank::new(AOT_CALLER_BANK, GuestPc::new(AOT_CALLER_PC), vec![0, 0]).unwrap(),
                GeneratedBankRunner::new_with_artifact_identity(
                    AOT_CALLER_BANK,
                    aot_caller_runner,
                    ProgramArtifactIdentity::new([0x55; 32]),
                ),
            )
            .unwrap();
        program
            .register(
                CodeBank::new(AOT_GUEST_COPY_BANK, GuestPc::new(target), vec![target_word])
                    .unwrap(),
                GeneratedBankRunner::new_with_artifact_identity(
                    AOT_GUEST_COPY_BANK,
                    aot_guest_copy_runner,
                    ProgramArtifactIdentity::new([0x66; 32]),
                ),
            )
            .unwrap();
        let entry = ExecutionKey::new(AOT_CALLER_BANK, GuestPc::new(AOT_CALLER_PC));
        let catalog_program =
            CatalogBlockProgramV1::new(program, entry, InstructionBudget::new(64).unwrap())
                .unwrap();
        let host_catalog = issue_abi_host_function_catalog_v1(Vec::new()).unwrap();
        let resolver = CatalogResolverInstallV1::new_with_abi_host_catalog(
            catalog_program,
            host_catalog,
            ProgramArtifactIdentity::new([0x77; 32]),
        );
        boot_test_catalog_with_dynamic_mapped(storage, resolver, AOT_CALLER_PC, generations);
    }

    fn boot_test_catalog_with_dynamic_mapped(
        storage: &mut [u8],
        resolver: CatalogResolverInstallV1,
        entry_pc: u32,
        generations: bool,
    ) {
        // SAFETY: `storage` lives for the entire duration of the test run.
        unsafe {
            if generations {
                let empty = BackedPrecompiledGenerationCatalogV1::new(
                    PrecompiledGenerationCatalog::new(),
                    Vec::new(),
                )
                .unwrap();
                boot_thread0_catalog_generation_program_with_dynamic_mapped_v1(
                    storage.as_mut_ptr(),
                    storage.len(),
                    CatalogGenerationInstallV1::new(resolver, empty).unwrap(),
                    test_boot_context(entry_pc),
                    0xd100,
                    10,
                );
            } else {
                boot_thread0_catalog_program_with_dynamic_mapped_v1(
                    storage.as_mut_ptr(),
                    storage.len(),
                    resolver,
                    test_boot_context(entry_pc),
                    0xd100,
                    10,
                );
            }
        }
    }

    fn run_aot_caller(scenario: AotScenario, generations: bool) -> Vec<String> {
        AOT_TRACE.with(|t| t.borrow_mut().clear());
        let target = match scenario {
            AotScenario::ScanMovesRunningThreadGlobal => AOT_ORDINARY_PC,
            _ => DYNAMIC_SHIM_PC,
        };
        AOT_TARGET.with(|t| t.set(target));
        let mut storage = crate::test_support::process_lifetime_rdram_with_len(0x10000);
        install_aot_caller_program(&mut storage, target, generations);
        with_host(|host| host.thread_handle_vrams.insert(0xd100, AOT_THREAD_HANDLE));
        match scenario {
            AotScenario::NoRecognizer => {}
            AotScenario::TargetRecognizedAfterInstall => {
                install_dynamic_host_binding_recognizer_v1(Box::new(SentinelRecognizer {
                    shim: AbiHostShimV1::OsSiDeviceBusy,
                    backing_bytes: 0x44,
                }));
            }
            AotScenario::ScanMovesRunningThreadGlobal => {
                install_dynamic_host_binding_recognizer_v1(Box::new(KsegGlobalRecognizer));
            }
        }
        if !matches!(scenario, AotScenario::NoRecognizer) {
            // The routine's bytes arrived through a code-producing channel
            // after the program was installed.
            mark_line_dirty(target & 0x1fff_ffff);
        }
        crate::run_to_idle();
        assert!(crate::is_thread_dead(0xd100));
        with_executor(|executor| *executor = fn64_runtime::Executor::new());
        with_host(|host| *host = crate::HostState::default());
        AOT_TRACE.with(|t| t.borrow().clone())
    }

    fn assert_aot_target_recognized(generations: bool) {
        assert_eq!(
            run_aot_caller(AotScenario::TargetRecognizedAfterInstall, generations),
            vec!["resumed v0=0x0".to_string()],
            "the static guest copy at the target must not run once a recognizer binds it"
        );
    }

    #[test]
    fn an_aot_call_resolves_to_a_host_binding_recognized_after_install() {
        assert_aot_target_recognized(false);
    }

    #[test]
    fn an_aot_call_through_a_generation_catalog_resolves_to_a_late_host_binding() {
        assert_aot_target_recognized(true);
    }

    #[test]
    fn an_aot_call_without_a_recognizer_runs_the_static_guest_copy() {
        assert_eq!(
            run_aot_caller(AotScenario::NoRecognizer, false),
            vec!["guest copy saw global=0x0".to_string()]
        );
    }

    #[test]
    fn an_aot_call_whose_scan_moves_the_running_thread_global_publishes_it_before_guest_code() {
        for generations in [false, true] {
            assert_eq!(
                run_aot_caller(AotScenario::ScanMovesRunningThreadGlobal, generations),
                vec![format!("guest copy saw global={AOT_THREAD_HANDLE:#x}")],
                "the callee must see the running thread's handle (generations: {generations})"
            );
        }
    }

    // Regression: a warm resident C-shard bank with no overlays must still
    // run the late dynamic host-binding scan on Call/JumpLink edges to a dirty
    // KSEG0 line instead of chaining past `late_call`.
    use fn64_cpu_runtime::c_turn::{self, Cost, Effect, Entries, Hot, Kind, Shard};

    const CHAIN_LATE_BASE: u32 = 0x8000_6000;
    const CHAIN_LATE_CALLEE: usize = 0x40;
    const CHAIN_LATE_LEN: usize = 0x48;
    const CHAIN_LATE_BANK: BankId = BankId::new(0xd00a);
    const CHAIN_LATE_OUT_PA: u32 = 0x4700;

    const fn chain_late_words() -> [u32; CHAIN_LATE_LEN] {
        let mut w = [0u32; CHAIN_LATE_LEN];
        w[0] = 0x03e0_8025; // or s0, ra, zero
        w[1] = 0x2408_0000; // addiu t0, zero, 0
        w[2] = 0x2508_0001; // addiu t0, t0, 1
        w[3] = 0x2909_0004; // slti t1, t0, 4
        w[4] = 0x1520_fffd; // bne t1, zero, word 2
        w[6] = 0x0c00_0000
            | (((CHAIN_LATE_BASE + 4 * CHAIN_LATE_CALLEE as u32) >> 2) & 0x03ff_ffff); // jal callee
        w[8] = 0x3c09_8000; // lui t1, 0x8000
        w[9] = 0xad22_4700; // sw v0, 0x4700(t1)
        w[10] = 0x0200_0008; // jr s0
        w[CHAIN_LATE_CALLEE] = 0x2402_0042; // addiu v0, zero, 0x42
        w[CHAIN_LATE_CALLEE + 1] = 0x03e0_0008; // jr ra
        w
    }

    static CHAIN_LATE_WORDS: [u32; CHAIN_LATE_LEN] = chain_late_words();

    const fn chain_late_costs() -> [Cost; CHAIN_LATE_LEN] {
        let mut c = [Cost::new(0, 0, 1, 0, 0); CHAIN_LATE_LEN];
        c[9] = Cost::new(0, 0, 0, 0, 1); // checked store
        c[4] = Cost::new(0, 0, 0, 1, 0);
        c[6] = Cost::new(0, 0, 0, 1, 0);
        c[10] = Cost::new(0, 0, 0, 1, 0);
        c[CHAIN_LATE_CALLEE + 1] = Cost::new(0, 0, 0, 1, 0);
        c
    }

    static CHAIN_LATE_COSTS: [Cost; CHAIN_LATE_LEN] = chain_late_costs();

    extern "C" fn chain_late_op(i: u32, r: &mut [u64; 31], _cond: u32, _limit: u32) -> Effect {
        let wr = |value| Effect {
            value,
            dest: 0,
            kind: Kind::Write as u32,
        };
        match i as usize {
            0 => r[15] = r[30],
            1 => r[7] = 0,
            2 => r[7] += 1,
            3 => r[8] = u64::from(r[7] < 4),
            4 => {
                return if r[8] != 0 {
                    Effect {
                        value: u64::from(CHAIN_LATE_BASE + 8),
                        dest: 0,
                        kind: Kind::Transfer as u32,
                    }
                } else {
                    Effect {
                        value: u64::from(CHAIN_LATE_BASE + 24),
                        dest: 0,
                        kind: Kind::Fallthrough as u32,
                    }
                };
            }
            6 => {
                return Effect {
                    value: u64::from(CHAIN_LATE_BASE + 4 * CHAIN_LATE_CALLEE as u32),
                    dest: 31,
                    kind: Kind::Call as u32,
                };
            }
            8 => r[8] = 0xffff_ffff_8000_0000,
            10 => {
                return Effect {
                    value: r[15],
                    dest: 0,
                    kind: Kind::Jump as u32,
                };
            }
            n if n == CHAIN_LATE_CALLEE => r[1] = 0x42,
            n if n == CHAIN_LATE_CALLEE + 1 => {
                return Effect {
                    value: r[30],
                    dest: 0,
                    kind: Kind::Jump as u32,
                };
            }
            _ => {}
        }
        wr(1)
    }

    fn chain_late_hot(_: &mut Hot) {}

    static CHAIN_LATE_SHARD: std::sync::LazyLock<Shard<'static>> =
        std::sync::LazyLock::new(|| Shard {
            bank: CHAIN_LATE_BANK,
            extent: CHAIN_LATE_BASE..CHAIN_LATE_BASE + 4 * CHAIN_LATE_LEN as u32,
            base: CHAIN_LATE_BASE,
            words: &CHAIN_LATE_WORDS,
            hot: chain_late_hot,
            entries: Entries::Resident(CHAIN_LATE_LEN),
            costs: &CHAIN_LATE_COSTS,
            operation: chain_late_op,
        });

    thread_local! {
        static CHAIN_LATE_ENABLED: Cell<bool> = const { Cell::new(false) };
    }

    fn chain_late_runner(
        e: ExecutionKey,
        b: InstructionBudget,
        c: &mut RsContext,
        m: &mut Rdram<'_>,
    ) -> fn64_cpu_runtime::BlockRun {
        let shard: &'static Shard<'static> = &CHAIN_LATE_SHARD;
        if CHAIN_LATE_ENABLED.get() {
            c_turn::run_bank_binary(
                &[(
                    CHAIN_LATE_BASE,
                    CHAIN_LATE_BASE + 4 * CHAIN_LATE_LEN as u32,
                    shard,
                )],
                CHAIN_LATE_BASE,
                CHAIN_LATE_BASE + 4 * CHAIN_LATE_LEN as u32,
                e,
                b,
                c,
                m,
            )
        } else {
            shard.run(e, b, c, m)
        }
    }

    struct ChainLateRecognizer;

    impl DynamicHostBindingRecognizerV1 for ChainLateRecognizer {
        fn recognizer_id(&self) -> &'static str {
            "chain-late-call.v1"
        }

        fn recognize(
            &self,
            input: &DynamicHostBindingScanInputV1<'_>,
        ) -> Result<DynamicHostBindingScanOutcomeV1, String> {
            let proposals = input
                .words
                .windows(2)
                .enumerate()
                .filter(|(_, w)| *w == [0x2402_0042, 0x03e0_0008])
                .map(|(i, _)| {
                    let start = input.physical_start + 4 * i as u32;
                    DynamicHostBindingProposalV1 {
                        target_pc: input.va_start + 4 * i as u32,
                        shim: AbiHostShimV1::OsSiDeviceBusy,
                        backing_physical_start: start,
                        backing_physical_end: start + 12,
                        auxiliary_backing_ranges: Vec::new(),
                        depends_on_targets: Vec::new(),
                    }
                })
                .collect();
            Ok(DynamicHostBindingScanOutcomeV1 {
                proposals,
                ambiguities: Vec::new(),
                running_thread_global: None,
            })
        }
    }

    fn run_chain_late_call(chain: bool, generations: bool) -> (u32, usize) {
        CHAIN_LATE_ENABLED.set(chain);
        with_executor(|executor| *executor = fn64_runtime::Executor::new());
        with_host(|host| *host = crate::HostState::default());
        crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
        let mut storage = crate::test_support::process_lifetime_rdram_with_len(0x10000);
        for (i, &w) in CHAIN_LATE_WORDS.iter().enumerate() {
            put_word_storage(&mut storage, (CHAIN_LATE_BASE & 0x1fff_ffff) + 4 * i as u32, w);
        }
        put_word_storage(&mut storage, CHAIN_LATE_OUT_PA, 0xffff_ffff);
        let mut program = BlockProgram::new();
        program.set_execution_destination_history_enabled(false);
        program
            .register(
                CodeBank::new(
                    CHAIN_LATE_BANK,
                    GuestPc::new(CHAIN_LATE_BASE),
                    CHAIN_LATE_WORDS.to_vec(),
                )
                .unwrap(),
                GeneratedBankRunner::new_with_artifact_identity(
                    CHAIN_LATE_BANK,
                    chain_late_runner,
                    ProgramArtifactIdentity::new([0x55; 32]),
                ),
            )
            .unwrap();
        let entry = ExecutionKey::new(CHAIN_LATE_BANK, GuestPc::new(CHAIN_LATE_BASE));
        let resolver = CatalogResolverInstallV1::new_with_abi_host_catalog(
            CatalogBlockProgramV1::new(program, entry, InstructionBudget::new(4096).unwrap())
                .unwrap(),
            issue_abi_host_function_catalog_v1(Vec::new()).unwrap(),
            ProgramArtifactIdentity::new([0x77; 32]),
        );
        boot_test_catalog_with_dynamic_mapped(&mut storage, resolver, CHAIN_LATE_BASE, generations);
        install_dynamic_host_binding_recognizer_v1(Box::new(ChainLateRecognizer));
        mark_line_dirty((CHAIN_LATE_BASE & 0x1fff_ffff) + 4 * CHAIN_LATE_CALLEE as u32);
        crate::run_to_idle();
        assert!(crate::is_thread_dead(0xd100));
        let bound = copy_dynamic_host_binding_evidence_v1()
            .unwrap()
            .active_bindings
            .len();
        let out = Rdram::new(&mut storage)
            .load_w(fn64_cpu_runtime::RDRAM_VBASE + u64::from(CHAIN_LATE_OUT_PA)) as u32;
        with_executor(|executor| *executor = fn64_runtime::Executor::new());
        with_host(|host| *host = crate::HostState::default());
        (out, bound)
    }

    #[test]
    fn single_shard_run_binds_late_host() {
        assert_eq!(run_chain_late_call(false, false), (0, 1));
        assert_eq!(run_chain_late_call(false, true), (0, 1));
    }

    #[test]
    fn c_shard_bank_chain_binds_late_host() {
        assert_eq!(run_chain_late_call(true, false), (0, 1));
    }

    #[test]
    fn c_shard_bank_chain_binds_late_host_generations() {
        assert_eq!(run_chain_late_call(true, true), (0, 1));
    }
}

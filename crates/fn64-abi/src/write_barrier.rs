//! Page-aligned process RDRAM, and the MMU write barrier built on it.
//!
//! # Why
//!
//! The canonical executable-mutation guard proves, at every dispatch boundary,
//! that no byte of the watched executable region changed without a declaration.
//! It proves it the only way a software guard can: by READING the region and
//! comparing it against a sealed baseline. On WM2000 that is a 1,513,056-byte
//! `memcmp` per boundary, measured at 26,525 ns, and it is 96% of leaf samples
//! in a live profile of the pinned route.
//!
//! `docs/plans/wm2000-playable-blocker-ledger.md` proves that no *software*
//! substitute can beat it: a digest, checksum or Merkle path must read the same
//! bytes to be trustworthy, so it is strictly worse than the `memcmp` it would
//! replace. The proof names exactly two escapes, both hardware: dirty bits, and
//! `mprotect` write-protection with a fault handler. The MMU learns of a write
//! *without reading anything*, which is why it is not subject to that floor.
//!
//! # What this is
//!
//! Two pieces, in dependency order.
//!
//! [`PageAlignedRdram`] replaces the malloc'd `Box<[u8]>` the process
//! allocation used to be. `mprotect` operates on whole pages, so protecting a
//! malloc'd buffer would protect unrelated heap objects sharing its first and
//! last pages -- their next write would fault somewhere with no handler and no
//! diagnosis. A dedicated `mmap` owns whole pages and nothing else does.
//!
//! [`Barrier`] write-protects the watched region, records the pages the guest
//! faults on, and re-arms. At a boundary the guard then compares only the
//! faulted pages against the baseline instead of the whole region.
//!
//! Two refinements keep the fault storm down without touching that argument.
//! Protection follows the WATCHED RANGES THEMSELVES: disjoint watched spans
//! are each protected on their own page-aligned bounds, and the gap pages
//! between them -- mutable RAM the guard does not watch -- stay writable and
//! never fault. And a page that faults in most boundaries (a hot `.data` page
//! inside a watched bank) is PROMOTED after a measured threshold: it stays
//! writable, so it stops faulting, but `take_dirty` still reports it at every
//! boundary, so the compared byte set never shrinks below the writable set.
//!
//! # The correctness argument, stated once
//!
//! The barrier must never let a mutation through that the scan would catch.
//! It does not, and the reason is that it observes at a strictly lower level
//! than the scan's own source of truth:
//!
//! - The scan's premise is "compare live RDRAM bytes against the baseline".
//!   Every such byte lives in this `mmap`.
//! - A byte of an `mprotect(PROT_READ)` page cannot change without a write
//!   fault. That is the MMU's guarantee, not this code's.
//! - So every byte the scan could find changed is in some page this barrier
//!   recorded. The dirty page set is a SUPERSET of the changed byte set.
//! - It is a strict superset in general: a store that rewrites a byte with the
//!   value it already held faults but changes nothing, and a page is 16 KiB
//!   while a store is 1-8 bytes. That is why the byte-level comparison still
//!   runs -- over the dirty pages instead of the whole region. The guard's
//!   ANSWER is unchanged; only the number of bytes read to reach it falls.
//!
//! This is the property that makes the barrier a substitute rather than a
//! weakening, and it is why it also catches the writers no declaration path
//! sees. `Rdram::as_mut_slice`, the DMA paths, the RSP and renderer slices and
//! the raw `RdramPtr` stores all bypass `set_write_observer` -- they are
//! exactly what the guard exists to catch -- and every one of them faults,
//! because the MMU does not care which Rust function issued the store. The
//! declaration path is not consulted here at all.
//!
//! # Failing to the scan
//!
//! Every case this cannot cover falls back to the full scan, which is the
//! behaviour that exists today: allocation failure, an `mprotect` refusal, a
//! fault outside the region, an overflow of the fixed-capacity dirty set, or
//! the barrier simply being off. There is no configuration in which a boundary
//! is decided by neither the barrier nor the scan.
//!
//! # Hosts
//!
//! The `mmap` allocation, the `sigaction` handler and its struct layouts are
//! Darwin's, so they exist only on macOS. Windows x64 tracks writes with
//! VirtualAlloc and GetWriteWatch. Every other host resolves to
//! [`BarrierMode::MemcmpScan`] with a heap [`ProcessRdram`].
//!
//! # Signal-handler discipline
//!
//! The handler runs on the guest store path, on a `corosensei` coroutine stack,
//! with whatever locks and `RefCell` borrows the runtime happened to be holding
//! when the store issued. It therefore does only lock-free atomic work and one
//! syscall -- scan the preallocated atomic slot table under each slot's
//! even/odd seqlock epoch, record the faulted page index in that slot's
//! preallocated atomic dirty array, and call `mprotect` -- and touches no
//! allocator, no `RefCell`, no TLS, and no lock. `SA_ONSTACK` is set.
//!
//! Delivery onto a coroutine stack is the obstacle that could have invalidated
//! the design; `reference/mprotect-bench/coroutine-fault.rs` settles it with
//! 2,000 faults across 20 suspend/resume cycles, asserting each store landed
//! after the handler re-armed.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

#[cfg(any(test, all(windows, target_arch = "x86_64")))]
mod write_watch;

/// Whether this host has an MMU barrier implementation.
const MMU_BARRIER_SUPPORTED: bool = cfg!(any(
    target_os = "macos",
    all(windows, target_arch = "x86_64")
));

// The `mprotect` and `mmap` surface, declared rather than pulled in as a
// dependency.
const PROT_READ: i32 = 0x1;
const PROT_WRITE: i32 = 0x2;
#[cfg(target_os = "macos")]
const MAP_PRIVATE: i32 = 0x0002;
#[cfg(target_os = "macos")]
const MAP_ANON: i32 = 0x1000;
#[cfg(target_os = "macos")]
const MAP_FAILED: *mut u8 = usize::MAX as *mut u8;

#[cfg(target_os = "macos")]
const SIGSEGV: i32 = 11;
#[cfg(target_os = "macos")]
const SIGBUS: i32 = 10;
#[cfg(target_os = "macos")]
const SA_SIGINFO: i32 = 0x0040;
#[cfg(target_os = "macos")]
const SA_ONSTACK: i32 = 0x0001;

#[cfg(target_os = "macos")]
extern "C" {
    fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, offset: i64) -> *mut u8;
    fn munmap(addr: *mut u8, len: usize) -> i32;
    fn mprotect(addr: *mut u8, len: usize, prot: i32) -> i32;
    fn sigaction(signal: i32, action: *const SigAction, old: *mut SigAction) -> i32;
    fn getpagesize() -> i32;
}

/// Never reached: without a mapping or a handler nothing is ever protected.
/// Reports failure so that a path which did reach it would poison and scan.
///
/// # Safety
///
/// Touches no memory; `unsafe` only to match the macOS declaration.
#[cfg(not(target_os = "macos"))]
unsafe fn mprotect(_addr: *mut u8, _len: usize, _prot: i32) -> i32 {
    -1
}

/// Darwin's `struct sigaction`, in the layout `sigaction(2)` expects.
///
/// Declared here rather than taken from a libc crate because the barrier needs
/// exactly this one structure. The field order is `__sigaction_u` (the handler
/// union), `sa_mask`, `sa_flags` -- `/usr/include/sys/signal.h`.
#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Clone, Copy)]
struct SigAction {
    handler: usize,
    mask: u32,
    flags: i32,
}

/// A process RDRAM allocation that owns whole pages.
///
/// Derefs to `[u8]`, so it substitutes for the `Box<[u8]>` it replaces at every
/// call site that only reads or writes bytes. The distinction that matters is
/// invisible through the `Deref`: this allocation starts on a page boundary and
/// no other object shares a page with it, so `mprotect` over any part of it
/// affects nothing else in the process.
pub struct PageAlignedRdram {
    base: *mut u8,
    /// Bytes the caller asked for.
    len: usize,
    /// Bytes actually mapped -- `len` rounded up to a page.
    #[cfg(target_os = "macos")]
    mapped: usize,
    #[cfg(all(windows, target_arch = "x86_64"))]
    mapping: std::sync::Arc<write_watch::Mapping>,
}

// The allocation is owned exclusively by whoever holds this value; the pointer
// is not shared and the type hands out no interior references beyond the
// ordinary `&`/`&mut` slice borrows. Sending it between threads is no less safe
// than sending a `Box<[u8]>`, and `HostState` is thread-local regardless.
unsafe impl Send for PageAlignedRdram {}

impl PageAlignedRdram {
    /// Allocate `len` zeroed bytes on whole pages.
    ///
    /// `mmap` of anonymous memory is guaranteed zero-filled, which is what the
    /// `vec![0; len]` this replaces relied on.
    ///
    /// Returns `None` if the mapping fails, and always on a host without an MMU
    /// barrier. The caller must then fall back to a
    /// heap allocation and run without a barrier -- the guard's scan is
    /// unconditional, so that lane is exactly today's behaviour.
    pub fn new(len: usize) -> Option<Self> {
        assert!(len > 0, "process RDRAM allocation must be nonempty");
        #[cfg(all(windows, target_arch = "x86_64"))]
        {
            let mapping = write_watch::Mapping::new(len)?;
            Some(Self {
                base: mapping.base as *mut u8,
                len,
                mapping,
            })
        }
        #[cfg(not(any(target_os = "macos", all(windows, target_arch = "x86_64"))))]
        {
            None
        }
        #[cfg(target_os = "macos")]
        {
            let page = page_size();
            let mapped = len.div_ceil(page) * page;
            // SAFETY: a fresh anonymous private mapping; no fixed address, no file.
            let base = unsafe {
                mmap(
                    std::ptr::null_mut(),
                    mapped,
                    PROT_READ | PROT_WRITE,
                    MAP_PRIVATE | MAP_ANON,
                    -1,
                    0,
                )
            };
            if base.is_null() || base == MAP_FAILED {
                return None;
            }
            debug_assert_eq!(base as usize % page, 0, "mmap returned an unaligned page");
            Some(Self { base, len, mapped })
        }
    }

    /// The base pointer, which is page-aligned.
    pub fn as_ptr(&self) -> *mut u8 {
        self.base
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl std::ops::Deref for PageAlignedRdram {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: `base` maps at least `len` readable bytes for our lifetime.
        unsafe { std::slice::from_raw_parts(self.base, self.len) }
    }
}

impl std::ops::DerefMut for PageAlignedRdram {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: as `deref`, and `&mut self` proves exclusive access.
        unsafe { std::slice::from_raw_parts_mut(self.base, self.len) }
    }
}

impl Drop for PageAlignedRdram {
    fn drop(&mut self) {
        #[cfg(all(windows, target_arch = "x86_64"))]
        self.mapping.unregister();
        // Restore write permission before unmapping. A page left `PROT_READ`
        // would be unmapped just the same, but leaving the barrier armed over
        // memory that is about to be recycled by the allocator is how a stray
        // fault ends up somewhere unexplainable.
        #[cfg(target_os = "macos")]
        // SAFETY: our own mapping, whole length.
        unsafe {
            mprotect(self.base, self.mapped, PROT_READ | PROT_WRITE);
            detach_mapping(self.base as usize, self.mapped);
            munmap(self.base, self.mapped);
        }
    }
}

/// The process RDRAM allocation, however it was obtained.
///
/// Two shapes, because the barrier must degrade rather than fail: a
/// page-aligned `mmap` when one is available, and the ordinary heap allocation
/// this replaced when it is not. Both deref to `[u8]`, so nothing that reads
/// RDRAM bytes can tell them apart -- only [`Self::is_page_aligned`] can, and
/// only the barrier asks.
///
/// A heap allocation is not a degraded correctness lane. The guard's scan runs
/// unconditionally today and continues to; the barrier is an optimization that
/// declines to engage, and the boundary answers exactly as it does now.
pub enum ProcessRdram {
    /// Whole pages, owned exclusively. Protectable.
    Mapped(PageAlignedRdram),
    /// Ordinary heap. Not protectable; the guard scans.
    Heap(Box<[u8]>),
}

impl ProcessRdram {
    /// Allocate `len` zeroed bytes, page-aligned when possible.
    ///
    /// Falls back to the heap on `mmap` failure, which keeps boot working on a
    /// machine or configuration where the mapping is refused.
    ///
    /// `FN64_HEAP_RDRAM=1` forces the heap lane. That exists for the A/B: it
    /// puts the pre-change allocation and the page-aligned one in the SAME
    /// binary, so "the output is byte-identical" is a statement about one
    /// program under two settings rather than about two separately compiled
    /// programs that might differ for unrelated reasons.
    pub fn new(len: usize) -> Self {
        if heap_forced() {
            return Self::Heap(vec![0u8; len].into_boxed_slice());
        }
        match PageAlignedRdram::new(len) {
            Some(mapped) => Self::Mapped(mapped),
            None => Self::Heap(vec![0u8; len].into_boxed_slice()),
        }
    }

    /// Adopt an already-populated heap allocation.
    ///
    /// The bootstrap transaction builds RDRAM before this type exists; this is
    /// how the finished bytes arrive without a second copy when they are
    /// already heap-resident.
    pub fn from_boxed(storage: Box<[u8]>) -> Self {
        Self::Heap(storage)
    }

    /// Whether this allocation can be `mprotect`ed without touching anything
    /// else in the process.
    pub fn is_page_aligned(&self) -> bool {
        matches!(self, Self::Mapped(_))
    }

    pub fn as_mut_ptr(&mut self) -> *mut u8 {
        match self {
            Self::Mapped(mapped) => mapped.as_ptr(),
            Self::Heap(heap) => heap.as_mut_ptr(),
        }
    }
}

impl std::ops::Deref for ProcessRdram {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Mapped(mapped) => mapped,
            Self::Heap(heap) => heap,
        }
    }
}

impl std::ops::DerefMut for ProcessRdram {
    fn deref_mut(&mut self) -> &mut [u8] {
        match self {
            Self::Mapped(mapped) => mapped,
            Self::Heap(heap) => heap,
        }
    }
}

/// Windows x64 validates this granule on every query. Other non-Darwin hosts scan.
#[cfg(not(target_os = "macos"))]
pub fn page_size() -> usize {
    4096
}

/// Host page size, read once.
#[cfg(target_os = "macos")]
pub fn page_size() -> usize {
    static SIZE: AtomicUsize = AtomicUsize::new(0);
    let cached = SIZE.load(Ordering::Relaxed);
    if cached != 0 {
        return cached;
    }
    // SAFETY: no arguments, no state.
    let size = unsafe { getpagesize() } as usize;
    assert!(
        size.is_power_of_two(),
        "host page size is not a power of two"
    );
    SIZE.store(size, Ordering::Relaxed);
    size
}

/// Whether the heap allocation lane is forced, for the A/B.
fn heap_forced() -> bool {
    static FORCED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FORCED.get_or_init(|| env_flag("FN64_HEAP_RDRAM"))
}

/// Read a boolean environment flag, where only an affirmative value is on.
///
/// Absent, empty, and `0` all mean off. Anything else affirmative -- `1`,
/// `true`, `yes`, `on`, any case, surrounding whitespace ignored -- means on,
/// and any other value means off.
///
/// One helper rather than three hand-rolled predicates because the hand-rolled
/// version got it wrong in a way that silently invalidated an A/B: see
/// [`requested`].
/// `&'static str` since task 2.2b: `crate::diag_env::diag_env` requires a
/// literal name so `scripts/knob-registry.py` can see every knob it reads.
/// Every caller already passes a literal.
fn env_flag(name: &'static str) -> bool {
    crate::diag_env::diag_env(name).is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Strongly-typed half-open physical RDRAM byte range (`start < end`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RdramRange {
    start: u32,
    end: u32,
}

impl RdramRange {
    pub const fn try_new(start: u32, end: u32) -> Option<Self> {
        if start < end {
            Some(Self { start, end })
        } else {
            None
        }
    }

    pub const fn start(self) -> u32 {
        self.start
    }

    pub const fn end(self) -> u32 {
        self.end
    }

    pub const fn len(self) -> u32 {
        self.end - self.start
    }

    pub const fn as_tuple(self) -> (u32, u32) {
        (self.start, self.end)
    }
}

/// Strongly-typed half-open dirty physical byte span reported by a
/// [`WriteTracker`] (`start < end`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DirtyPageSpan {
    start: u32,
    end: u32,
}

impl DirtyPageSpan {
    pub const fn try_new(start: u32, end: u32) -> Option<Self> {
        if start < end {
            Some(Self { start, end })
        } else {
            None
        }
    }

    pub const fn start(self) -> u32 {
        self.start
    }

    pub const fn end(self) -> u32 {
        self.end
    }

    pub const fn as_tuple(self) -> (u32, u32) {
        (self.start, self.end)
    }
}

/// A borrowed dirty span list, checked to hold valid [`DirtyPageSpan`]s in
/// ascending order without overlap, which the search for watched ranges relies
/// on. The guard normalizes its buffer before lending it. A list that is not in
/// order makes the caller scan everything.
///
/// Dispatch boundaries average under one dirty page, so this borrows rather
/// than copying into a `MAX_DIRTY_PAGES` array, which wrote 4 KiB per
/// boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirtySpanSet<'a>(&'a [(u32, u32)]);

impl<'a> DirtySpanSet<'a> {
    pub fn try_new(raw: &'a [(u32, u32)]) -> Option<Self> {
        let mut previous_end = 0;
        raw.iter()
            .all(|&(start, end)| {
                let ascending = previous_end <= start;
                previous_end = end;
                ascending && DirtyPageSpan::try_new(start, end).is_some()
            })
            .then_some(Self(raw))
    }

    pub fn as_tuples(self) -> &'a [(u32, u32)] {
        self.0
    }

    pub fn len(self) -> usize {
        self.0.len()
    }

    pub fn is_empty(self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(self) -> impl Iterator<Item = DirtyPageSpan> + 'a {
        self.0.iter().map(|&(start, end)| DirtyPageSpan { start, end })
    }
}

/// Active dirty-range tracking policy at executable-mutation boundaries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarrierMode {
    /// Hardware `mprotect(PROT_READ)` write-protection with fault-driven dirty
    /// page tracking (default in play mode).
    Mprotect,
    /// Windows x64 dirty bits, consumed at the same guard boundaries.
    #[cfg(all(windows, target_arch = "x86_64"))]
    WriteWatch,
    /// Full-region `memcmp` baseline scan (explicit opt-out via
    /// `FN64_MPROTECT_BARRIER=0|false|no|off|""`).
    MemcmpScan,
}

impl BarrierMode {
    /// Pure resolution of an optional `FN64_MPROTECT_BARRIER` value against
    /// `default_mode`. Explicit empty or falsy spellings (`""`, `"0"`,
    /// `"false"`, `"no"`, `"off"`) always select [`Self::MemcmpScan`]; explicit
    /// affirmatives (`"1"`, `"true"`, `"yes"`, `"on"`) always select
    /// [`Self::Mprotect`]; `None` selects `default_mode`.
    pub fn resolve(env_value: Option<&str>, default_mode: Self) -> Self {
        match env_value {
            None => default_mode,
            Some(raw) => {
                if matches!(
                    raw.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                ) {
                    Self::Mprotect
                } else {
                    Self::MemcmpScan
                }
            }
        }
    }

    /// Demote [`Self::Mprotect`] on a host that has no barrier to run.
    fn on_host(self, mmu_barrier_supported: bool) -> Self {
        if mmu_barrier_supported {
            self
        } else {
            Self::MemcmpScan
        }
    }
}

/// Outcome of querying a [`WriteTracker`] at a dispatch or commit boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirtyCheckOutcome<'a> {
    /// Only bytes inside these ascending, disjoint dirty spans may have changed
    /// since the barrier was armed.
    DirtySpans(DirtySpanSet<'a>),
    /// Caller must scan the full watched region against the sealed baseline.
    FullScanRequired,
}

/// Strongly-typed seam for executable-memory dirty-range detection.
pub trait WriteTracker {
    fn mode(&self) -> BarrierMode;

    fn with_dirty_spans<R>(&self, f: impl FnOnce(DirtyCheckOutcome<'_>) -> R) -> R;
}

/// Full-scan [`WriteTracker`] implementation (always requests a full `memcmp`
/// over watched executable ranges).
#[derive(Clone, Copy, Debug, Default)]
pub struct MemcmpTracker;

impl WriteTracker for MemcmpTracker {
    #[inline]
    fn mode(&self) -> BarrierMode {
        BarrierMode::MemcmpScan
    }

    #[inline]
    fn with_dirty_spans<R>(&self, f: impl FnOnce(DirtyCheckOutcome<'_>) -> R) -> R {
        f(DirtyCheckOutcome::FullScanRequired)
    }
}

/// Hardware `mprotect`-backed [`WriteTracker`] implementation backed by the
/// process [`guard`] barrier, falling back cleanly to
/// [`DirtyCheckOutcome::FullScanRequired`] whenever the barrier is inactive or
/// overflowed.
#[derive(Clone, Copy, Debug, Default)]
pub struct MprotectTracker;

impl WriteTracker for MprotectTracker {
    #[inline]
    fn mode(&self) -> BarrierMode {
        BarrierMode::Mprotect
    }

    #[inline]
    fn with_dirty_spans<R>(&self, f: impl FnOnce(DirtyCheckOutcome<'_>) -> R) -> R {
        guarded_spans(f)
    }
}

#[inline]
fn guarded_spans<R>(f: impl FnOnce(DirtyCheckOutcome<'_>) -> R) -> R {
    guard::with_dirty_spans(|spans| match spans {
        Some(raw_spans) if raw_spans.len() <= MAX_DIRTY_PAGES => {
            match DirtySpanSet::try_new(raw_spans) {
                Some(set) => f(DirtyCheckOutcome::DirtySpans(set)),
                None => f(DirtyCheckOutcome::FullScanRequired),
            }
        }
        _ => f(DirtyCheckOutcome::FullScanRequired),
    })
}

/// Concrete dispatch enum over the active [`WriteTracker`] implementation.
#[derive(Clone, Copy, Debug)]
pub enum ActiveWriteTracker {
    Mprotect(MprotectTracker),
    #[cfg(all(windows, target_arch = "x86_64"))]
    WriteWatch,
    Memcmp(MemcmpTracker),
}

impl WriteTracker for ActiveWriteTracker {
    #[inline]
    fn mode(&self) -> BarrierMode {
        match self {
            Self::Mprotect(t) => t.mode(),
            #[cfg(all(windows, target_arch = "x86_64"))]
            Self::WriteWatch => BarrierMode::WriteWatch,
            Self::Memcmp(t) => t.mode(),
        }
    }

    #[inline]
    fn with_dirty_spans<R>(&self, f: impl FnOnce(DirtyCheckOutcome<'_>) -> R) -> R {
        match self {
            Self::Mprotect(t) => t.with_dirty_spans(f),
            #[cfg(all(windows, target_arch = "x86_64"))]
            Self::WriteWatch => guarded_spans(f),
            Self::Memcmp(t) => t.with_dirty_spans(f),
        }
    }
}

/// Default [`BarrierMode`] when `FN64_MPROTECT_BARRIER` is unset.
///
/// Play mode (`#[cfg(not(test))]`) defaults to [`BarrierMode::Mprotect`] so
/// whole-region `memcmp` scans are eliminated by default; `fn64-abi`'s own
/// unit-test binary defaults to [`BarrierMode::MemcmpScan`] unless
/// `FN64_MPROTECT_BARRIER=1` is explicitly set so ordinary unit tests avoid
/// installing a process-wide signal handler unless requested. Windows x64 play
/// uses write watch. Hosts without a barrier scan.
pub const fn default_barrier_mode() -> BarrierMode {
    #[cfg(all(not(test), target_os = "macos"))]
    {
        BarrierMode::Mprotect
    }
    #[cfg(all(not(test), windows, target_arch = "x86_64"))]
    {
        BarrierMode::WriteWatch
    }
    #[cfg(any(
        test,
        not(any(target_os = "macos", all(windows, target_arch = "x86_64")))
    ))]
    {
        BarrierMode::MemcmpScan
    }
}

/// Active [`BarrierMode`] resolved once per process from
/// `FN64_MPROTECT_BARRIER` and [`default_barrier_mode`]. A host without an MMU
/// barrier says so once when the variable asks for one, so an A/B cannot read
/// two scan lanes as a comparison.
pub fn active_barrier_mode() -> BarrierMode {
    static MODE: std::sync::OnceLock<BarrierMode> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| {
        let raw = crate::diag_env::diag_env("FN64_MPROTECT_BARRIER");
        let resolved = BarrierMode::resolve(raw.as_deref(), default_barrier_mode());
        #[cfg(all(windows, target_arch = "x86_64"))]
        let resolved = match resolved {
            BarrierMode::Mprotect => BarrierMode::WriteWatch,
            other => other,
        };
        let mode = resolved.on_host(MMU_BARRIER_SUPPORTED);
        if mode != resolved {
            eprintln!("[mprotect-barrier] unsupported on this host; using the memcmp scan");
        }
        mode
    })
}

/// Returns the active [`WriteTracker`] for this process.
#[inline]
pub fn active_write_tracker() -> ActiveWriteTracker {
    match active_barrier_mode() {
        BarrierMode::Mprotect => ActiveWriteTracker::Mprotect(MprotectTracker),
        #[cfg(all(windows, target_arch = "x86_64"))]
        BarrierMode::WriteWatch => ActiveWriteTracker::WriteWatch,
        BarrierMode::MemcmpScan => ActiveWriteTracker::Memcmp(MemcmpTracker),
    }
}

/// Whether the native write barrier is requested for this process.
///
/// Defaults to **on** in macOS play mode (`#[cfg(not(test))]`), and can be explicitly
/// disabled for A/B comparison with `FN64_MPROTECT_BARRIER=0` (or `""`/`false`/`no`/`off`).
pub fn requested() -> bool {
    active_barrier_mode() != BarrierMode::MemcmpScan
}

/// Count of `mprotect` calls and nanoseconds spent inside them, by call site.
///
/// # Why this exists before any optimisation did
///
/// The post-barrier profile attributed 50.9% of remaining self time to
/// `__mprotect` and inferred ~182,892 calls at ~1.7 us from the boundary count.
/// Both halves of that are inference: a sampling profiler attributes samples,
/// not calls, and a boundary count is not a syscall count -- the handler issues
/// one per FAULT, and `arm`/`take_dirty` each issue one per boundary they
/// actually run on, which is not every boundary.
///
/// A previous measurement on this same barrier was fabricated by exactly this
/// shape of unverified inference, so the count is counted. `FN64_MPROTECT_
/// BARRIER_SYSCALLS=1`; inert otherwise, and the gate is read once into a
/// `OnceLock` so the disabled lane is a predictable branch on a cached bool.
///
/// The clock is read only when enabled. `Instant::now` is a `mach_absolute_
/// time` on Darwin, cheap relative to the syscall it brackets but not free,
/// which is why the equivalence run is made with this off.
mod syscalls {
    use std::sync::atomic::{AtomicU64, Ordering};

    /// One (count, nanoseconds) pair per call site.
    pub struct Site {
        pub calls: AtomicU64,
        pub nanos: AtomicU64,
    }

    impl Site {
        const fn new() -> Self {
            Self {
                calls: AtomicU64::new(0),
                nanos: AtomicU64::new(0),
            }
        }
    }

    /// `arm` -- protect the whole span at a boundary.
    pub static ARM: Site = Site::new();
    /// `take_dirty` -- unprotect the whole span at a boundary. Since the
    /// selective re-protect this is only the overflow and teardown fallback.
    pub static DISARM: Site = Site::new();
    /// `take_dirty` -- re-protect one page: a newly faulted non-hot page
    /// (keeping the window open), or a hot page at its periodic re-arm.
    pub static REPROTECT: Site = Site::new();
    /// The fault handler -- unprotect one page so the store can retire.
    pub static FAULT: Site = Site::new();

    pub fn enabled() -> bool {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ENABLED.get_or_init(|| super::env_flag("FN64_MPROTECT_BARRIER_SYSCALLS"))
    }

    /// Record one call. Called from the signal handler for `FAULT`, so it does
    /// nothing but add to two atomics -- no allocation, no lock, no formatting.
    pub fn note(site: &Site, nanos: u64) {
        site.calls.fetch_add(1, Ordering::Relaxed);
        site.nanos.fetch_add(nanos, Ordering::Relaxed);
    }

    /// Print at exit, for the same reason the served/fell-back stats do: the
    /// harness `main` is hashed into the program identity and must not change.
    pub fn arm_report() {
        if !enabled() {
            return;
        }
        extern "C" fn at_exit() {
            let line = |name: &str, site: &Site| {
                let calls = site.calls.load(Ordering::Relaxed);
                let nanos = site.nanos.load(Ordering::Relaxed);
                let mean = if calls == 0 {
                    0.0
                } else {
                    nanos as f64 / calls as f64
                };
                format!(
                    "{name}={calls} ({:.1}ms, {mean:.0}ns each)",
                    nanos as f64 / 1e6
                )
            };
            let sites = [
                ("arm", &ARM),
                ("disarm", &DISARM),
                ("reprotect", &REPROTECT),
                ("fault", &FAULT),
            ];
            let total_calls: u64 = sites
                .iter()
                .map(|(_, site)| site.calls.load(Ordering::Relaxed))
                .sum();
            let total_nanos: u64 = sites
                .iter()
                .map(|(_, site)| site.nanos.load(Ordering::Relaxed))
                .sum();
            let breakdown = sites
                .iter()
                .map(|(name, site)| line(name, site))
                .collect::<Vec<_>>()
                .join(" ");
            println!(
                "[mprotect-syscalls] total={total_calls} ({:.1}ms) {breakdown}",
                total_nanos as f64 / 1e6,
            );
            use std::io::Write as _;
            let _ = std::io::stdout().flush();
        }
        static ARMED: std::sync::Once = std::sync::Once::new();
        ARMED.call_once(|| {
            extern "C" {
                fn atexit(f: extern "C" fn()) -> i32;
            }
            // SAFETY: a plain `extern "C" fn()` with no arguments.
            unsafe { atexit(at_exit) };
        });
    }
}

/// `mprotect`, timed and counted when the syscall census is on.
///
/// One wrapper rather than three timing blocks, so no call site can be counted
/// at one place and not another -- which is how a census undercounts and then
/// "proves" the syscall is not the cost.
///
/// # Safety
///
/// As `mprotect`: `addr` must be page-aligned and `[addr, addr + len)` inside a
/// mapping this process owns.
unsafe fn timed_mprotect(site: &syscalls::Site, addr: *mut u8, len: usize, prot: i32) -> i32 {
    if !syscalls::enabled() {
        return mprotect(addr, len, prot);
    }
    let started = std::time::Instant::now();
    let result = mprotect(addr, len, prot);
    syscalls::note(site, started.elapsed().as_nanos() as u64);
    result
}

/// Largest number of distinct dirty pages the barrier will track per boundary.
///
/// Beyond this the barrier gives up on the boundary and reports "everything may
/// be dirty", which routes the caller to the full scan. Sized well past the
/// measured distribution -- mean 0.68 pages per boundary, 98.7% at four or
/// fewer, and the fault/scan break-even is 9 -- so overflowing is both rare and
/// harmless: it costs the scan that would have run anyway.
pub(crate) const MAX_DIRTY_PAGES: usize = 512;

/// Largest number of disjoint protected spans the barrier tracks at once.
///
/// Watched ranges that page-align into more than this many disjoint spans are
/// coalesced into their bounding span, so a complex watched layout can never
/// fail the barrier -- it falls back to protecting the gaps too, which is the
/// pre-change behaviour and is always sound (the gaps only cost spurious
/// faults, never a missed write).
const MAX_PROTECTED_SPANS: usize = 16;

/// Largest number of concurrent mprotect barriers active in one process.
///
/// Each live executor or test thread with its own `PageAlignedRdram` claims one
/// slot for the lifetime of its [`Barrier`]. Slots live in `.bss`, so untouched
/// slots fault no physical pages, and [`ACTIVE_SLOT_HIGH_WATER`] caps the fault
/// handler's scan at the highest slot index ever claimed (1 slot in
/// single-executor play mode).
const MAX_BARRIER_SLOTS: usize = 128;

/// One armed barrier's signal-handler-visible state.
///
/// Every field is an atomic, and the dirty set is a fixed-size preallocated
/// array. Nothing here allocates, locks, or borrows, because the handler runs
/// with the runtime's `RefCell`s potentially borrowed and its locks
/// potentially held.
///
/// # Concurrency protocol
///
/// Slot claim, overlap rejection, detach, and release are serialized by
/// `SLOT_REGISTRY_LOCK`, which `fault_handler` never acquires. `handle_fault`
/// inspects slots lock-free using the `seq` even/odd epoch:
///
/// - `seq` is odd while `rdram_base`, `span_count`, `span_starts`, and
///   `span_ends` are being written (claim) or cleared (release/detach).
/// - `seq` is even while the slot is quiescent, and those metadata fields are
///   immutable for the entire even epoch.
/// - `handle_fault` loads `seq1` (Acquire), skips if odd or `!armed`, matches
///   spans and loads `rdram_base`, issues an `Acquire` fence, and re-reads
///   `seq2`. A match is trusted only when `seq1 == seq2`. This closes the
///   torn-span / slot-reuse interleaving where thread B tears down and thread C
///   reclaims slot J while thread A's signal handler is scanning slot J.
/// - Arm/disarm ordering keeps `armed == true` whenever any span page is
///   `PROT_READ`: `arm` sets `armed = true` before `mprotect(PROT_READ)`, and
///   `force_disarm`, overflow, `poison_self`, `release_slot`, and `poison`
///   restore `PROT_READ | PROT_WRITE` before setting `armed = false`.
struct BarrierSlot {
    /// Even = quiescent metadata; odd = metadata mutation in progress.
    seq: AtomicU64,
    /// Claimed by a live `Barrier`. Only modified under `SLOT_REGISTRY_LOCK`.
    in_use: AtomicBool,
    /// Whether a fault in this slot's spans should be handled rather than forwarded.
    armed: AtomicBool,
    /// Set if the underlying `PageAlignedRdram` was dropped before this `Barrier`.
    detached: AtomicBool,
    /// Set if `mprotect` failed on this slot.
    poisoned: AtomicBool,
    /// Base of the RDRAM allocation. Dirty page indices are relative to this,
    /// so one index space covers every protected span.
    rdram_base: AtomicUsize,
    /// Number of protected spans in `span_starts`/`span_ends`.
    span_count: AtomicUsize,
    /// Host addresses of the protected spans, ascending and disjoint. A fault
    /// is owned by the span whose `[start, end)` contains it; a fault in a gap
    /// between spans is not owned and cannot happen, because gaps are not
    /// protected.
    span_starts: [AtomicUsize; MAX_PROTECTED_SPANS],
    span_ends: [AtomicUsize; MAX_PROTECTED_SPANS],
    /// Encoded page index (`page_index + 1`, 0 = empty) per dirty slot.
    dirty: [AtomicU64; MAX_DIRTY_PAGES],
    /// Number of slots used. Saturates at `MAX_DIRTY_PAGES`, and a value of
    /// `MAX_DIRTY_PAGES` means "overflowed, assume everything dirty".
    dirty_len: AtomicUsize,
}

#[allow(clippy::declare_interior_mutable_const)]
const DIRTY_INIT: AtomicU64 = AtomicU64::new(0);
#[allow(clippy::declare_interior_mutable_const)]
const SPAN_INIT: AtomicUsize = AtomicUsize::new(0);
#[allow(clippy::declare_interior_mutable_const)]
const SLOT_INIT: BarrierSlot = BarrierSlot {
    seq: AtomicU64::new(0),
    in_use: AtomicBool::new(false),
    armed: AtomicBool::new(false),
    detached: AtomicBool::new(false),
    poisoned: AtomicBool::new(false),
    rdram_base: AtomicUsize::new(0),
    span_count: AtomicUsize::new(0),
    span_starts: [SPAN_INIT; MAX_PROTECTED_SPANS],
    span_ends: [SPAN_INIT; MAX_PROTECTED_SPANS],
    dirty: [DIRTY_INIT; MAX_DIRTY_PAGES],
    dirty_len: AtomicUsize::new(0),
};

static SLOTS: [BarrierSlot; MAX_BARRIER_SLOTS] = [SLOT_INIT; MAX_BARRIER_SLOTS];
static ACTIVE_SLOT_HIGH_WATER: AtomicUsize = AtomicUsize::new(0);
static SLOT_REGISTRY_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// A fault or `mprotect` failure occurred that the barrier could not account
/// for. Latched, never cleared: every subsequent boundary must scan.
static POISONED: AtomicBool = AtomicBool::new(false);

fn claim_slot(base: usize, spans: &[(usize, usize)]) -> Option<usize> {
    let _guard = SLOT_REGISTRY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let high = ACTIVE_SLOT_HIGH_WATER
        .load(Ordering::Relaxed)
        .min(MAX_BARRIER_SLOTS);
    // Reject overlapping live spans so two concurrent Barriers cannot shadow
    // one another in `handle_fault`'s address lookup.
    for idx in 0..high {
        let slot = &SLOTS[idx];
        if !slot.in_use.load(Ordering::Relaxed) || slot.detached.load(Ordering::Relaxed) {
            continue;
        }
        let count = slot.span_count.load(Ordering::Relaxed).min(MAX_PROTECTED_SPANS);
        for i in 0..count {
            let existing_start = slot.span_starts[i].load(Ordering::Relaxed);
            let existing_end = slot.span_ends[i].load(Ordering::Relaxed);
            for &(new_start, new_end) in spans {
                if new_start < existing_end && existing_start < new_end {
                    return None;
                }
            }
        }
    }
    // Always reuse the lowest free slot so single-executor reboots stay on slot
    // 0 and keep `ACTIVE_SLOT_HIGH_WATER == 1`.
    let free_idx = (0..MAX_BARRIER_SLOTS).find(|&idx| !SLOTS[idx].in_use.load(Ordering::Relaxed))?;
    let slot = &SLOTS[free_idx];
    let seq = slot.seq.load(Ordering::Relaxed);
    debug_assert_eq!(seq & 1, 0, "free barrier slot must have an even epoch");
    slot.armed.store(false, Ordering::SeqCst);
    slot.seq.store(seq.wrapping_add(1), Ordering::Relaxed);
    std::sync::atomic::fence(Ordering::SeqCst);

    slot.detached.store(false, Ordering::Relaxed);
    slot.poisoned.store(false, Ordering::Relaxed);
    slot.dirty_len.store(0, Ordering::Relaxed);
    slot.rdram_base.store(base, Ordering::Relaxed);
    for (i, &(start, end)) in spans.iter().enumerate() {
        slot.span_starts[i].store(start, Ordering::Relaxed);
        slot.span_ends[i].store(end, Ordering::Relaxed);
    }
    for i in spans.len()..MAX_PROTECTED_SPANS {
        slot.span_starts[i].store(0, Ordering::Relaxed);
        slot.span_ends[i].store(0, Ordering::Relaxed);
    }
    slot.span_count.store(spans.len(), Ordering::Relaxed);

    slot.seq.store(seq.wrapping_add(2), Ordering::Release);
    slot.in_use.store(true, Ordering::Release);
    ACTIVE_SLOT_HIGH_WATER.fetch_max(free_idx + 1, Ordering::Release);
    Some(free_idx)
}

fn release_slot(slot_index: usize, spans: &[(usize, usize)]) {
    let _guard = SLOT_REGISTRY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let slot = &SLOTS[slot_index];
    // If dropped while armed and still mapped, restore write permission before
    // clearing `armed` so no page is left `PROT_READ` without a handler.
    // Holding `SLOT_REGISTRY_LOCK` prevents `PageAlignedRdram::drop` from
    // unmapping concurrently.
    if !slot.detached.load(Ordering::Acquire) && slot.armed.load(Ordering::Acquire) {
        for &(start, end) in spans {
            // SAFETY: our own page-aligned mapping, still live while
            // `!slot.detached` under `SLOT_REGISTRY_LOCK`.
            let res = unsafe {
                timed_mprotect(
                    &syscalls::DISARM,
                    start as *mut u8,
                    end - start,
                    PROT_READ | PROT_WRITE,
                )
            };
            if res != 0 {
                POISONED.store(true, Ordering::Relaxed);
            }
        }
    }
    slot.armed.store(false, Ordering::SeqCst);
    let seq = slot.seq.load(Ordering::Relaxed);
    debug_assert_eq!(seq & 1, 0, "live barrier slot must have an even epoch");
    slot.seq.store(seq.wrapping_add(1), Ordering::Relaxed);
    std::sync::atomic::fence(Ordering::SeqCst);

    let prev_used = slot.dirty_len.load(Ordering::Relaxed).min(MAX_DIRTY_PAGES);
    for i in 0..prev_used {
        slot.dirty[i].store(0, Ordering::Relaxed);
    }
    slot.dirty_len.store(0, Ordering::Relaxed);
    slot.rdram_base.store(0, Ordering::Relaxed);
    slot.span_count.store(0, Ordering::Relaxed);
    for i in 0..MAX_PROTECTED_SPANS {
        slot.span_starts[i].store(0, Ordering::Relaxed);
        slot.span_ends[i].store(0, Ordering::Relaxed);
    }
    slot.detached.store(false, Ordering::Relaxed);
    slot.poisoned.store(false, Ordering::Relaxed);

    slot.seq.store(seq.wrapping_add(2), Ordering::Release);
    slot.in_use.store(false, Ordering::Release);
}

#[cfg(target_os = "macos")]
fn detach_mapping(base: usize, mapped: usize) {
    if ACTIVE_SLOT_HIGH_WATER.load(Ordering::Acquire) == 0 {
        return;
    }
    let map_end = base.saturating_add(mapped);
    let _guard = SLOT_REGISTRY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let high = ACTIVE_SLOT_HIGH_WATER
        .load(Ordering::Relaxed)
        .min(MAX_BARRIER_SLOTS);
    for idx in 0..high {
        let slot = &SLOTS[idx];
        if !slot.in_use.load(Ordering::Relaxed) || slot.detached.load(Ordering::Relaxed) {
            continue;
        }
        let count = slot.span_count.load(Ordering::Relaxed).min(MAX_PROTECTED_SPANS);
        let mut intersects = slot.rdram_base.load(Ordering::Relaxed) == base;
        if !intersects {
            for i in 0..count {
                let start = slot.span_starts[i].load(Ordering::Relaxed);
                let end = slot.span_ends[i].load(Ordering::Relaxed);
                if start < map_end && base < end {
                    intersects = true;
                    break;
                }
            }
        }
        if !intersects {
            continue;
        }
        // `PageAlignedRdram::drop` already restored `PROT_READ | PROT_WRITE`
        // over `[base, map_end)`; disarm and clear spans under the seqlock
        // before `munmap` so neither `handle_fault` nor a later `Barrier::drop`
        // can touch a recycled virtual address.
        slot.armed.store(false, Ordering::SeqCst);
        let seq = slot.seq.load(Ordering::Relaxed);
        debug_assert_eq!(seq & 1, 0, "live barrier slot must have an even epoch");
        slot.seq.store(seq.wrapping_add(1), Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::SeqCst);

        slot.detached.store(true, Ordering::Relaxed);
        slot.rdram_base.store(0, Ordering::Relaxed);
        slot.span_count.store(0, Ordering::Relaxed);
        for i in 0..MAX_PROTECTED_SPANS {
            slot.span_starts[i].store(0, Ordering::Relaxed);
            slot.span_ends[i].store(0, Ordering::Relaxed);
        }

        slot.seq.store(seq.wrapping_add(2), Ordering::Release);
    }
}

/// The previously installed handlers, so a fault we do not own is forwarded to
/// whatever would have received it -- ordinarily the Rust runtime's, which
/// prints a segfault diagnosis. Swallowing an unrelated SIGSEGV would turn a
/// crash with a message into a silent infinite loop.
#[cfg(target_os = "macos")]
static PREVIOUS_SEGV: AtomicUsize = AtomicUsize::new(0);
#[cfg(target_os = "macos")]
static PREVIOUS_BUS: AtomicUsize = AtomicUsize::new(0);

/// `siginfo_t` prefix, far enough to reach `si_addr`.
///
/// Darwin's layout is `si_signo, si_errno, si_code, si_pid, si_uid, si_status,
/// si_addr, ...` -- six `int`/`id` words then the faulting address
/// (`/usr/include/sys/signal.h`). Only `si_addr` is read.
#[cfg(target_os = "macos")]
#[repr(C)]
struct SigInfo {
    signo: i32,
    errno: i32,
    code: i32,
    pid: i32,
    uid: u32,
    status: i32,
    addr: *mut u8,
}

/// The write-fault handler.
///
/// ASYNC-SIGNAL-SAFE BY CONSTRUCTION. Reads atomics, writes atomics, calls
/// `mprotect`. No allocation, no `RefCell`, no lock, no formatting, no libc
/// beyond the one syscall. Do not add anything here that could allocate or
/// take a lock: it runs on the guest store path with the runtime's state
/// arbitrarily borrowed.
#[cfg(target_os = "macos")]
extern "C" fn fault_handler(signal: i32, info: *mut SigInfo, context: *mut u8) {
    let handled = handle_fault(info);
    if handled {
        return;
    }
    // Not ours. Restore whatever was installed before and let it run, so an
    // ordinary segfault still produces its ordinary diagnosis rather than
    // spinning here forever on a fault we will never clear.
    forward(signal, info, context);
}

/// Record and re-arm, or report that this fault is not any active barrier's.
///
/// Split out so the "is it ours" decision reads cleanly and the forwarding
/// path stays out of the fast path. Scans `SLOTS[0..high_water]` lock-free
/// using each slot's `seq` even/odd epoch, so concurrent executors keep
/// independent dirty sets and never clobber one another's spans.
#[cfg(target_os = "macos")]
fn handle_fault(info: *mut SigInfo) -> bool {
    if info.is_null() {
        return false;
    }
    // SAFETY: the kernel hands a valid `siginfo_t` with `SA_SIGINFO`, and only
    // the `si_addr` prefix is read.
    let addr = unsafe { (*info).addr } as usize;
    let page = page_size();
    let limit = ACTIVE_SLOT_HIGH_WATER
        .load(Ordering::Acquire)
        .min(MAX_BARRIER_SLOTS);

    for slot_idx in 0..limit {
        let slot = &SLOTS[slot_idx];
        let seq1 = slot.seq.load(Ordering::Acquire);
        if (seq1 & 1) != 0 {
            continue;
        }
        if !slot.armed.load(Ordering::Acquire) || slot.poisoned.load(Ordering::Relaxed) {
            continue;
        }
        // The fault is owned by the span containing it. A fault in a gap
        // between spans is not owned -- gaps are deliberately unprotected --
        // and is forwarded like any foreign fault.
        // bounded-n: at most MAX_PROTECTED_SPANS (16) disjoint spans.
        let span_count = slot.span_count.load(Ordering::Relaxed).min(MAX_PROTECTED_SPANS);
        let mut owned = false;
        for i in 0..span_count {
            let start = slot.span_starts[i].load(Ordering::Relaxed);
            let end = slot.span_ends[i].load(Ordering::Relaxed);
            if addr >= start && addr < end {
                owned = true;
                break;
            }
        }
        if !owned {
            continue;
        }
        let base = slot.rdram_base.load(Ordering::Relaxed);
        let page_base = addr & !(page - 1);
        // Validate that `slot` stayed in the same even epoch throughout the
        // metadata read so a peer tearing down and another thread reclaiming
        // `slot_idx` cannot produce a torn span match or mismatched `base`.
        std::sync::atomic::fence(Ordering::Acquire);
        if slot.seq.load(Ordering::Relaxed) != seq1 {
            continue;
        }
        if page_base < base {
            continue;
        }
        let index = ((page_base - base) / page) as u64;
        let encoded = index + 1;

        // Record the page. A linear scan over the used slots: the measured
        // distribution is 0.68 pages per boundary and 98.7% of boundaries are
        // at four or fewer, so this loop essentially never runs past a handful.
        let used = slot.dirty_len.load(Ordering::Acquire);
        if used < MAX_DIRTY_PAGES {
            let mut seen = false;
            for i in 0..used {
                if slot.dirty[i].load(Ordering::Acquire) == encoded {
                    seen = true;
                    break;
                }
            }
            if !seen {
                let mut cur = used;
                loop {
                    if cur >= MAX_DIRTY_PAGES {
                        break;
                    }
                    match slot.dirty_len.compare_exchange_weak(
                        cur,
                        cur + 1,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(pos) => {
                            slot.dirty[pos].store(encoded, Ordering::Release);
                            break;
                        }
                        Err(actual) => cur = actual,
                    }
                }
            }
        }

        // Re-arm this page writable so the faulting store can retire. This is
        // the whole mechanism: the page is now unprotected and further writes
        // to it cost nothing until the next boundary re-protects.
        // SAFETY: a page inside our own mapping.
        let ok = unsafe {
            timed_mprotect(
                &syscalls::FAULT,
                page_base as *mut u8,
                page,
                PROT_READ | PROT_WRITE,
            )
        } == 0;
        if !ok {
            // Cannot clear the fault. Latch and let the default handler run
            // rather than returning into an instruction that will fault again
            // forever.
            slot.poisoned.store(true, Ordering::Relaxed);
            POISONED.store(true, Ordering::Relaxed);
            return false;
        }
        return true;
    }

    false
}

/// Restore the pre-barrier handler for `signal` and re-raise into it.
///
/// Reinstalling rather than calling directly: the previous handler may be
/// `SIG_DFL`, which is not a callable address. Returning after reinstalling
/// re-executes the faulting instruction, which faults again and is then
/// delivered to the restored handler.
#[cfg(target_os = "macos")]
fn forward(signal: i32, _info: *mut SigInfo, _context: *mut u8) {
    let slot = match signal {
        SIGBUS => &PREVIOUS_BUS,
        _ => &PREVIOUS_SEGV,
    };
    let previous = slot.load(Ordering::Relaxed);
    let action = SigAction {
        handler: previous,
        mask: 0,
        flags: SA_SIGINFO | SA_ONSTACK,
    };
    // SAFETY: `sigaction` with a valid action and no old-action out-pointer.
    unsafe { sigaction(signal, &action, std::ptr::null_mut()) };
}

/// Install the fault handler exactly once for the process.
///
/// Returns whether the barrier can be used at all.
#[cfg(target_os = "macos")]
fn install_handler() -> bool {
    static INSTALLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *INSTALLED.get_or_init(|| {
        let action = SigAction {
            handler: fault_handler as *const () as usize,
            mask: 0,
            // SA_ONSTACK so a fault taken on a nearly-exhausted coroutine stack
            // still has somewhere to run. `corosensei` stacks are 8 MiB and the
            // handler uses a few words, but the flag costs nothing and its
            // absence is the failure mode with no diagnosis.
            flags: SA_SIGINFO | SA_ONSTACK,
        };
        for (signal, slot) in [(SIGSEGV, &PREVIOUS_SEGV), (SIGBUS, &PREVIOUS_BUS)] {
            let mut previous = SigAction {
                handler: 0,
                mask: 0,
                flags: 0,
            };
            // SAFETY: valid action and out-pointer.
            if unsafe { sigaction(signal, &action, &mut previous) } != 0 {
                return false;
            }
            slot.store(previous.handler, Ordering::Relaxed);
        }
        true
    })
}

/// No handler exists for this host, so no barrier is ever usable.
#[cfg(not(target_os = "macos"))]
fn install_handler() -> bool {
    false
}

/// Boundaries over which per-page fault counts are accumulated before a page
/// can be promoted to the hot set.
const HOT_WINDOW_BOUNDARIES: u32 = 64;

/// Faults in one window that promote a page to the hot set.
///
/// 6 of 64 boundaries is a ~9.4% fault rate -- above the ~6-7% break-even
/// where a 16 KiB `memcmp` costs less than SIGBUS plus two `mprotect` calls,
/// and safely above the two writes the existing re-protect test makes.
const HOT_FAULT_THRESHOLD: u16 = 6;

/// Largest number of pages kept writable as hot at once.
///
/// Caps the extra clean-boundary direct comparison at `MAX_HOT_PAGES` pages
/// (<= 128 KiB at a 16 KiB page).
const MAX_HOT_PAGES: usize = 8;

/// Boundaries between periodic re-arms of the hot set.
///
/// A promoted page stays writable until this many boundaries have passed, so
/// a transient boot/DMA burst that briefly looked hot goes back to zero-cost
/// `PROT_READ` rather than staying writable for the rest of the run.
const HOT_REARM_INTERVAL: u32 = 8192;

/// Which pages stay writable to stop the fault storm, and why.
///
/// A page inside a watched span that the guest writes in most boundaries -- a
/// hot `.data` page -- faults, gets re-protected, and faults again every
/// single boundary: one SIGBUS plus two `mprotect` syscalls per boundary for a
/// page that legitimately changes. Promotion keeps such a page WRITABLE so it
/// stops faulting. The soundness invariant this must never violate: the
/// promoted page is still reported by [`Barrier::take_dirty`] at EVERY
/// boundary, so the byte-compared set stays a superset of the writable set.
///
/// All of this state lives in the `Barrier`, behind a `RefCell` -- entirely
/// OUTSIDE the signal handler, which only ever records page indices and
/// re-arms the faulted page.
#[derive(Default)]
struct HotPageTracker {
    /// `(page_index, faults_this_window)` per distinct faulted page. Bounded
    /// by `MAX_DIRTY_PAGES` entries and cleared every `HOT_WINDOW_BOUNDARIES`
    /// boundaries.
    counts: Vec<(u64, u16)>,
    /// Promoted page indices, sorted and deduplicated, at most
    /// `MAX_HOT_PAGES` of them.
    hot_pages: Vec<u64>,
    /// Exact watched physical sub-ranges intersecting `hot_pages`, ascending
    /// and disjoint. Recomputed only when `hot_pages` changes (promotion or
    /// reset), so the steady-state boundary fast path never rescans unwatched
    /// bytes on mixed code/data pages or re-coalesces on every boundary.
    hot_watched_spans: Vec<(u32, u32)>,
    /// Boundaries elapsed in the current counting window.
    window_boundaries: u32,
    /// Boundaries since the last promotion reset or re-arm.
    boundaries_since_rearm: u32,
    /// Recycled scratch buffers for `Barrier::take_dirty_into` to avoid two
    /// heap allocations on every faulted boundary.
    scratch_pages: Vec<u64>,
    scratch_page_spans: Vec<(u32, u32)>,
}

impl HotPageTracker {
    /// One boundary elapsed: advance the counting window and the re-arm
    /// counter. The window's per-page counts reset every
    /// `HOT_WINDOW_BOUNDARIES` boundaries.
    fn note_boundary(&mut self) {
        self.window_boundaries += 1;
        if self.window_boundaries >= HOT_WINDOW_BOUNDARIES {
            self.window_boundaries = 0;
            self.counts.clear();
        }
        self.boundaries_since_rearm = self.boundaries_since_rearm.saturating_add(1);
    }

    /// Record that `index` faulted this boundary. Returns whether the page was
    /// promoted to the hot set by this fault.
    fn note_fault(&mut self, index: u64) -> bool {
        // bounded-n: `counts` holds at most MAX_DIRTY_PAGES (512) distinct
        // pages per window and is cleared every HOT_WINDOW_BOUNDARIES.
        let position = self
            .counts
            .iter()
            .position(|&(page_index, _)| page_index == index);
        let count = match position {
            Some(pos) => {
                let entry = &mut self.counts[pos];
                entry.1 = entry.1.saturating_add(1);
                entry.1
            }
            None => {
                self.counts.push((index, 1));
                1
            }
        };
        if count >= HOT_FAULT_THRESHOLD
            && !self.hot_pages.contains(&index)
            && self.hot_pages.len() < MAX_HOT_PAGES
        {
            self.hot_pages.push(index);
            self.hot_pages.sort_unstable();
            // The re-arm window starts from the promotion, not from whatever
            // the counter had accumulated before the set existed.
            self.boundaries_since_rearm = 0;
            return true;
        }
        false
    }

    /// Whether the hot set is due for its periodic re-arm.
    fn needs_rearm(&self) -> bool {
        !self.hot_pages.is_empty() && self.boundaries_since_rearm >= HOT_REARM_INTERVAL
    }

    /// Clear all promotion state: the fresh-arm, overflow, `force_disarm`, and
    /// re-arm paths all return the tracker to this exact shape.
    fn reset(&mut self) {
        self.counts.clear();
        self.hot_pages.clear();
        self.hot_watched_spans.clear();
        self.window_boundaries = 0;
        self.boundaries_since_rearm = 0;
    }

    /// Recompute `hot_watched_spans` as the exact intersection of promoted hot
    /// pages with the barrier's normalized watched ranges.
    fn rebuild_hot_watched_spans(&mut self, page: usize, watched: &[(u32, u32)]) {
        self.hot_watched_spans.clear();
        if self.hot_pages.is_empty() || watched.is_empty() {
            return;
        }
        let mut page_spans: Vec<(u32, u32)> = Vec::with_capacity(self.hot_pages.len());
        coalesce_page_indices(&self.hot_pages, page, &mut page_spans);
        intersect_sorted_spans(&page_spans, watched, &mut self.hot_watched_spans);
    }
}

/// Coalesce sorted, deduplicated page indices into ascending, disjoint physical
/// byte ranges `[lo, hi)`.
fn coalesce_page_indices(indices: &[u64], page: usize, out: &mut Vec<(u32, u32)>) {
    for &index in indices {
        let lo = (index as usize * page) as u32;
        let hi = lo + page as u32;
        match out.last_mut() {
            Some((_, end)) if *end == lo => *end = hi,
            _ => out.push((lo, hi)),
        }
    }
}

/// Intersect two ascending, disjoint span lists in linear time (`O(a + b)`),
/// appending ascending, disjoint intersections to `out`.
///
/// `out` may already hold an earlier capture's spans at any address, so
/// coalescing reaches only spans this call appended; ordering across captures
/// is `guard::normalize_in_place`'s job (#349).
fn intersect_sorted_spans(a: &[(u32, u32)], b: &[(u32, u32)], out: &mut Vec<(u32, u32)>) {
    let first_new = out.len();
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        let (a_lo, a_hi) = a[i];
        let (b_lo, b_hi) = b[j];
        let lo = a_lo.max(b_lo);
        let hi = a_hi.min(b_hi);
        if lo < hi {
            match out[first_new..].last_mut() {
                Some((_, end)) if *end >= lo => *end = (*end).max(hi),
                _ => out.push((lo, hi)),
            }
        }
        if a_hi < b_hi {
            i += 1;
        } else {
            j += 1;
        }
    }
}

/// Normalize watched physical byte ranges into ascending, disjoint spans.
fn normalize_watched_ranges(allocation_len: usize, watched: &[(u32, u32)]) -> Option<Vec<(u32, u32)>> {
    if watched.is_empty() {
        return None;
    }
    let mut ranges: Vec<(u32, u32)> = Vec::with_capacity(watched.len());
    for &(start, end) in watched {
        if (end as usize) > allocation_len || start >= end {
            return None;
        }
        ranges.push((start, end));
    }
    ranges.sort_unstable();
    let mut merged: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());
    for (lo, hi) in ranges {
        match merged.last_mut() {
            Some((_, end)) if *end >= lo => *end = (*end).max(hi),
            _ => merged.push((lo, hi)),
        }
    }
    Some(merged)
}

/// The barrier over one process RDRAM allocation.
///
/// Construction installs the handler and records the region; it does not
/// protect anything. [`Self::arm`] protects, [`Self::take_dirty`] reads back
/// and unprotects.
pub struct Barrier {
    #[cfg(all(windows, target_arch = "x86_64"))]
    watch: Option<std::cell::RefCell<write_watch::Watch>>,
    /// Index into `SLOTS` owned exclusively by this `Barrier` until drop.
    slot_index: Option<usize>,
    /// Page-aligned host-address bounds `[start, end)` of each protected span,
    /// ascending and disjoint.
    spans: Vec<(usize, usize)>,
    /// Exact watched physical byte ranges `[start, end)`, ascending and
    /// disjoint. Reported dirty and promoted hot pages are intersected with
    /// this set so unwatched bytes sharing a 16 KiB host page are never
    /// scanned by `matches_view` / `changed_ranges_from_view`.
    watched: std::sync::Arc<[(u32, u32)]>,
    /// Base of the allocation. Dirty page indices are relative to this, so a
    /// dirty page's physical byte range is `index * page_size()`.
    base: usize,
    /// Byte length of the bound allocation, used by `guard::bind` to detect
    /// rebinding on the same OS thread (e.g. shared-process test runs).
    allocation_len: usize,
    /// Whether the region ever got protected. `false` disables every operation
    /// and leaves the caller on the scan.
    usable: bool,
    /// Hot-page promotion state, entirely outside the signal handler.
    hot: std::cell::RefCell<HotPageTracker>,
}

impl Drop for Barrier {
    fn drop(&mut self) {
        if let Some(slot_index) = self.slot_index.take() {
            release_slot(slot_index, &self.spans);
        }
    }
}

/// Internal outcome of [`Barrier::take_dirty_into`].
enum DirtyOutcome {
    Unknown,
    AlreadyDisarmed,
    Captured,
}

/// What a boundary learned from the barrier.
pub enum Dirty {
    /// The barrier overflowed, was refused, or cannot answer. Scan.
    ///
    /// This is the only variant that invalidates a previously captured set:
    /// it means the barrier's picture is incomplete, so nothing derived from
    /// it can be trusted.
    Unknown,
    /// The barrier was already disarmed, so there is nothing new to report.
    ///
    /// NOT the same as `Unknown`. A set captured by the disarm that already
    /// happened remains valid -- the region has not been executing guest code
    /// since -- so the caller must keep it rather than fall back to a scan.
    /// Conflating the two made the second read within one boundary discard the
    /// first read's pages, which is how a real mutation got through.
    AlreadyDisarmed,
    /// Exactly these physical byte ranges may have changed; every byte outside
    /// them is provably identical to what it was when the barrier armed.
    Pages(Vec<(u32, u32)>),
}

/// Normalize watched ranges into sorted, coalesced, page-aligned spans.
///
/// Each range `[start, end)` is widened outward to page boundaries -- the
/// widening can only add EXTRA faults for writes just outside the watched
/// region, never miss one inside it. Spans that overlap or touch after
/// alignment coalesce; the result is ascending and disjoint.
///
/// Returns `None` when the barrier must refuse: an empty or reversed range, a
/// range past the allocation, or an aligned span past the allocation (only
/// possible if the allocation is not a whole number of pages, which
/// [`PageAlignedRdram`] rules out -- but refusing is cheaper than reasoning
/// about it). More than [`MAX_PROTECTED_SPANS`] disjoint spans coalesce to the
/// bounding span rather than failing.
fn normalize_watched_spans(
    page: usize,
    allocation_len: usize,
    watched: &[(u32, u32)],
) -> Option<Vec<(usize, usize)>> {
    if watched.is_empty() {
        return None;
    }
    let mut aligned: Vec<(usize, usize)> = Vec::with_capacity(watched.len());
    for &(start, end) in watched {
        let (start, end) = (start as usize, end as usize);
        if end > allocation_len || start >= end {
            return None;
        }
        let aligned_start = start & !(page - 1);
        let aligned_end = end.div_ceil(page) * page;
        if aligned_end > allocation_len {
            return None;
        }
        aligned.push((aligned_start, aligned_end));
    }
    aligned.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(aligned.len());
    for (lo, hi) in aligned {
        match merged.last_mut() {
            Some((_, end)) if *end >= lo => *end = (*end).max(hi),
            _ => merged.push((lo, hi)),
        }
    }
    if merged.len() > MAX_PROTECTED_SPANS {
        let lo = merged.first().map_or(0, |&(lo, _)| lo);
        let hi = merged.last().map_or(0, |&(_, hi)| hi);
        merged = vec![(lo, hi)];
    }
    Some(merged)
}

impl Barrier {
    /// Prepare a barrier over `[offset_start, offset_end)` of the allocation at
    /// `base`.
    ///
    /// The span is widened outward to page boundaries, because protection has
    /// page granularity. Widening is safe in the direction that matters: it can
    /// only cause EXTRA faults for writes just outside the watched region,
    /// never miss one inside it. Those extra faults are already priced into the
    /// measured 0.68 pages/boundary, which counted every observed guest write
    /// rather than only writes to watched bytes.
    ///
    /// `base` must be page-aligned and the allocation must cover
    /// `offset_end` -- both guaranteed by [`PageAlignedRdram`].
    pub fn new(base: *mut u8, allocation_len: usize, offset_start: u32, offset_end: u32) -> Self {
        Self::new_ranges(base, allocation_len, &[(offset_start, offset_end)])
    }

    /// Prepare a barrier over the exact watched ranges of the allocation at
    /// `base`.
    ///
    /// Each watched range is widened outward to page boundaries and protected
    /// on its own; the gap pages between disjoint watched ranges stay writable
    /// and never fault. Combined with adaptive hot-page promotion for mutable
    /// `.data` pages inside a watched bank, this addresses the repeated
    /// write-fault/reprotect storm measured on World Tour (126,127 faults per
    /// 600 VI fields).
    ///
    /// Ranges are sorted, coalesced where they overlap or touch after
    /// alignment, and capped at [`MAX_PROTECTED_SPANS`]: beyond that the spans
    /// coalesce to their bounding span, so a complex layout degrades to the
    /// pre-change behaviour instead of failing.
    ///
    /// `base` must be page-aligned and the allocation must cover every range --
    /// both guaranteed by [`PageAlignedRdram`].
    pub fn new_ranges(base: *mut u8, allocation_len: usize, watched: &[(u32, u32)]) -> Self {
        let unusable = Self {
            #[cfg(all(windows, target_arch = "x86_64"))]
            watch: None,
            slot_index: None,
            spans: Vec::new(),
            watched: std::sync::Arc::from([]),
            base: 0,
            allocation_len: 0,
            usable: false,
            hot: std::cell::RefCell::new(HotPageTracker::default()),
        };
        if !requested() {
            return unusable;
        }
        let page = page_size();
        if base.is_null() || base as usize % page != 0 {
            // A malloc'd allocation. Protecting it would protect whatever else
            // shares its edge pages, so refuse and stay on the scan.
            return unusable;
        }
        let Some(watched_ranges) = normalize_watched_ranges(allocation_len, watched) else {
            return unusable;
        };
        #[cfg(all(windows, target_arch = "x86_64"))]
        if active_barrier_mode() == BarrierMode::WriteWatch {
            let watch = write_watch::Watch::bind(base as usize, allocation_len);
            let usable = watch.is_some();
            return Self {
                watch: watch.map(std::cell::RefCell::new),
                slot_index: None,
                spans: Vec::new(),
                watched: watched_ranges.into(),
                base: base as usize,
                allocation_len,
                usable,
                hot: std::cell::RefCell::new(HotPageTracker::default()),
            };
        }
        let Some(offset_spans) = normalize_watched_spans(page, allocation_len, &watched_ranges)
        else {
            return unusable;
        };
        if !install_handler() || POISONED.load(Ordering::Relaxed) {
            return unusable;
        }
        let spans: Vec<(usize, usize)> = offset_spans
            .iter()
            .map(|&(lo, hi)| (base as usize + lo, base as usize + hi))
            .collect();
        let Some(slot_index) = claim_slot(base as usize, &spans) else {
            return unusable;
        };
        Self {
            #[cfg(all(windows, target_arch = "x86_64"))]
            watch: None,
            slot_index: Some(slot_index),
            spans,
            watched: watched_ranges.into(),
            base: base as usize,
            allocation_len,
            usable: true,
            hot: std::cell::RefCell::new(HotPageTracker::default()),
        }
    }

    #[inline]
    fn slot(&self) -> Option<&'static BarrierSlot> {
        self.slot_index.map(|idx| &SLOTS[idx])
    }

    #[inline]
    fn is_detached(&self) -> bool {
        self.slot()
            .is_some_and(|slot| slot.detached.load(Ordering::Acquire))
    }

    fn matches_binding(&self, base: *mut u8, allocation_len: usize, watched: &[(u32, u32)]) -> bool {
        !self.is_detached()
            && self.base == base as usize
            && self.allocation_len == allocation_len
            && self.watched.as_ref() == watched
    }

    pub fn usable(&self) -> bool {
        #[cfg(all(windows, target_arch = "x86_64"))]
        if self.watch.as_ref().is_some_and(|w| w.borrow().failed()) {
            return false;
        }
        if !self.usable || POISONED.load(Ordering::Relaxed) {
            return false;
        }
        if let Some(slot) = self.slot() {
            if slot.poisoned.load(Ordering::Relaxed) || slot.detached.load(Ordering::Acquire) {
                return false;
            }
        }
        true
    }

    fn poison_self(&self) {
        POISONED.store(true, Ordering::SeqCst);
        let Some(slot) = self.slot() else {
            return;
        };
        if !slot.detached.load(Ordering::Acquire) {
            for &(start, end) in &self.spans {
                // SAFETY: our own page-aligned mapping, still live.
                unsafe { mprotect(start as *mut u8, end - start, PROT_READ | PROT_WRITE) };
            }
        }
        slot.poisoned.store(true, Ordering::Release);
        slot.armed.store(false, Ordering::SeqCst);
    }

    fn disarm_if_armed(&self) {
        let Some(slot) = self.slot() else {
            return;
        };
        if slot.detached.load(Ordering::Acquire) || !slot.armed.load(Ordering::Acquire) {
            return;
        }
        self.hot.borrow_mut().reset();
        let mut ok = true;
        for &(start, end) in &self.spans {
            // SAFETY: our own page-aligned mapping, still live.
            let res = unsafe {
                timed_mprotect(
                    &syscalls::DISARM,
                    start as *mut u8,
                    end - start,
                    PROT_READ | PROT_WRITE,
                )
            };
            if res != 0 {
                ok = false;
            }
        }
        slot.armed.store(false, Ordering::SeqCst);
        let prev_used = slot.dirty_len.load(Ordering::Acquire).min(MAX_DIRTY_PAGES);
        for i in 0..prev_used {
            slot.dirty[i].store(0, Ordering::Relaxed);
        }
        slot.dirty_len.store(0, Ordering::Release);
        if !ok {
            POISONED.store(true, Ordering::Relaxed);
            slot.poisoned.store(true, Ordering::Relaxed);
        }
    }

    /// Write-protect the region and begin recording.
    ///
    /// Called after the guard has proved the region matches its baseline, so
    /// "no page faulted since arming" and "no byte differs from the baseline"
    /// are the same statement -- which is what lets the next boundary skip the
    /// scan entirely.
    ///
    /// Idempotent, and that idempotence now carries the common case: every
    /// [`Self::take_dirty`] that answered leaves the region armed and fully
    /// protected, so this has nothing to do and issues no syscall. What remains
    /// for it is the FIRST arm of a window that was genuinely torn down -- the
    /// initial arm after sealing, and the arm after an overflow, a
    /// `force_disarm` or a poison-free fallback. See [`Self::take_dirty`] for
    /// why staying protected across a boundary is sound.
    pub fn arm(&self) {
        if !self.usable() {
            self.disarm_if_armed();
            return;
        }
        #[cfg(all(windows, target_arch = "x86_64"))]
        if let Some(watch) = &self.watch {
            watch.borrow_mut().arm();
            return;
        }
        let Some(slot) = self.slot() else {
            return;
        };
        syscalls::arm_report();
        if slot.armed.load(Ordering::SeqCst) && slot.dirty_len.load(Ordering::Acquire) == 0 {
            // Already armed with an empty dirty set -- the state this call
            // would establish. The region is protected, so nothing has been
            // written unobserved since; re-issuing `mprotect(PROT_READ)` over
            // an already-`PROT_READ` span would be a 1.2us no-op.
            //
            // The `dirty_len == 0` half is load-bearing, not belt-and-braces.
            // Armed with a NONEMPTY set means faults were recorded that no
            // boundary has consumed, and arming must clear them: those pages
            // were absorbed into the baseline by the caller that just proved
            // the region clean, so carrying them into the next window would
            // re-report absorbed writes as changes.
            //
            // The hot set is deliberately left intact: its pages stay writable
            // and [`Self::take_dirty`] keeps reporting them, so a no-op arm
            // neither re-faults them nor drops them from the compared set.
            return;
        }
        // A genuine arm: the region was torn down (overflow, `force_disarm`,
        // poison-free fallback) or faults went unconsumed. Drop any hot-page
        // state -- the caller has just proved the region equals its baseline,
        // so every page goes back to `PROT_READ` and promotion restarts from
        // zero -- then protect each span.
        self.hot.borrow_mut().reset();
        let prev_used = slot.dirty_len.load(Ordering::Acquire).min(MAX_DIRTY_PAGES);
        for i in 0..prev_used {
            slot.dirty[i].store(0, Ordering::Relaxed);
        }
        slot.dirty_len.store(0, Ordering::Release);
        // Set `armed = true` before `mprotect(PROT_READ)` so any write that
        // observes the protected page also observes an armed slot.
        slot.armed.store(true, Ordering::SeqCst);
        let mut ok = true;
        for &(start, end) in &self.spans {
            // SAFETY: our own page-aligned mapping.
            let res = unsafe {
                timed_mprotect(&syscalls::ARM, start as *mut u8, end - start, PROT_READ)
            };
            if res != 0 {
                ok = false;
                break;
            }
        }
        if !ok {
            // Partial arm may have already protected earlier spans; restore
            // write permission over every span so nothing is left stranded.
            self.poison_self();
            return;
        }
        if POISONED.load(Ordering::Acquire) {
            self.disarm_if_armed();
        }
    }

    /// Stop recording, restore write permission, and report the dirty pages.
    ///
    /// The returned ranges are physical RDRAM byte offsets, ascending and
    /// disjoint, covering every page that took a fault since [`Self::arm`] PLUS
    /// every page promoted to the hot set -- a promoted page is writable and may
    /// have been written without faulting, so it is reported unconditionally.
    /// The reported set is therefore always a SUPERSET of the writable pages,
    /// which is the invariant the byte comparison rests on. [`Dirty::Unknown`]
    /// means the caller must scan.
    ///
    /// # The boundary never unprotects the span, and that is the optimisation
    ///
    /// A boundary used to unprotect the whole 1.44 MiB span here and re-protect
    /// it in the next [`Self::arm`]. Neither call is needed, because the span's
    /// protection state at the end of a boundary is the state it should have at
    /// the start of the next one:
    ///
    /// - 75% of boundaries take zero faults, so the span is already entirely
    ///   `PROT_READ` and there is nothing at all to do.
    /// - On the rest, the pages the handler unprotected are the ONLY writable
    ///   pages of the span, and re-protecting just those (0.2532 per boundary
    ///   on average) restores the armed state without touching the other 87.
    ///
    /// Either way `armed` stays true and the recording window continues rather
    /// than being torn down and rebuilt.
    ///
    /// This is sound because it makes the barrier STRICTLY MORE protected than
    /// the disarming version, never less. The invariant `arm` establishes --
    /// every byte of the region is write-protected and the recorded dirty set
    /// describes every write since the baseline was proven -- holds continuously
    /// rather than being torn down and rebuilt. A host write landing in the
    /// window that used to be unprotected now faults and is RECORDED, where
    /// before it was silently permitted and the boundary relied on the caller
    /// having invalidated. Recording strictly more is the safe direction: the
    /// dirty set is already a superset of the changed-byte set by construction.
    ///
    /// ## Why this does not reintroduce the stale-window bug
    ///
    /// The bug documented at [`guard::dirty_spans`] is a caller reading a set
    /// that describes an OLDER window than its own question. The defence is that
    /// the set is consuming and the window continues: a boundary that reads it
    /// takes it, and the next read reports the pages written after that read
    /// plus any promoted hot pages -- never a set that predates it, from which
    /// every page outside would be treated as proven-unchanged.
    ///
    /// That defence is untouched here, because this changes only whether two
    /// syscalls are issued, never what the dirty set says or when it is
    /// consumed. `guard::dirty_spans` still calls `disarm_and_capture` and still
    /// `take`s `PENDING` in the same operation. Concretely, the two properties
    /// the defence needs both survive:
    ///
    /// - The set still describes the window ENDING NOW. Staying armed does not
    ///   carry pages forward, because the set is CLEARED as the window is
    ///   closed -- either it was already empty, or the selective re-protect
    ///   clears it after re-protecting exactly the pages it names. The window
    ///   that continues therefore starts from empty, so there is no older
    ///   window whose pages could leak into a later answer.
    /// - The window CONTINUES past the read. An ordinary capture leaves the
    ///   region armed and recording, so the next read reports the pages
    ///   written since this one (plus every promoted hot page), whether or not
    ///   anyone calls `arm` in between. That is sound only because the reader
    ///   absorbs the reported pages into its baseline or calls
    ///   `guard::invalidate`, which takes the barrier down so the next read is
    ///   `None`; a reader that does neither would leave older differences
    ///   outside every later set. An overflow also takes the barrier down, and
    ///   a missed `arm` then costs a scan per boundary until the next `arm`. A
    ///   failed re-protect poisons the barrier, and every later boundary scans.
    ///
    /// The asymmetry the design rests on is preserved exactly: no caller is
    /// trusted to disarm, because `dirty_spans` still reads and closes in one
    /// operation. What changes is that "closing" a window with nothing in it no
    /// longer requires making the region writable in order to make it read-only
    /// again a moment later.
    pub fn take_dirty(&self) -> Dirty {
        let mut out = Vec::new();
        match self.take_dirty_into(&mut out) {
            DirtyOutcome::Unknown => Dirty::Unknown,
            DirtyOutcome::AlreadyDisarmed => Dirty::AlreadyDisarmed,
            DirtyOutcome::Captured => Dirty::Pages(out),
        }
    }

    /// Append this boundary's dirty watched sub-ranges into `out`, avoiding a
    /// fresh heap allocation when the caller reuses a buffer.
    fn take_dirty_into(&self, out: &mut Vec<(u32, u32)>) -> DirtyOutcome {
        if !self.usable() {
            self.disarm_if_armed();
            return DirtyOutcome::Unknown;
        }
        #[cfg(all(windows, target_arch = "x86_64"))]
        if let Some(watch) = &self.watch {
            return watch.borrow_mut().capture(&self.watched, out);
        }
        let Some(slot) = self.slot() else {
            return DirtyOutcome::Unknown;
        };
        if !slot.armed.load(Ordering::SeqCst) {
            // Already disarmed. Distinct from `Unknown`: there is nothing NEW
            // to report, but the set captured by the disarm that already
            // happened is still valid and must not be discarded. Collapsing
            // this into `Unknown` is what made the second read of a boundary
            // wipe the first read's pages.
            return DirtyOutcome::AlreadyDisarmed;
        }
        let used = slot.dirty_len.load(Ordering::Acquire);
        let mut hot = self.hot.borrow_mut();
        if used >= MAX_DIRTY_PAGES {
            // Overflowed: the barrier does not know which pages are writable,
            // so it cannot re-protect selectively. Drop the hot set, restore
            // write permission over every span before clearing `armed`, and
            // hand the caller the scan.
            hot.reset();
            drop(hot);
            let mut ok = true;
            for &(start, end) in &self.spans {
                // SAFETY: our own page-aligned mapping.
                let res = unsafe {
                    timed_mprotect(
                        &syscalls::DISARM,
                        start as *mut u8,
                        end - start,
                        PROT_READ | PROT_WRITE,
                    )
                };
                if res != 0 {
                    ok = false;
                }
            }
            slot.armed.store(false, Ordering::SeqCst);
            for i in 0..MAX_DIRTY_PAGES {
                slot.dirty[i].store(0, Ordering::Relaxed);
            }
            slot.dirty_len.store(0, Ordering::Release);
            if !ok {
                POISONED.store(true, Ordering::Relaxed);
                slot.poisoned.store(true, Ordering::Relaxed);
            }
            return DirtyOutcome::Unknown;
        }
        hot.note_boundary();
        if used == 0 && hot.hot_pages.is_empty() {
            // Nothing faulted and nothing is hot. The region is already exactly
            // as `arm` would leave it, so leave it -- armed, protected, and
            // recording. Read AFTER the `armed` check and BEFORE clearing
            // anything, so the ordinary path below is reached with the count
            // unchanged.
            //
            // Returning an empty page list rather than `AlreadyDisarmed` is
            // what makes this an optimisation rather than a behaviour change:
            // the caller learns "no page changed", which is what the disarming
            // version told it too.
            //
            // The fast path requires the hot set to be EMPTY as well: a promoted
            // page is writable and may have been written without faulting, so a
            // boundary with zero faults can still have changes to report.
            return DirtyOutcome::Captured;
        }
        let page = page_size();

        // Common steady-state fast path when hot pages are active and no
        // non-hot page faulted: emit the pre-clipped watched sub-ranges
        // directly without re-coalescing, sorting, or scanning unwatched bytes
        // on mixed code/data pages.
        if used == 0 {
            out.extend_from_slice(&hot.hot_watched_spans);
            if hot.needs_rearm() {
                for &index in &hot.hot_pages {
                    let page_base = self.base + index as usize * page;
                    // SAFETY: a page inside our own mapping.
                    let ok = unsafe {
                        timed_mprotect(&syscalls::REPROTECT, page_base as *mut u8, page, PROT_READ)
                    } == 0;
                    if !ok {
                        hot.reset();
                        drop(hot);
                        self.poison_self();
                        return DirtyOutcome::Unknown;
                    }
                }
                hot.reset();
            }
            if POISONED.load(Ordering::Acquire) {
                hot.reset();
                drop(hot);
                self.disarm_if_armed();
                return DirtyOutcome::Unknown;
            }
            return DirtyOutcome::Captured;
        }

        let mut pages = std::mem::take(&mut hot.scratch_pages);
        pages.clear();
        pages.reserve(used);
        for i in 0..used {
            let encoded = slot.dirty[i].load(Ordering::Acquire);
            if encoded == 0 {
                // A concurrent fault reserved `dirty_len` slot `i` but has not
                // finished storing its page index yet; disarm and full-scan.
                hot.scratch_pages = pages;
                hot.reset();
                drop(hot);
                self.disarm_if_armed();
                return DirtyOutcome::Unknown;
            }
            pages.push(encoded - 1);
        }
        pages.sort_unstable();
        pages.dedup();

        // Count each faulted page against the promotion window and promote the
        // ones that fault in most boundaries. A promoted page is left WRITABLE
        // so it stops faulting; it is reported at every boundary regardless, so
        // the compared set never shrinks below the writable set.
        let mut promoted_any = false;
        for &index in &pages {
            if hot.note_fault(index) {
                guard::stats::note_hot_promotion();
                promoted_any = true;
            }
        }
        if promoted_any {
            hot.rebuild_hot_watched_spans(page, &self.watched);
        }

        // Re-protect ONLY the pages that faulted and are NOT hot, and stay
        // armed.
        //
        // # Why the whole-span pair is not needed here either
        //
        // The faulted pages are, by construction, the ONLY pages of the span
        // that are writable besides the promoted hot set: `arm` protected all
        // of them and the handler unprotects exactly one page per fault. So the
        // whole-span unprotect this used to do, followed by the whole-span
        // re-protect in the next `arm`, differed from "re-protect the non-hot
        // faulted pages" only in the window between them -- and that window is
        // precisely where the clean boundary already stopped unprotecting, for
        // the reasons given above.
        //
        // The same soundness argument applies unchanged, and applies MORE
        // strongly: staying protected can only cause a write to be recorded
        // that would previously have been permitted silently. The dirty set is
        // a superset of the changed-byte set by construction, and this can only
        // enlarge the superset, never puncture it.
        //
        // Clearing the dirty set here rather than in `arm` is what lets the
        // window continue: the caller is about to absorb these pages into the
        // baseline, and the window that continues starts from clean.
        //
        // If any re-protect fails the barrier's picture of which pages are
        // writable is no longer complete, which is exactly what `poison` means.
        // Poisoning restores write permission over every span, so the failure
        // is a fallback to the scan rather than a stuck page.
        for &index in &pages {
            if hot.hot_pages.contains(&index) {
                // Promoted: it stays writable, and `take_dirty` reports it at
                // every boundary, so leaving it writable cannot lose a write.
                continue;
            }
            let page_base = self.base + index as usize * page;
            // SAFETY: a page inside our own mapping, from an index the handler
            // derived from this same allocation.
            let ok = unsafe {
                timed_mprotect(&syscalls::REPROTECT, page_base as *mut u8, page, PROT_READ)
            } == 0;
            if !ok {
                hot.scratch_pages = pages;
                hot.reset();
                drop(hot);
                self.poison_self();
                return DirtyOutcome::Unknown;
            }
        }
        for i in 0..used {
            slot.dirty[i].store(0, Ordering::Relaxed);
        }
        if slot
            .dirty_len
            .compare_exchange(used, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            // A concurrent fault landed while we were consuming this window;
            // disarm and fall back to a full scan rather than dropping it.
            hot.scratch_pages = pages;
            hot.reset();
            drop(hot);
            self.disarm_if_armed();
            return DirtyOutcome::Unknown;
        }

        // The reported set is the union of the faulted pages and the hot pages,
        // intersected with the exact watched sub-ranges. EVERY hot page is in
        // it: a hot page is writable, so it may have been written this window
        // without faulting, and the byte comparison must still see every
        // watched byte on every writable page.
        if !hot.hot_pages.is_empty() {
            pages.extend_from_slice(&hot.hot_pages);
            pages.sort_unstable();
            pages.dedup();
        }

        // Periodic re-arm: after HOT_REARM_INTERVAL boundaries a transient
        // burst that briefly looked hot goes back to `PROT_READ`. The pages
        // re-protected here are ALREADY in `pages` for the boundary that is
        // closing, because they were writable during the window that just ended.
        if hot.needs_rearm() {
            for &index in &hot.hot_pages {
                let page_base = self.base + index as usize * page;
                // SAFETY: a page inside our own mapping.
                let ok = unsafe {
                    timed_mprotect(&syscalls::REPROTECT, page_base as *mut u8, page, PROT_READ)
                } == 0;
                if !ok {
                    hot.scratch_pages = pages;
                    hot.reset();
                    drop(hot);
                    self.poison_self();
                    return DirtyOutcome::Unknown;
                }
            }
            hot.reset();
        }

        if POISONED.load(Ordering::Acquire) {
            hot.scratch_pages = pages;
            hot.reset();
            drop(hot);
            self.disarm_if_armed();
            return DirtyOutcome::Unknown;
        }

        let mut page_spans = std::mem::take(&mut hot.scratch_page_spans);
        page_spans.clear();
        coalesce_page_indices(&pages, page, &mut page_spans);
        intersect_sorted_spans(&page_spans, &self.watched, out);
        hot.scratch_pages = pages;
        hot.scratch_page_spans = page_spans;
        DirtyOutcome::Captured
    }

    /// Unprotect unconditionally and stop recording, discarding the dirty set.
    ///
    /// Distinct from [`Self::take_dirty`], which since the clean-boundary skip
    /// may leave the region protected: this one always makes the region
    /// ordinary writable memory. That is what a path which is about to write
    /// the region from the host -- or to drop the mapping -- actually needs,
    /// and it is not something a "did anything fault" answer can provide.
    ///
    /// Discarding the dirty set is safe in the only direction that matters: the
    /// caller is asserting it will scan, and a discarded set means the next
    /// boundary finds `None` and does exactly that.
    pub fn force_disarm(&self) {
        #[cfg(all(windows, target_arch = "x86_64"))]
        if let Some(watch) = &self.watch {
            if self.usable() {
                watch.borrow_mut().disarm();
            }
            return;
        }
        let Some(slot) = self.slot() else {
            return;
        };
        if slot.detached.load(Ordering::Acquire) {
            return;
        }
        // Drop the hot set before the region becomes ordinary memory: a promoted
        // page is writable, and after this call every page is, so the promotion
        // state no longer describes anything.
        self.hot.borrow_mut().reset();
        let mut ok = true;
        for &(start, end) in &self.spans {
            // SAFETY: our own page-aligned mapping.
            let res = unsafe {
                timed_mprotect(
                    &syscalls::DISARM,
                    start as *mut u8,
                    end - start,
                    PROT_READ | PROT_WRITE,
                )
            };
            if res != 0 {
                ok = false;
            }
        }
        slot.armed.store(false, Ordering::SeqCst);
        let prev_used = slot.dirty_len.load(Ordering::Acquire).min(MAX_DIRTY_PAGES);
        for i in 0..prev_used {
            slot.dirty[i].store(0, Ordering::Relaxed);
        }
        slot.dirty_len.store(0, Ordering::Release);
        if !ok {
            POISONED.store(true, Ordering::Relaxed);
            slot.poisoned.store(true, Ordering::Relaxed);
        }
    }
}

/// Force the barrier off for the rest of the process.
///
/// The escape hatch for a path that finds itself unable to reason about the
/// protection state. Latching rather than toggling: a barrier that has been
/// wrong once has no claim on the next boundary either.
///
/// Restores write permission over every live non-detached barrier slot on the
/// way out. A poisoned barrier answers nothing and every boundary scans, but
/// the regions must still be WRITABLE for the process to keep running -- and
/// since the clean-boundary skip leaves them protected across boundaries,
/// "poisoned" and "unprotected" no longer coincide by accident. Clearing the
/// flags without clearing the protection would leave every subsequent guest
/// store faulting into a handler that has just declared it will not handle
/// anything.
///
/// Best-effort by construction: if the `mprotect` fails there is nothing left
/// to escalate to, and the flags are already latched.
pub fn poison() {
    POISONED.store(true, Ordering::SeqCst);
    guard::force_disarm();
    let _guard = SLOT_REGISTRY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let high = ACTIVE_SLOT_HIGH_WATER
        .load(Ordering::Relaxed)
        .min(MAX_BARRIER_SLOTS);
    for idx in 0..high {
        let slot = &SLOTS[idx];
        if !slot.in_use.load(Ordering::Relaxed) || slot.detached.load(Ordering::Relaxed) {
            continue;
        }
        // bounded-n: at most MAX_PROTECTED_SPANS (16) disjoint spans.
        let span_count = slot.span_count.load(Ordering::Relaxed).min(MAX_PROTECTED_SPANS);
        for i in 0..span_count {
            let start = slot.span_starts[i].load(Ordering::Relaxed);
            let end = slot.span_ends[i].load(Ordering::Relaxed);
            if start != 0 && end > start {
                // SAFETY: live non-detached mapping held under `SLOT_REGISTRY_LOCK`.
                unsafe { mprotect(start as *mut u8, end - start, PROT_READ | PROT_WRITE) };
            }
        }
        slot.poisoned.store(true, Ordering::Relaxed);
        slot.armed.store(false, Ordering::SeqCst);
    }
}

/// The current thread's barrier, and the guard's view of it.
///
/// Each executor thread owns its own thread-local [`Barrier`] backed by an
/// independent slot in the process-wide signal-handler table (`SLOTS`), so
/// parallel executors or test threads keep disjoint spans and dirty sets while
/// sharing one installed signal handler. This module is the seam the mutation
/// guard talks to; it owns the arm/disarm lifecycle so no call site has to
/// reason about protection state.
///
/// # The lifecycle invariant
///
/// The barrier may be armed only while the watched region is known to equal the
/// baseline, because "no page faulted since arming" is only useful if it means
/// "no byte differs from the baseline". The guard establishes exactly that fact
/// at every boundary it passes, so arming immediately after a passed boundary
/// is sound and arming anywhere else is not.
///
/// Everything that could write RDRAM or the baseline outside that window
/// disarms first. Disarming is unconditionally safe -- it can only cost a scan.
/// Arming is the operation with a precondition, and it has exactly one caller.
pub mod guard {
    use super::{page_size, requested, Barrier, DirtyOutcome};
    use std::cell::RefCell;

    thread_local! {
        /// This thread's armed barrier, if any. Thread-local because the
        /// executor and everything that touches RDRAM is; each `Barrier` owns
        /// an independent slot in the process-global `SLOTS` table so the
        /// signal handler can dispatch faults lock-free without reading TLS.
        static BARRIER: RefCell<Option<Barrier>> = const { RefCell::new(None) };
        /// The dirty set the last disarm produced, waiting to be consumed by
        /// the boundary that disarmed.
        static PENDING: RefCell<Option<Vec<(u32, u32)>>> = const { RefCell::new(None) };
        /// Recycled span buffer capacity reused across boundaries to avoid
        /// per-boundary heap allocations on the hot path.
        static RECYCLED_SPANS: RefCell<Vec<(u32, u32)>> = const { RefCell::new(Vec::new()) };
    }

    fn take_recycled_spans() -> Vec<(u32, u32)> {
        RECYCLED_SPANS.with(|buf| {
            let mut v = std::mem::take(&mut *buf.borrow_mut());
            v.clear();
            v
        })
    }

    fn recycle_spans(mut spans: Vec<(u32, u32)>) {
        if spans.capacity() > 0 && spans.capacity() <= 1024 {
            spans.clear();
            RECYCLED_SPANS.with(|buf| {
                let mut slot = buf.borrow_mut();
                if spans.capacity() > slot.capacity() {
                    *slot = spans;
                }
            });
        }
    }

    /// Keep the validated, immutable layout alive with the barrier. A raw
    /// slice address alone could be reused after replacing a program.
    pub(crate) fn bind_shared(
        base: *mut u8,
        allocation_len: usize,
        watched: &std::sync::Arc<[(u32, u32)]>,
    ) {
        if !requested() {
            return;
        }
        let unchanged = BARRIER.with(|slot| {
            slot.borrow().as_ref().is_some_and(|existing| {
                !existing.is_detached()
                    && existing.base == base as usize
                    && existing.allocation_len == allocation_len
                    && std::sync::Arc::ptr_eq(&existing.watched, watched)
            })
        });
        if unchanged {
            return;
        }
        bind(base, allocation_len, watched);
        // bind can normalize or reject a layout. Only share its exact result.
        BARRIER.with(|slot| {
            if let Some(existing) = slot.borrow_mut().as_mut() {
                if !watched.is_empty() && existing.matches_binding(base, allocation_len, watched) {
                    existing.watched = watched.clone();
                }
            }
        });
    }

    #[test]
    fn shared_binding_rechecks_layout_allocation_and_length() {
        use std::sync::Arc;
        if !requested() {
            return;
        }
        let page = page_size();
        let a = super::PageAlignedRdram::new(4 * page).expect("mmap");
        let b = super::PageAlignedRdram::new(4 * page).expect("mmap");
        let first: Arc<[(u32, u32)]> = Arc::from([(4, 16)]);
        let second: Arc<[(u32, u32)]> = Arc::from([(8, 20)]);
        bind_shared(a.as_ptr(), a.len(), &first);
        assert!(active(), "requested native binding is unavailable");
        for (base, len, watched) in [
            (a.as_ptr(), a.len(), &first),
            (a.as_ptr(), a.len(), &second),
            (a.as_ptr(), 2 * page, &second),
            (b.as_ptr(), 2 * page, &second),
        ] {
            bind_shared(base, len, watched);
            BARRIER.with(|slot| {
                let slot = slot.borrow();
                let barrier = slot.as_ref().unwrap();
                assert!(barrier.matches_binding(base, len, watched));
                assert!(Arc::ptr_eq(&barrier.watched, watched));
            });
        }
        let nested: Arc<[(u32, u32)]> = Arc::from([(12, 16), (8, 20)]);
        bind_shared(b.as_ptr(), 2 * page, &nested);
        BARRIER.with(|slot| {
            let slot = slot.borrow();
            let barrier = slot.as_ref().unwrap();
            assert!(barrier.matches_binding(b.as_ptr(), 2 * page, &second));
            assert!(!Arc::ptr_eq(&barrier.watched, &nested));
        });
        eprintln!("checked active barrier across layout, length and allocation changes");
        teardown();
    }

    /// Bind the barrier to the installed RDRAM and the watched region.
    ///
    /// Idempotent and cheap to call when `(base, allocation_len, watched)`
    /// matches the existing binding; if a different RDRAM allocation or
    /// watched layout is installed on the same OS thread (e.g. a shared-process
    /// test binary running multiple programs), the previous barrier is cleanly
    /// disarmed and replaced so `watched` sub-range intersection never clips to
    /// a stale program's ranges.
    pub fn bind(base: *mut u8, allocation_len: usize, watched: &[(u32, u32)]) {
        if !requested() {
            return;
        }
        BARRIER.with(|slot| {
            let mut slot = slot.borrow_mut();
            // Zero-allocation fast path: callers already pass sorted, disjoint
            // watched ranges, so a direct slice check handles 100% of steady-state
            // boundaries without allocating a normalization buffer.
            if let Some(existing) = slot.as_ref() {
                if !watched.is_empty() && existing.matches_binding(base, allocation_len, watched) {
                    return;
                }
            }
            let normalized = if watched.is_empty() {
                None
            } else {
                super::normalize_watched_ranges(allocation_len, watched)
            };
            if let Some(existing) = slot.as_ref() {
                if let Some(ref norm) = normalized {
                    if existing.matches_binding(base, allocation_len, norm) {
                        return;
                    }
                }
                existing.force_disarm();
                PENDING.with(|pending| *pending.borrow_mut() = None);
            }
            // Fail closed on empty or invalid watched ranges: clear the slot so
            // a subsequent `arm` cannot re-arm a stale program's barrier.
            let Some(normalized) = normalized else {
                *slot = None;
                return;
            };
            // Protect each watched range on its own page-aligned bounds. The
            // gap pages between disjoint watched ranges stay writable and never
            // fault -- covering them only added spurious faults (the World Tour
            // storm this replaced), which cost a re-arm and never a missed
            // write either way.
            // Release the previous barrier's slot / exclusive watch before
            // claiming the replacement so rebinding the same allocation never
            // collides with its own outgoing slot or grows the slot high-water.
            drop(slot.take());
            *slot = Some(Barrier::new_ranges(base, allocation_len, &normalized));
        });
    }

    /// Whether the barrier can answer for this boundary.
    pub fn active() -> bool {
        BARRIER.with(|slot| {
            slot.borrow()
                .as_ref()
                .is_some_and(|barrier| barrier.usable())
        })
    }

    /// Stop recording (or selectively re-protect) and keep the dirty set for
    /// [`dirty_spans`] / [`with_dirty_spans`].
    ///
    /// Called at the top of every boundary and before every host write. Safe
    /// to call when not armed.
    pub fn disarm_and_capture() {
        BARRIER.with(|slot| {
            let slot = slot.borrow();
            let Some(barrier) = slot.as_ref() else { return };
            PENDING.with(|pending| {
                let mut pending = pending.borrow_mut();
                let had_pending = pending.is_some();
                let mut buf = pending.take().unwrap_or_else(take_recycled_spans);
                let prev_len = buf.len();
                match barrier.take_dirty_into(&mut buf) {
                    DirtyOutcome::Captured => {
                        // Union with anything not yet consumed: two disarms
                        // before a boundary reads the set must not lose the
                        // first one's pages.
                        *pending = Some(buf);
                    }
                    // Nothing new; keep whatever an earlier disarm captured.
                    DirtyOutcome::AlreadyDisarmed => {
                        buf.truncate(prev_len);
                        if had_pending {
                            *pending = Some(buf);
                        } else {
                            recycle_spans(buf);
                        }
                    }
                    // Unknown poisons the pending set: the boundary must scan.
                    DirtyOutcome::Unknown => {
                        recycle_spans(buf);
                        *pending = None;
                    }
                }
            });
        });
    }

    /// Take the barrier fully down: unprotect the region and stop recording.
    ///
    /// For teardown and for any host path that needs the region to be ORDINARY
    /// WRITABLE MEMORY rather than merely "observed". [`disarm_and_capture`]
    /// cannot serve that need since the clean-boundary skip, because a boundary
    /// with no faults deliberately leaves the region protected.
    ///
    /// The distinction matters exactly once and it matters absolutely: process
    /// exit writes RDRAM from several paths and then DROPS the mapping. A page
    /// left `PROT_READ` would fault somewhere in that sequence with the handler
    /// already naming memory the allocator is about to reclaim.
    ///
    /// Writes after this are never recorded, so any pending set -- even the
    /// empty one a clean arm leaves -- is dropped: the next read must be `None`,
    /// not "unchanged" (#349).
    pub fn force_disarm() {
        BARRIER.with(|slot| {
            let slot = slot.borrow();
            if let Some(barrier) = slot.as_ref() {
                barrier.force_disarm();
            }
        });
        PENDING.with(|pending| *pending.borrow_mut() = None);
    }

    /// Throw away any recorded dirty set and take the barrier down, forcing
    /// the next boundary to scan; the next `arm_after_proven_clean` re-arms it
    /// only if the barrier is still usable (a poisoned one stays down).
    ///
    /// The correct response to anything that makes the barrier's picture
    /// incomplete -- a host path that wrote RDRAM while disarmed, a baseline
    /// change, a reseal. Dropping the set alone is not enough: an ordinary
    /// capture leaves the barrier armed and recording, so the next read would
    /// report only later writes instead of `None` (#349).
    pub fn invalidate() {
        force_disarm();
    }

    /// Take this thread's barrier completely down for session or process
    /// teardown: unprotect every span, release its signal-handler slot
    /// (retaining any latched global `POISONED` flag without disturbing peer
    /// executors' slots), drop the `Barrier`, and clear all thread-local
    /// dirty-span state.
    pub fn teardown() {
        BARRIER.with(|slot| {
            if let Some(barrier) = slot.borrow_mut().take() {
                barrier.force_disarm();
                drop(barrier);
            }
        });
        PENDING.with(|pending| *pending.borrow_mut() = None);
        RECYCLED_SPANS.with(|buf| *buf.borrow_mut() = Vec::new());
    }

    #[cfg(all(test, windows, target_arch = "x86_64"))]
    pub(crate) fn state_snapshot_for_test() -> (bool, usize, usize, usize) {
        // Windows has no signal counters. Keep the captured pages pending
        // for the actual comparison, just like a host-write boundary.
        disarm_and_capture();
        let dirty = PENDING.with(|p| p.borrow().as_ref().map(Vec::len));
        BARRIER.with(|slot| match slot.borrow().as_ref() {
            Some(b) => (dirty.is_some(), b.base, b.watched.len(), dirty.unwrap_or(0)),
            None => (false, 0, 0, 0),
        })
    }

    #[cfg(all(test, not(all(windows, target_arch = "x86_64"))))]
    pub(crate) fn state_snapshot_for_test() -> (bool, usize, usize, usize) {
        use std::sync::atomic::Ordering;
        BARRIER.with(|slot| match slot.borrow().as_ref().and_then(Barrier::slot) {
            Some(state) => (
                state.armed.load(Ordering::Acquire),
                state.rdram_base.load(Ordering::Relaxed),
                state.span_count.load(Ordering::Acquire),
                state.dirty_len.load(Ordering::Relaxed),
            ),
            None => (false, 0, 0, 0),
        })
    }

    /// The dirty spans as of NOW, or `None` meaning "scan everything".
    ///
    /// # This closes the recording window itself, and that is not optional
    ///
    /// The faults live in the handler's array until a `take_dirty` moves them
    /// here. An earlier version left that to the boundary's entry point and
    /// let this be a pure read of what had already been captured -- and that
    /// silently broke the guard.
    ///
    /// `reconcile_matched_before_dispatch` (`live_program.rs:2159`, `:2194`)
    /// and `flush_host_abi_transaction` (`execution.rs:714`) reach the
    /// comparison WITHOUT passing through
    /// `invalidate_pending_physical_writes_inner`, so nothing had captured for
    /// them. They read an empty leftover set and concluded "no page was
    /// written, therefore nothing changed" while the handler was holding the
    /// pages that said otherwise. On WM2000's deep route that surfaced as
    ///
    /// ```text
    /// unjournaled executable mutation changed physical RDRAM
    /// [0x00086090, 0x00086094) before canonical static dispatch
    /// ```
    ///
    /// -- a real mutation the full scan catches and the barrier missed. It is
    /// exactly the failure the barrier must never have.
    ///
    /// Capturing here instead makes the invariant structural rather than a
    /// convention every call site has to remember: THE DIRTY SET IS READ AND
    /// CLOSED IN ONE OPERATION, so a caller cannot obtain a set that predates
    /// its own question. New comparison sites inherit it for free.
    ///
    /// CONSUMING per window: because `take_dirty_into` stays armed via
    /// selective per-page re-protection, a second call within the same boundary
    /// opens a fresh empty window rather than replaying the first call's pages.
    /// Debug cross-checks that verify a reused changed-range list must
    /// therefore compare against a barrier-free full scan, never by calling
    /// `dirty_spans` / `with_dirty_spans` a second time.
    pub fn dirty_spans() -> Option<Vec<(u32, u32)>> {
        if !active() {
            return None;
        }
        disarm_and_capture();
        // CONSUMING. The set describes one window: the interval between the
        // `arm` that opened it and the disarm just performed. Once a boundary
        // reads it, the next read reports only pages written after this one,
        // plus any promoted hot pages.
        //
        // Taking the set is what stops a later read from seeing one that
        // describes an OLDER window and treating every page outside it as
        // proven-unchanged, which is exactly how a real mutation got through
        // on WM2000's deep route.
        //
        // A second ask within one boundary does NOT get `None`: the barrier
        // stayed armed, so it gets only what was written since the first read
        // plus any promoted hot pages. A second consumer in the same boundary must
        // therefore full-scan (see the CONSUMING note above), never ask again.
        //
        // Normalized like `with_dirty_spans`: the pending union can hold
        // several captures in any address order, and `clip` assumes ascending
        // input (#349).
        PENDING.with(|pending| pending.borrow_mut().take()).map(normalize)
    }

    /// Borrow the consumed, normalized dirty spans for this boundary without
    /// per-boundary heap allocation, passing `None` when the caller must run a
    /// full scan.
    ///
    /// Preserves the exact consuming semantics of [`dirty_spans`]: `PENDING` is
    /// taken before `f` executes, and its buffer capacity is recycled after `f`
    /// returns.
    pub fn with_dirty_spans<R>(f: impl FnOnce(Option<&[(u32, u32)]>) -> R) -> R {
        if !active() {
            stats::note(None);
            return f(None);
        }
        disarm_and_capture();
        let Some(mut spans) = PENDING.with(|pending| pending.borrow_mut().take()) else {
            stats::note(None);
            return f(None);
        };
        normalize_in_place(&mut spans);
        stats::note(Some(&spans));
        let result = f(Some(&spans));
        recycle_spans(spans);
        result
    }

    /// Re-protect the region.
    ///
    /// PRECONDITION, and the only one in this module: the watched region must
    /// currently equal the baseline. The caller is the boundary that just
    /// proved it. Arming when that is false would let the next boundary
    /// conclude "no faults, therefore unchanged" about a region that was
    /// already different.
    ///
    /// # Why forgetting to call this is safe, and forgetting to disarm is not
    ///
    /// This asymmetry is deliberate and it is what makes the integration
    /// tractable. There are many boundary paths and no reliable way to
    /// enumerate them all by inspection; a design in which missing one is
    /// unsound would be a design that cannot be verified.
    ///
    /// Missing an ARM after an ordinary capture changes nothing: the capture
    /// re-protected selectively and the barrier is still recording. After an
    /// overflow, `guard::invalidate` or `guard::force_disarm` the barrier is
    /// down, `dirty_spans` reports `None`, and each boundary scans until the
    /// next arm. After a failed re-protect the barrier is poisoned and every
    /// boundary scans. Cost: scans. Correctness: unchanged.
    ///
    /// Missing a DISARM would be unsound -- the boundary would read a stale
    /// set. Which is why no caller is trusted to disarm: `dirty_spans` does it
    /// itself, in the same operation as the read, so the two cannot separate.
    pub fn arm_after_proven_clean() {
        BARRIER.with(|slot| {
            let slot = slot.borrow();
            if let Some(barrier) = slot.as_ref() {
                barrier.arm();
            }
        });
        // The freshly armed region is clean by the precondition, so no page is
        // dirty yet. Any set left over from before is stale and must go: it
        // describes writes that the baseline has since absorbed, and carrying
        // it forward would re-report them as changes at the next boundary.
        PENDING.with(|pending| {
            let mut slot = pending.borrow_mut();
            match slot.as_mut() {
                Some(buf) => buf.clear(),
                None => *slot = Some(take_recycled_spans()),
            }
        });
    }

    /// Clip a dirty span list to one watched range, in that range's own terms.
    ///
    /// Returns the byte ranges of `[range_start, range_end)` that the barrier
    /// says may have changed, clipped and ascending. An empty result means the
    /// barrier proved this whole watched range untouched.
    pub fn clip(spans: &[(u32, u32)], range_start: u32, range_end: u32) -> Vec<(u32, u32)> {
        let mut clipped: Vec<(u32, u32)> = Vec::new();
        for &(lo, hi) in spans {
            let lo = lo.max(range_start);
            let hi = hi.min(range_end);
            if lo >= hi {
                continue;
            }
            match clipped.last_mut() {
                Some((_, end)) if *end >= lo => *end = (*end).max(hi),
                _ => clipped.push((lo, hi)),
            }
        }
        clipped
    }

    /// Sort and merge a dirty span list in place so callers see ascending,
    /// disjoint spans. Fast-paths already-ascending strictly-disjoint input
    /// with zero sorting and zero allocation.
    pub fn normalize_in_place(spans: &mut Vec<(u32, u32)>) {
        if spans.len() <= 1 || spans.windows(2).all(|pair| pair[0].1 < pair[1].0) {
            return;
        }
        spans.sort_unstable();
        let mut write = 0usize;
        for read in 1..spans.len() {
            let (lo, hi) = spans[read];
            if spans[write].1 >= lo {
                spans[write].1 = spans[write].1.max(hi);
            } else {
                write += 1;
                spans[write] = (lo, hi);
            }
        }
        spans.truncate(write + 1);
    }

    /// Sort and merge a dirty span list so `clip` sees ascending, disjoint
    /// input.
    ///
    /// The union in `disarm_and_capture` can leave the list unsorted and
    /// overlapping, and `clip`'s coalescing assumes ascending order.
    pub fn normalize(mut spans: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
        normalize_in_place(&mut spans);
        spans
    }

    /// Page granule, for tests and diagnostics.
    pub fn granule() -> usize {
        page_size()
    }

    /// How often the barrier actually served a boundary, versus falling back.
    ///
    /// A speedup alone cannot distinguish "the barrier is doing the work" from
    /// "the barrier is cheap and something else got faster", and a fallback is
    /// silent by design. This counts both outcomes so the claim can be checked
    /// rather than inferred. `FN64_MPROTECT_BARRIER_STATS=1`; inert otherwise.
    pub mod stats {
        use std::sync::atomic::{AtomicU64, Ordering};

        static SERVED: AtomicU64 = AtomicU64::new(0);
        static FELL_BACK: AtomicU64 = AtomicU64::new(0);
        static DIRTY_PAGES: AtomicU64 = AtomicU64::new(0);
        static CLEAN_BOUNDARIES: AtomicU64 = AtomicU64::new(0);
        static HOT_PROMOTIONS: AtomicU64 = AtomicU64::new(0);

        pub fn enabled() -> bool {
            static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            *ENABLED.get_or_init(|| super::super::env_flag("FN64_MPROTECT_BARRIER_STATS"))
        }

        /// Running totals for the counters `frame_census` samples per VI
        /// field: `(served, fell_back, dirty_pages, clean_boundaries)`.
        ///
        /// Four relaxed loads. When `FN64_MPROTECT_BARRIER_STATS` is off these
        /// all read zero, which is the correct answer -- nothing was counted --
        /// and the bimodal census reports the bucket difference as "no data"
        /// rather than as "no difference".
        pub fn running_totals() -> (u64, u64, u64, u64) {
            (
                SERVED.load(Ordering::Relaxed),
                FELL_BACK.load(Ordering::Relaxed),
                DIRTY_PAGES.load(Ordering::Relaxed),
                CLEAN_BOUNDARIES.load(Ordering::Relaxed),
            )
        }

        /// Record one hot-page promotion. Gated on the census like [`note`]:
        /// the counter is only ever observed through the exit line, which the
        /// same gate prints.
        pub fn note_hot_promotion() {
            if !enabled() {
                return;
            }
            HOT_PROMOTIONS.fetch_add(1, Ordering::Relaxed);
        }

        /// Record the outcome of one boundary's ask.
        pub fn note(spans: Option<&[(u32, u32)]>) {
            if !enabled() {
                return;
            }
            arm_report();
            match spans {
                Some(spans) => {
                    SERVED.fetch_add(1, Ordering::Relaxed);
                    if spans.is_empty() {
                        CLEAN_BOUNDARIES.fetch_add(1, Ordering::Relaxed);
                    }
                    let granule = super::page_size() as u64;
                    let pages: u64 = spans
                        .iter()
                        .map(|&(lo, hi)| (u64::from(hi) - u64::from(lo)).div_ceil(granule))
                        .sum();
                    DIRTY_PAGES.fetch_add(pages, Ordering::Relaxed);
                }
                None => {
                    FELL_BACK.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        /// Print at exit rather than from a harness `main`.
        ///
        /// `examples/wm2000-block-boot/src/main.rs` is hashed verbatim into
        /// `DISPATCH_SOURCE_SHA256` (`build.rs:794`), so any edit to it -- even
        /// a comment -- changes the canonical program identity and invalidates
        /// the A/B. Reporting from here keeps the measured program identical to
        /// the unmeasured one.
        fn arm_report() {
            extern "C" fn at_exit() {
                let served = SERVED.load(Ordering::Relaxed);
                let fell_back = FELL_BACK.load(Ordering::Relaxed);
                let total = served + fell_back;
                let pages = DIRTY_PAGES.load(Ordering::Relaxed);
                let clean = CLEAN_BOUNDARIES.load(Ordering::Relaxed);
                let hot_promotions = HOT_PROMOTIONS.load(Ordering::Relaxed);
                let share = |n: u64| {
                    if total == 0 {
                        0.0
                    } else {
                        100.0 * n as f64 / total as f64
                    }
                };
                let mean = if served == 0 {
                    0.0
                } else {
                    pages as f64 / served as f64
                };
                println!(
                    "[mprotect-barrier] boundaries={total} served={served} ({:.2}%) \
                     fell_back={fell_back} ({:.2}%) clean={clean} ({:.2}%) \
                     mean_dirty_pages_per_served={mean:.4} \
                     hot_promotions={hot_promotions}",
                    share(served),
                    share(fell_back),
                    share(clean),
                );
                use std::io::Write as _;
                let _ = std::io::stdout().flush();
            }
            static ARMED: std::sync::Once = std::sync::Once::new();
            ARMED.call_once(|| {
                extern "C" {
                    fn atexit(f: extern "C" fn()) -> i32;
                }
                unsafe { atexit(at_exit) };
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every spelling of "off" must be off, and only affirmatives on.
    ///
    /// This pins the bug that fabricated a 4.9x result. The gate was
    /// `var_os(..).is_some_and(|v| v != "0")`, so `FN64_MPROTECT_BARRIER=` --
    /// set but empty, which is exactly how a shell writes the off lane in an
    /// inline `env` assignment -- read as ON. Both lanes of the A/B were the
    /// barrier lane, and the "scan lane" number it was compared against came
    /// from a binary predating an unrelated renderer optimisation.
    ///
    /// The env var itself cannot be exercised here (the gates are `OnceLock`
    /// and the test binary is shared), so this tests the predicate directly.
    #[test]
    fn only_affirmative_env_values_enable_a_flag() {
        fn decide(value: &str) -> bool {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        }
        // The one that mattered: empty is OFF.
        assert!(!decide(""), "an empty value must be off, not on");
        assert!(!decide("0"));
        assert!(!decide("false"));
        assert!(!decide("no"));
        assert!(!decide("off"));
        assert!(!decide("  "));
        for on in ["1", "true", "TRUE", "Yes", "on", " 1 "] {
            assert!(decide(on), "{on:?} must enable the flag");
        }
    }

    #[test]
    fn barrier_mode_resolve_defaults_on_in_play_mode_and_honors_explicit_overrides() {
        // Play mode default: unset -> Mprotect; explicit empty/falsy -> MemcmpScan.
        assert_eq!(
            BarrierMode::resolve(None, BarrierMode::Mprotect),
            BarrierMode::Mprotect
        );
        for off in ["", "0", "false", "FALSE", "no", "off", "  "] {
            assert_eq!(
                BarrierMode::resolve(Some(off), BarrierMode::Mprotect),
                BarrierMode::MemcmpScan,
                "{off:?} must disable mprotect barrier even when default is Mprotect"
            );
        }
        for on in ["1", "true", "TRUE", "Yes", "on", " 1 "] {
            assert_eq!(
                BarrierMode::resolve(Some(on), BarrierMode::MemcmpScan),
                BarrierMode::Mprotect,
                "{on:?} must enable mprotect barrier even when default is MemcmpScan"
            );
        }
        assert_eq!(
            BarrierMode::resolve(None, BarrierMode::MemcmpScan),
            BarrierMode::MemcmpScan
        );
    }

    #[test]
    fn write_tracker_types_reject_inverted_or_empty_ranges_and_memcmp_requests_full_scan() {
        assert_eq!(RdramRange::try_new(0x100, 0x100), None);
        assert_eq!(RdramRange::try_new(0x200, 0x100), None);
        let r = RdramRange::try_new(0x100, 0x300).unwrap();
        assert_eq!((r.start(), r.end(), r.len()), (0x100, 0x300, 0x200));

        assert_eq!(DirtyPageSpan::try_new(0x4000, 0x4000), None);
        assert_eq!(DirtyPageSpan::try_new(0x8000, 0x4000), None);
        let s = DirtyPageSpan::try_new(0x4000, 0x8000).unwrap();
        assert_eq!(s.as_tuple(), (0x4000, 0x8000));

        let memcmp = MemcmpTracker;
        assert_eq!(memcmp.mode(), BarrierMode::MemcmpScan);
        assert_eq!(
            memcmp.with_dirty_spans(|outcome| matches!(outcome, DirtyCheckOutcome::FullScanRequired)),
            true
        );
    }

    #[test]
    fn dirty_span_set_borrows_valid_spans_and_rejects_empty_or_reversed_ones() {
        let raw = [(0x1000, 0x2000), (0x4000, 0x4010)];
        let set = DirtySpanSet::try_new(&raw).expect("valid spans");
        assert!(std::ptr::eq(set.as_tuples(), &raw[..]));
        assert_eq!(set.len(), 2);
        assert_eq!(
            set.iter().map(DirtyPageSpan::as_tuple).collect::<Vec<_>>(),
            raw.to_vec()
        );
        assert!(DirtySpanSet::try_new(&[]).is_some_and(DirtySpanSet::is_empty));
        assert_eq!(DirtySpanSet::try_new(&[(0x1000, 0x2000), (0x3000, 0x3000)]), None);
        assert_eq!(DirtySpanSet::try_new(&[(0x2000, 0x1000)]), None);
        // Touching is in order, overlapping or going back is not.
        assert!(DirtySpanSet::try_new(&[(0x1000, 0x2000), (0x2000, 0x3000)]).is_some());
        for disordered in [
            [(0x3000, 0x4000), (0x1000, 0x2000)],
            [(0x1000, 0x2001), (0x2000, 0x3000)],
            [(0x1000, 0x2000), (0x1000, 0x2000)],
        ] {
            assert_eq!(DirtySpanSet::try_new(&disordered), None);
        }
    }

    #[test]
    fn a_host_without_an_mmu_barrier_demotes_mprotect_to_the_scan() {
        assert_eq!(
            BarrierMode::Mprotect.on_host(false),
            BarrierMode::MemcmpScan
        );
        assert_eq!(
            BarrierMode::MemcmpScan.on_host(false),
            BarrierMode::MemcmpScan
        );
        assert_eq!(BarrierMode::Mprotect.on_host(true), BarrierMode::Mprotect);
        assert_eq!(
            BarrierMode::MemcmpScan.on_host(true),
            BarrierMode::MemcmpScan
        );
    }

    #[test]
    #[cfg_attr(
        not(target_os = "macos"),
        ignore = "needs the macOS mmap/sigaction barrier"
    )]
    fn page_aligned_rdram_starts_on_a_page_and_reads_back_zero() {
        let rdram = PageAlignedRdram::new(8 * 1024 * 1024).expect("mmap");
        assert_eq!(rdram.as_ptr() as usize % page_size(), 0);
        assert_eq!(rdram.len(), 8 * 1024 * 1024);
        assert!(rdram.iter().all(|&byte| byte == 0));
    }

    #[test]
    #[cfg_attr(
        not(target_os = "macos"),
        ignore = "needs the macOS mmap/sigaction barrier"
    )]
    fn page_aligned_rdram_round_trips_bytes_like_a_boxed_slice() {
        let mut rdram = PageAlignedRdram::new(64 * 1024).expect("mmap");
        for (index, byte) in rdram.iter_mut().enumerate() {
            *byte = index as u8;
        }
        assert!(rdram.iter().enumerate().all(|(i, &b)| b == i as u8));
    }

    /// The property the whole design rests on: a write to a protected page is
    /// reported, and a page not written is not.
    ///
    /// Run only when the barrier is requested, because installing a process
    /// SIGSEGV handler inside a test binary that other tests share is not
    /// something to do unconditionally.
    #[test]
    fn a_protected_page_reports_exactly_the_pages_written() {
        if !requested() {
            return;
        }
        let page = page_size();
        let mut rdram = PageAlignedRdram::new(page * 8).expect("mmap");
        let base = rdram.as_ptr();
        let barrier = Barrier::new(base, rdram.len(), 0, (page * 8) as u32);
        if !barrier.usable() {
            return;
        }
        barrier.arm();
        rdram[page * 2 + 5] = 0xa5;
        rdram[page * 5] = 0x5a;
        let Dirty::Pages(ranges) = barrier.take_dirty() else {
            panic!("barrier returned Unknown for a two-page write");
        };
        assert_eq!(
            ranges,
            vec![
                ((page * 2) as u32, (page * 3) as u32),
                ((page * 5) as u32, (page * 6) as u32),
            ]
        );
        assert_eq!(rdram[page * 2 + 5], 0xa5);
        assert_eq!(rdram[page * 5], 0x5a);
    }

    /// A clean boundary must stay protected, and the next window must still
    /// report a write made after it.
    ///
    /// This is the property the clean-boundary skip rests on. The failure it
    /// pins is the one that would make the skip unsound: if the elided
    /// `arm`/`disarm` pair left the region WRITABLE, a write in the following
    /// window would not fault and the boundary after it would report clean over
    /// changed bytes -- exactly the missed mutation the barrier exists to
    /// prevent.
    #[test]
    fn a_clean_boundary_stays_armed_and_the_next_write_is_still_reported() {
        if !requested() {
            return;
        }
        let page = page_size();
        let mut rdram = PageAlignedRdram::new(page * 8).expect("mmap");
        let base = rdram.as_ptr();
        let barrier = Barrier::new(base, rdram.len(), 0, (page * 8) as u32);
        if !barrier.usable() {
            return;
        }
        barrier.arm();

        // A boundary with no writes: clean, and deliberately still protected.
        let Dirty::Pages(ranges) = barrier.take_dirty() else {
            panic!("a clean boundary must report pages, not Unknown");
        };
        assert!(
            ranges.is_empty(),
            "nothing was written, so nothing is dirty"
        );

        // `arm` over an already-armed clean region is a no-op, not a reset.
        barrier.arm();

        // The write lands in the continued window and must be observed.
        rdram[page * 3 + 7] = 0xc3;
        let Dirty::Pages(ranges) = barrier.take_dirty() else {
            panic!("barrier returned Unknown for a one-page write");
        };
        assert_eq!(
            ranges,
            vec![((page * 3) as u32, (page * 4) as u32)],
            "a write after a clean boundary must still be reported"
        );
        assert_eq!(rdram[page * 3 + 7], 0xc3);
    }

    /// A dirty boundary re-protects the faulted pages and keeps recording.
    ///
    /// The property the selective re-protect rests on. If a re-protected page
    /// were left writable, the SECOND write to it would not fault and the
    /// boundary after that would report the page clean over changed bytes.
    /// Writing the same page in two consecutive windows is what pins it.
    #[test]
    fn a_dirty_boundary_reprotects_and_the_same_page_faults_again() {
        if !requested() {
            return;
        }
        let page = page_size();
        let mut rdram = PageAlignedRdram::new(page * 8).expect("mmap");
        let base = rdram.as_ptr();
        let barrier = Barrier::new(base, rdram.len(), 0, (page * 8) as u32);
        if !barrier.usable() {
            return;
        }
        barrier.arm();

        rdram[page * 4 + 1] = 0x11;
        let Dirty::Pages(first) = barrier.take_dirty() else {
            panic!("barrier returned Unknown for a one-page write");
        };
        assert_eq!(first, vec![((page * 4) as u32, (page * 5) as u32)]);

        // The window continues; `arm` is a no-op. Writing the SAME page again
        // must fault again, which it can only do if the re-protect happened.
        barrier.arm();
        rdram[page * 4 + 2] = 0x22;
        let Dirty::Pages(second) = barrier.take_dirty() else {
            panic!("barrier returned Unknown for the second write");
        };
        assert_eq!(
            second,
            vec![((page * 4) as u32, (page * 5) as u32)],
            "a page re-protected at the previous boundary must fault again"
        );

        // And a boundary with no write is clean, so the set really was cleared
        // rather than carried forward.
        barrier.arm();
        let Dirty::Pages(third) = barrier.take_dirty() else {
            panic!("barrier returned Unknown for a clean boundary");
        };
        assert!(
            third.is_empty(),
            "the previous window's pages must not carry forward: {third:?}"
        );
        assert_eq!(rdram[page * 4 + 1], 0x11);
        assert_eq!(rdram[page * 4 + 2], 0x22);
    }

    /// Two captures into one pending buffer keep both windows' pages even when
    /// the second window wrote a LOWER page than the first (#349). Drives the
    /// append-into-pending capture that `disarm_and_capture` relies on, through
    /// real faults.
    #[test]
    fn a_second_capture_into_a_pending_buffer_keeps_a_lower_page() {
        if !requested() {
            return;
        }
        let page = page_size();
        let mut rdram = PageAlignedRdram::new(page * 8).expect("mmap");
        let base = rdram.as_ptr();
        let barrier = Barrier::new(base, rdram.len(), 0, (page * 8) as u32);
        assert!(
            barrier.usable(),
            "FN64_MPROTECT_BARRIER requested the fault path but the barrier is unusable"
        );
        barrier.arm();

        let mut pending = Vec::new();
        rdram[page * 5] = 0x55;
        assert!(matches!(barrier.take_dirty_into(&mut pending), DirtyOutcome::Captured));
        barrier.arm();
        rdram[page] = 0x11;
        assert!(matches!(barrier.take_dirty_into(&mut pending), DirtyOutcome::Captured));

        guard::normalize_in_place(&mut pending);
        assert_eq!(
            pending,
            vec![(page as u32, (page * 2) as u32), ((page * 5) as u32, (page * 6) as u32)],
            "the second, lower-address window must survive the union"
        );
        barrier.force_disarm();
    }

    /// Takes the thread's guard barrier down when a guard-level test ends,
    /// panicking or not, so its slot in the barrier table never names freed memory.
    struct GuardTeardown;
    impl Drop for GuardTeardown {
        fn drop(&mut self) {
            guard::teardown();
        }
    }

    /// `guard::invalidate` must make the next read `None` even after an
    /// ordinary capture left the barrier armed and recording (#349).
    #[test]
    fn guard_invalidate_after_a_capture_forces_the_next_read_to_scan() {
        if !requested() {
            return;
        }
        let page = page_size();
        let mut rdram = PageAlignedRdram::new(page * 8).expect("mmap");
        guard::bind(rdram.as_ptr(), rdram.len(), &[(0, (page * 8) as u32)]);
        let _teardown = GuardTeardown;
        assert!(
            guard::active(),
            "FN64_MPROTECT_BARRIER requested the fault path but the guard is unusable"
        );
        guard::arm_after_proven_clean();
        assert!(guard::state_snapshot_for_test().0, "the clean arm must arm");

        rdram[page * 2] = 0x22;
        assert_eq!(
            guard::with_dirty_spans(|spans| spans.map(<[_]>::to_vec)),
            Some(vec![((page * 2) as u32, (page * 3) as u32)])
        );
        rdram[page * 3] = 0x33;
        guard::invalidate();
        assert!(
            guard::active(),
            "invalidate must disarm, not poison: `None` has to come from the disarm"
        );
        assert_eq!(
            guard::with_dirty_spans(|spans| spans.map(<[_]>::to_vec)),
            None,
            "after invalidate the next boundary must scan, not trust later writes alone"
        );
    }

    /// `guard::force_disarm` makes the region ordinary memory, so a write after
    /// it is never recorded and the next read must be `None`, even when a
    /// clean arm left an empty pending set behind (#349).
    #[test]
    fn guard_force_disarm_after_a_clean_arm_forces_the_next_read_to_scan() {
        if !requested() {
            return;
        }
        let page = page_size();
        let mut rdram = PageAlignedRdram::new(page * 8).expect("mmap");
        guard::bind(rdram.as_ptr(), rdram.len(), &[(0, (page * 8) as u32)]);
        let _teardown = GuardTeardown;
        assert!(
            guard::active(),
            "FN64_MPROTECT_BARRIER requested the fault path but the guard is unusable"
        );
        guard::arm_after_proven_clean();
        assert!(guard::state_snapshot_for_test().0, "the clean arm must arm");

        guard::force_disarm();
        assert!(
            guard::active(),
            "force_disarm must disarm, not poison: `None` has to come from the disarm"
        );
        rdram[page] = 0x11;
        assert_eq!(
            guard::with_dirty_spans(|spans| spans.map(<[_]>::to_vec)),
            None,
            "an unrecorded write after force_disarm must not be reported as clean"
        );
    }

    /// `force_disarm` must leave the region genuinely writable.
    ///
    /// Teardown depends on this: `prepare_process_exit` writes RDRAM from
    /// several paths and then drops the mapping. Since a clean `take_dirty` now
    /// leaves the region protected, "the barrier is down" and "the region is
    /// writable" are no longer the same statement, and this is the method that
    /// promises the second one.
    #[cfg(target_os = "macos")]
    #[test]
    fn force_disarm_leaves_the_region_writable_after_a_clean_boundary() {
        if !requested() {
            return;
        }
        let page = page_size();
        let mut rdram = PageAlignedRdram::new(page * 4).expect("mmap");
        let base = rdram.as_ptr();
        let barrier = Barrier::new(base, rdram.len(), 0, (page * 4) as u32);
        if !barrier.usable() {
            return;
        }
        barrier.arm();
        // Clean boundary: stays protected.
        assert!(matches!(barrier.take_dirty(), Dirty::Pages(ranges) if ranges.is_empty()));
        barrier.force_disarm();
        // No fault may be taken here; the handler is disarmed, so a still-
        // protected page would deliver SIGSEGV to the default handler.
        rdram[page * 2] = 0x77;
        assert_eq!(rdram[page * 2], 0x77);
        assert!(
            matches!(barrier.take_dirty(), Dirty::AlreadyDisarmed),
            "force_disarm must leave the barrier disarmed"
        );
    }

    /// Disjoint watched ranges keep their gaps unprotected.
    ///
    /// The fault-storm fix in pure form: collapsing the ranges into one
    /// bounding span protected mutable RAM in the gaps, and every write there
    /// faulted. This pins the normalization -- sorted, coalesced, page-aligned,
    /// capped -- without a barrier or an environment variable, so it runs
    /// unconditionally.
    #[test]
    fn coalesce_watched_spans_keeps_disjoint_gaps_unprotected() {
        let page = 4096;
        // Two ranges that stay disjoint after alignment: the gap [0x2000,
        // 0x8000) is left writable.
        let watched = [(0x1000u32, 0x2000u32), (0x8000, 0x9000)];
        let spans = normalize_watched_spans(page, 0x10000, &watched).expect("valid");
        assert_eq!(spans, vec![(0x1000, 0x2000), (0x8000, 0x9000)]);

        // Ranges that align into the same page coalesce.
        let watched = [(0x0000u32, 0x1000u32), (0x1000, 0x2000)];
        let spans = normalize_watched_spans(page, 0x10000, &watched).expect("valid");
        assert_eq!(spans, vec![(0x0000, 0x2000)]);

        // Unsorted input is sorted.
        let watched = [(0x8000u32, 0x9000u32), (0x1000, 0x2000)];
        let spans = normalize_watched_spans(page, 0x10000, &watched).expect("valid");
        assert_eq!(spans, vec![(0x1000, 0x2000), (0x8000, 0x9000)]);

        // A partial-page range is widened outward to whole pages.
        let watched = [(0x0800u32, 0x1800u32)];
        let spans = normalize_watched_spans(page, 0x10000, &watched).expect("valid");
        assert_eq!(spans, vec![(0x0000, 0x2000)]);

        // More than MAX_PROTECTED_SPANS disjoint spans coalesce to the bounding
        // span rather than failing: 20 one-page spans at an 8 KiB stride.
        let watched: Vec<(u32, u32)> = (0..20u32)
            .map(|i| (i * 0x2000, i * 0x2000 + 0x1000))
            .collect();
        let spans = normalize_watched_spans(page, 0x40000, &watched).expect("valid");
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0], (0x0000, 0x27000));

        // Invalid shapes are refused: reversed, past the allocation, empty.
        assert!(normalize_watched_spans(page, 0x10000, &[(0x2000, 0x1000)]).is_none());
        assert!(normalize_watched_spans(page, 0x10000, &[(0x8000, 0x18000)]).is_none());
        assert!(normalize_watched_spans(page, 0x10000, &[]).is_none());
    }

    /// The hot-page tracker promotes at the threshold, caps at `MAX_HOT_PAGES`,
    /// and resets on re-arm.
    ///
    /// Pure unit test of the tracker's API -- no barrier, no environment
    /// variable, runs unconditionally. Each page's faults are held inside one
    /// counting window by pinning `window_boundaries`, so the window reset
    /// cadence does not decide the outcome being pinned here.
    #[test]
    fn hot_page_tracker_promotes_at_threshold_caps_at_max_and_resets_on_rearm() {
        let page = 3u64;
        let mut tracker = HotPageTracker::default();

        // `HOT_FAULT_THRESHOLD - 1` faults: below the threshold, not promoted.
        for _ in 0..(HOT_FAULT_THRESHOLD - 1) {
            tracker.note_boundary();
            assert!(!tracker.note_fault(page));
        }
        // The fault that reaches the threshold promotes and restarts the
        // re-arm window.
        tracker.note_boundary();
        assert!(tracker.note_fault(page));
        assert!(tracker.hot_pages.contains(&page));
        assert_eq!(tracker.boundaries_since_rearm, 0);

        // A page already in the hot set is never re-promoted.
        tracker.window_boundaries = 0;
        tracker.note_boundary();
        assert!(!tracker.note_fault(page));

        // Promote `MAX_HOT_PAGES - 1` more pages, filling the set.
        for extra in 0..(MAX_HOT_PAGES as u64 - 1) {
            tracker.window_boundaries = 0;
            for _ in 0..HOT_FAULT_THRESHOLD {
                tracker.note_boundary();
                tracker.note_fault(extra + 100);
            }
        }
        assert_eq!(tracker.hot_pages.len(), MAX_HOT_PAGES);

        // A further page reaches the threshold but the set is full: refused.
        tracker.window_boundaries = 0;
        for _ in 0..HOT_FAULT_THRESHOLD {
            tracker.note_boundary();
            tracker.note_fault(500);
        }
        assert_eq!(tracker.hot_pages.len(), MAX_HOT_PAGES);
        assert!(!tracker.hot_pages.contains(&500));

        // Re-arm is due after `HOT_REARM_INTERVAL` boundaries over a non-empty
        // hot set, and `reset` clears everything.
        tracker.boundaries_since_rearm = HOT_REARM_INTERVAL - 1;
        tracker.note_boundary();
        assert!(tracker.needs_rearm());
        tracker.reset();
        assert!(tracker.hot_pages.is_empty());
        assert!(!tracker.needs_rearm());
    }

    /// Disjoint watched spans leave the gap page writable and unreported.
    ///
    /// The live counterpart to the fault-storm fix: a write to a gap page
    /// between two watched spans must not fault (so it is not recorded) and
    /// must not appear in the reported set, while a write to a watched page
    /// must be reported.
    #[test]
    fn disjoint_spans_leave_gap_page_writable_and_unreported() {
        if !requested() {
            return;
        }
        let page = page_size();
        let mut rdram = PageAlignedRdram::new(page * 8).expect("mmap");
        let base = rdram.as_ptr();
        // Watch pages 0-1 and 3-4; page 2 is the gap.
        let watched = [
            (0u32, (page * 2) as u32),
            ((page * 3) as u32, (page * 5) as u32),
        ];
        let barrier = Barrier::new_ranges(base, rdram.len(), &watched);
        if !barrier.usable() {
            return;
        }
        barrier.arm();

        // A write to the gap page is not reported: it never faulted, because
        // the gap is deliberately unprotected. Had the page been protected,
        // the fault would have been recorded and reported.
        rdram[page * 2 + 5] = 0xa5;
        let Dirty::Pages(ranges) = barrier.take_dirty() else {
            panic!("barrier returned Unknown for a gap-only write");
        };
        assert!(
            ranges.is_empty(),
            "a gap write must not fault or be reported: {ranges:?}"
        );
        assert_eq!(rdram[page * 2 + 5], 0xa5);

        // A write to the first watched span is reported.
        rdram[5] = 0x5a;
        let Dirty::Pages(ranges) = barrier.take_dirty() else {
            panic!("barrier returned Unknown for a watched write");
        };
        assert_eq!(ranges, vec![(0u32, page as u32)]);
        assert_eq!(rdram[5], 0x5a);

        // A write to the second watched span is reported.
        rdram[page * 3 + 1] = 0xc3;
        let Dirty::Pages(ranges) = barrier.take_dirty() else {
            panic!("barrier returned Unknown for a second-span write");
        };
        assert_eq!(ranges, vec![((page * 3) as u32, (page * 4) as u32)]);
        assert_eq!(rdram[page * 3 + 1], 0xc3);
    }

    /// A hot page is promoted, stops faulting, stays reported, and re-arms.
    ///
    /// The live counterpart to the hot-page promotion: a page that faults in
    /// most boundaries is promoted to writable so it stops faulting, but
    /// `take_dirty` keeps reporting it at EVERY boundary -- including a
    /// write-free one -- so the compared set never shrinks below the writable
    /// set. After `HOT_REARM_INTERVAL` boundaries the page goes back to
    /// `PROT_READ` and faults again.
    #[cfg(target_os = "macos")]
    #[test]
    fn hot_page_promotes_eliminates_faults_stays_reported_and_rearms_after_interval() {
        if !requested() {
            return;
        }
        let page = page_size();
        let mut rdram = PageAlignedRdram::new(page * 8).expect("mmap");
        let base = rdram.as_ptr();
        let barrier = Barrier::new_ranges(base, rdram.len(), &[(0, (page * 8) as u32)]);
        if !barrier.usable() {
            return;
        }
        barrier.arm();

        let hot_index = 3u64;
        let hot_lo = (hot_index as usize * page) as u32;
        let hot_hi = ((hot_index + 1) as usize * page) as u32;
        let hot_range = vec![(hot_lo, hot_hi)];

        // Phase 1: drive page 3 to the promotion threshold. Each boundary
        // writes the page (it faults) and `take_dirty` reports it.
        for boundary in 1..=HOT_FAULT_THRESHOLD as u32 {
            rdram[hot_lo as usize + 1] = boundary as u8;
            let Dirty::Pages(ranges) = barrier.take_dirty() else {
                panic!("barrier returned Unknown during the promotion phase");
            };
            assert_eq!(ranges, hot_range);
            barrier.arm();
        }
        assert!(
            barrier.hot.borrow().hot_pages.contains(&hot_index),
            "page must be promoted after {HOT_FAULT_THRESHOLD} faults"
        );

        // Phase 2: a write-free boundary must STILL report the promoted page
        // (it is writable, so it may have been written without faulting), and
        // no new FAULT or REPROTECT syscall may be issued for it.
        let faults_before = syscalls::FAULT.calls.load(Ordering::Relaxed);
        let reprots_before = syscalls::REPROTECT.calls.load(Ordering::Relaxed);
        let Dirty::Pages(ranges) = barrier.take_dirty() else {
            panic!("barrier returned Unknown for a write-free boundary");
        };
        assert_eq!(
            ranges, hot_range,
            "a promoted page must be reported even on a write-free boundary"
        );
        barrier.arm();
        assert_eq!(
            syscalls::FAULT.calls.load(Ordering::Relaxed),
            faults_before,
            "a promoted page must not fault"
        );
        assert_eq!(
            syscalls::REPROTECT.calls.load(Ordering::Relaxed),
            reprots_before,
            "a promoted page must not be re-protected"
        );

        // The promoted page is writable: a write lands without faulting and is
        // still reported at the next boundary.
        rdram[hot_lo as usize + 2] = 0x99;
        let Dirty::Pages(ranges) = barrier.take_dirty() else {
            panic!("barrier returned Unknown for a hot-page write");
        };
        assert_eq!(ranges, hot_range);
        assert_eq!(rdram[hot_lo as usize + 2], 0x99);
        assert_eq!(
            syscalls::FAULT.calls.load(Ordering::Relaxed),
            faults_before,
            "writing a promoted hot page must take zero faults"
        );
        assert_eq!(
            syscalls::REPROTECT.calls.load(Ordering::Relaxed),
            reprots_before,
            "writing a promoted hot page must take zero re-protects"
        );
        barrier.arm();

        // Phase 3: after `HOT_REARM_INTERVAL` boundaries the hot set is
        // re-armed: the page goes back to `PROT_READ` and faults on the next
        // write. Run boundaries until the reported set goes empty -- the
        // boundary right after the re-arm -- which proves the re-arm happened.
        let mut rearm_seen = false;
        for _ in 0..(HOT_REARM_INTERVAL + 16) {
            let Dirty::Pages(ranges) = barrier.take_dirty() else {
                panic!("barrier returned Unknown during the re-arm phase");
            };
            if ranges.is_empty() {
                rearm_seen = true;
                break;
            }
            assert_eq!(ranges, hot_range);
            barrier.arm();
        }
        assert!(
            rearm_seen,
            "the hot set must be re-armed after {HOT_REARM_INTERVAL} boundaries"
        );
        assert!(
            barrier.hot.borrow().hot_pages.is_empty(),
            "the hot set must be cleared by the re-arm"
        );

        // The page is protected again: a write faults and is reported.
        rdram[hot_lo as usize + 3] = 0x42;
        let Dirty::Pages(ranges) = barrier.take_dirty() else {
            panic!("barrier returned Unknown for a post-re-arm write");
        };
        assert_eq!(
            ranges, hot_range,
            "a re-armed page must fault and be reported again"
        );
        assert_eq!(rdram[hot_lo as usize + 3], 0x42);
    }

    /// Intersecting page spans with watched sub-ranges emits only exact
    /// watched intervals, ascending and disjoint, and `HotPageTracker` caches
    /// those pre-clipped watched sub-ranges unconditionally.
    #[test]
    fn intersect_sorted_spans_clips_promoted_pages_to_exact_watched_sub_ranges() {
        let watched = [(0x180u32, 0x190), (0x400, 0x800), (0x8200, 0x8600)];
        let mut out = Vec::new();
        intersect_sorted_spans(&[(0x0000, 0x4000)], &watched, &mut out);
        assert_eq!(out, vec![(0x180, 0x190), (0x400, 0x800)]);

        out.clear();
        intersect_sorted_spans(&[(0x0000, 0x4000), (0x8000, 0xc000)], &watched, &mut out);
        assert_eq!(out, vec![(0x180, 0x190), (0x400, 0x800), (0x8200, 0x8600)]);

        // A page spanning a watched boundary clips cleanly at both edges.
        out.clear();
        intersect_sorted_spans(&[(0x4000, 0x8000)], &[(0x3000, 0x9000)], &mut out);
        assert_eq!(out, vec![(0x4000, 0x8000)]);

        // Appending to a buffer that already holds a higher span (a pending
        // set from an earlier capture) must not fold the new span into it (#349).
        let mut pending = vec![(0x8000, 0xc000)];
        intersect_sorted_spans(&[(0x0000, 0x4000)], &[(0x0000, 0x10000)], &mut pending);
        assert_eq!(pending, vec![(0x8000, 0xc000), (0x0000, 0x4000)]);

        // Unconditional unit test of `HotPageTracker::rebuild_hot_watched_spans`:
        // promoting page 0 caches only the two small watched sub-ranges, not
        // the whole 16 KiB page, and `reset` clears the cache.
        let mut tracker = HotPageTracker::default();
        for _ in 0..HOT_FAULT_THRESHOLD {
            tracker.note_boundary();
            tracker.note_fault(0);
        }
        tracker.rebuild_hot_watched_spans(0x4000, &watched);
        assert_eq!(
            tracker.hot_watched_spans,
            vec![(0x180, 0x190), (0x400, 0x800)]
        );
        tracker.reset();
        assert!(tracker.hot_watched_spans.is_empty());
    }

    /// A promoted hot page that mixes watched code sub-ranges with unwatched
    /// mutable data reports ONLY the watched sub-ranges, never the full page.
    #[cfg(target_os = "macos")]
    #[test]
    fn promoted_hot_page_reports_only_watched_sub_ranges() {
        if !requested() {
            return;
        }
        let page = page_size();
        let mut rdram = PageAlignedRdram::new(page * 4).expect("mmap");
        let base = rdram.as_ptr();
        let page_lo = page as u32;
        let watched = [
            (page_lo + 0x180, page_lo + 0x190),
            (page_lo + 0x400, page_lo + 0x800),
        ];
        let barrier = Barrier::new_ranges(base, rdram.len(), &watched);
        if !barrier.usable() {
            return;
        }
        barrier.arm();

        // Drive page 1 to promotion by writing mutable unwatched bytes that
        // share the same 16 KiB host page as the two small watched sub-ranges.
        for boundary in 1..=HOT_FAULT_THRESHOLD as u32 {
            rdram[page + 0x20] = boundary as u8;
            let Dirty::Pages(ranges) = barrier.take_dirty() else {
                panic!("barrier returned Unknown during mixed-page promotion");
            };
            assert_eq!(
                ranges,
                watched.to_vec(),
                "faulted mixed page must report only its watched sub-ranges"
            );
            barrier.arm();
        }
        assert!(barrier.hot.borrow().hot_pages.contains(&1));

        // Steady state after promotion: write-free and write boundaries both
        // report ONLY the watched sub-ranges, with zero new faults.
        let faults_before = syscalls::FAULT.calls.load(Ordering::Relaxed);
        rdram[page + 0x24] = 0xee;
        let Dirty::Pages(ranges) = barrier.take_dirty() else {
            panic!("barrier returned Unknown on promoted mixed page");
        };
        assert_eq!(
            ranges,
            watched.to_vec(),
            "promoted mixed hot page must report only its watched sub-ranges"
        );
        assert_eq!(
            syscalls::FAULT.calls.load(Ordering::Relaxed),
            faults_before,
            "promoted mixed hot page must not fault"
        );
        barrier.force_disarm();
    }

    /// Four concurrent threads keep isolated dirty sets while faulting at the
    /// same time, survive peers tearing down and churning slots, and never
    /// observe another thread's pages or SIGBUS (#364).
    #[cfg(target_os = "macos")]
    #[test]
    fn parallel_barriers_keep_isolated_dirty_sets_and_survive_slot_churn() {
        if !requested() {
            return;
        }

        let page = page_size();
        let all_armed = std::sync::Arc::new(std::sync::Barrier::new(4));
        let half_torn_down = std::sync::Arc::new(std::sync::Barrier::new(4));

        std::thread::scope(|scope| {
            for worker in 0..4usize {
                let all_armed = std::sync::Arc::clone(&all_armed);
                let half_torn_down = std::sync::Arc::clone(&half_torn_down);
                scope.spawn(move || {
                    let mut rdram = PageAlignedRdram::new(page * 6).expect("mmap");
                    let barrier = Barrier::new(rdram.as_ptr(), rdram.len(), 0, rdram.len() as u32);
                    assert!(barrier.usable(), "worker {worker} barrier must be usable");
                    barrier.arm();
                    all_armed.wait();

                    // Every worker faults on a worker-specific page while all
                    // four barriers are simultaneously armed.
                    let target_page = worker + 1;
                    let expected = vec![
                        ((page * target_page) as u32, (page * (target_page + 1)) as u32),
                    ];
                    rdram[page * target_page + 3] = (worker as u8) ^ 0x5a;
                    let Dirty::Pages(ranges) = barrier.take_dirty() else {
                        panic!("worker {worker} returned non-Pages on concurrent fault");
                    };
                    assert_eq!(ranges, expected, "worker {worker} saw wrong dirty set");

                    if worker < 2 {
                        // Drop armed barrier directly (proving Drop restores
                        // write permissions and releases the slot without
                        // disturbing surviving peers), then churn slots while
                        // peers keep faulting.
                        drop(barrier);
                        rdram[page * target_page + 4] = 0x33;
                        half_torn_down.wait();
                        for iter in 0..8usize {
                            let churn =
                                Barrier::new(rdram.as_ptr(), rdram.len(), 0, rdram.len() as u32);
                            assert!(churn.usable(), "churn barrier must reclaim a free slot");
                            churn.arm();
                            rdram[page * (iter % 4) + 1] ^= 0x11;
                            let Dirty::Pages(dirty) = churn.take_dirty() else {
                                panic!("churn barrier failed to capture dirty page");
                            };
                            assert_eq!(
                                dirty,
                                vec![((page * (iter % 4)) as u32, (page * ((iter % 4) + 1)) as u32)]
                            );
                        }
                    } else {
                        half_torn_down.wait();
                        for iter in 0..16u8 {
                            rdram[page * target_page + 7] = iter;
                            let Dirty::Pages(dirty) = barrier.take_dirty() else {
                                panic!("surviving worker {worker} failed after peer teardown");
                            };
                            assert_eq!(dirty, expected);
                            barrier.arm();
                        }
                        barrier.force_disarm();
                    }
                });
            }
        });
    }

    /// Overlapping live spans are refused rather than silently shadowing one
    /// another, dropping an armed barrier restores write permission, and
    /// dropping `PageAlignedRdram` before its `Barrier` detaches the slot
    /// safely.
    #[cfg(target_os = "macos")]
    #[test]
    fn barrier_rejects_overlapping_spans_and_detaches_on_early_rdram_drop() {
        if !requested() {
            return;
        }

        let page = page_size();
        let mut rdram = PageAlignedRdram::new(page * 4).expect("mmap");
        let first = Barrier::new(rdram.as_ptr(), rdram.len(), 0, (page * 2) as u32);
        assert!(first.usable());
        let overlap = Barrier::new(rdram.as_ptr(), rdram.len(), page as u32, (page * 3) as u32);
        assert!(!overlap.usable(), "overlapping live barrier must be refused");
        drop(overlap);

        first.arm();
        // Dropping `first` while armed must restore write permissions and free
        // its slot so subsequent writes do not SIGBUS and rebinding succeeds.
        drop(first);
        rdram[page] = 0xaa;
        assert_eq!(rdram[page], 0xaa);

        let second = Barrier::new(rdram.as_ptr(), rdram.len(), 0, (page * 2) as u32);
        assert!(second.usable(), "slot must be reusable after prior barrier drops");
        second.arm();
        // Drop the mapping before the barrier: `PageAlignedRdram::drop` must
        // detach the slot before `munmap` so `second` becomes unusable and
        // drops cleanly without calling `mprotect` on unmapped memory.
        drop(rdram);
        assert!(!second.usable());
        assert!(matches!(second.take_dirty(), Dirty::Unknown));
        second.force_disarm();
        drop(second);
    }
}

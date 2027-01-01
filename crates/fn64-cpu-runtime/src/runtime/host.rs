//! Host-side execution surface: guest memory views, host function
//! catalogs, write-boundary notification, and the host-or-recompiled call
//! path. Split from the runtime module body purely by size.

use super::*;

/// Number of bytes of rdram the N64 exposes (8 MiB with the Expansion Pak,
/// which is what recompiled titles assume). The checked accessors bound every
/// access against this.
pub const RDRAM_LEN: usize = 8 * 1024 * 1024;

/// The base virtual address that maps to rdram offset 0 (KSEG0). Sign-extended
/// to 64 bits, this is the `0xFFFF_FFFF_8000_0000` the C macros subtract.
pub const RDRAM_VBASE: u64 = 0xFFFF_FFFF_8000_0000;

/// XKPHYS, uncached. The MMIO hooks get physical addresses above KSEG1's reach
/// by this name.
const XKPHYS_UNCACHED: u64 = 0x9000_0000_0000_0000;
/// The part of the PI's Domain 1 Address 3 that only XKPHYS and the TLB reach.
/// Nothing answers above it: the console hangs.
const ABOVE_KSEG1: std::ops::Range<u32> = 0x2000_0000..0x8000_0000;
/// Physical addresses the RCP sends to the PI bus, and the PIF's gap in them.
const PI_BUS: std::ops::Range<u32> = 0x0500_0000..0x2000_0000;
const PIF_BUS: std::ops::Range<u32> = 0x1fc0_0000..0x1fd0_0000;

/// A checked view over rdram. All emitted memory accesses go through these
/// typed methods; the address translation and the big-endian sub-word swizzle
/// live here and nowhere else.
/// Guest-CPU-store counterpart to `fn64_runtime::rdram::watch_raw_write`.
///
/// That watch instruments `fn64_runtime`'s view types, but recompiled guest
/// code stores through THIS crate's `Rdram`, which writes `self.mem[..]`
/// directly. The two types share a name and nothing else, so a byte written
/// by the guest is invisible to `FN64_WATCH_WRITE` -- which is how a run was
/// read as "only two writes touch this address" when a guest store was in
/// fact zeroing it. Same env var, so one setting covers both seams.
#[cold]
#[inline(never)]
fn watch_guest_store_hit(physical: u32, len: u32, value: u64, kind: &str, watch: u32) {
    eprintln!(
        "[watch-guest] {kind} [{physical:#010x},+{len:#x}) covers {watch:#010x} value={value:#x}"
    );
    if std::env::var_os("FN64_WATCH_WRITE_BACKTRACE").is_some() {
        let backtrace = std::backtrace::Backtrace::force_capture().to_string();
        for line in backtrace.lines() {
            eprintln!("[watch-guest-bt {kind}@{physical:#010x}] {line}");
        }
    }
}

const WATCH_UNINIT: u64 = 0;
const WATCH_DISABLED: u64 = 1;
const WATCH_ACTIVE_BIT: u64 = 1 << 32;
const WATCH_RANGES_BIT: u64 = 1 << 33;

static WATCH_FAST: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(WATCH_UNINIT);

#[cold]
#[inline(never)]
fn watch_guest_store_slow(
    state: u64,
    storage: &[u8],
    physical: u32,
    len: u32,
    value: u64,
    kind: &str,
) {
    let resolved = if state == WATCH_UNINIT {
        use std::sync::OnceLock;
        static WATCH: OnceLock<Option<u32>> = OnceLock::new();
        let watch = *WATCH.get_or_init(|| {
            std::env::var("FN64_WATCH_WRITE").ok().and_then(|value| {
                let value = value.trim().trim_start_matches("0x");
                u32::from_str_radix(value, 16).ok()
            })
        });
        let encoded = match watch {
            Some(addr) => WATCH_ACTIVE_BIT | u64::from(addr),
            None => WATCH_DISABLED,
        };
        // Closes `thread A reads UNINIT -> thread B arms the write watch ->
        // A publishes its resolution and erases B's bit`: only the first
        // resolution lands.
        let _ = WATCH_FAST.compare_exchange(
            WATCH_UNINIT,
            encoded,
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
        );
        encoded
    } else {
        state
    };
    if (resolved & WATCH_RANGES_BIT) != 0 {
        super::write_watch::cpu_store(storage, physical, len);
    }
    if (resolved & WATCH_ACTIVE_BIT) != 0 {
        let watch = resolved as u32;
        if physical <= watch && watch < physical.saturating_add(len) {
            watch_guest_store_hit(physical, len, value, kind, watch);
        }
    }
}

/// `storage` is what the store just wrote through.
#[inline(always)]
pub(super) fn watch_guest_store(storage: &[u8], physical: u32, len: u32, value: u64, kind: &str) {
    let state = WATCH_FAST.load(std::sync::atomic::Ordering::Relaxed);
    if state != WATCH_DISABLED {
        watch_guest_store_slow(state, storage, physical, len, value, kind);
    }
}

/// Threads with a write watch installed. The hooks are per thread, but the
/// bit that sends every guest store to the slow path is process-wide.
static WATCHING_THREADS: std::sync::Mutex<usize> = std::sync::Mutex::new(0);

/// Count the calling thread in or out, and send guest stores to the slow path
/// while any thread is counted in.
pub(super) fn count_watching_thread(watching: bool) {
    // Resolves `FN64_WATCH_WRITE` first. A zero-length store covers nothing.
    watch_guest_store(&[], 0, 0, 0, "arm");
    // Closes `thread A counts down to zero -> thread B counts in and sets the
    // bit -> A clears it`: the count and the bit change under one lock.
    let mut threads = WATCHING_THREADS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if watching {
        *threads += 1;
        WATCH_FAST.fetch_or(WATCH_RANGES_BIT, std::sync::atomic::Ordering::Relaxed);
    } else {
        *threads -= 1;
        if *threads == 0 {
            WATCH_FAST.fetch_and(!WATCH_RANGES_BIT, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Update the current thread's inline pre-store coherence bounding box
/// `[lo, hi)` and 4 KiB physical page bitmap over `[0, RDRAM_LEN)`. Disarmed
/// state is `(u32::MAX, 0)` with an all-zero bitmap. Uses `try_with` so
/// teardown during TLS destruction never panics.
pub(super) fn set_pre_store_watch_state(lo: u32, hi: u32, coalesced_ranges: &[(u32, u32)]) {
    let _ = EXECUTION.try_with(|execution| {
        let prev_lo = execution.pre_store_lo.get();
        let prev_hi = execution.pre_store_hi.get();
        if prev_lo < prev_hi {
            let first_word = ((prev_lo as usize) >> 18).min(PRE_STORE_BITMAP_WORDS);
            let last_word = (((prev_hi - 1) as usize) >> 18).min(PRE_STORE_BITMAP_WORDS - 1);
            for slot in &execution.pre_store_pages[first_word..=last_word] {
                slot.set(0);
            }
        }
        for &(start, end) in coalesced_ranges {
            if start >= end {
                continue;
            }
            let first_page = (start as usize) >> 12;
            if first_page >= RDRAM_PAGES {
                continue;
            }
            let last_page = (((end - 1) as usize) >> 12).min(RDRAM_PAGES - 1);
            let mut page = first_page;
            while page <= last_page {
                let word = page >> 6;
                let bit = page & 63;
                let end_bit = (last_page - (word << 6)).min(63);
                let count = end_bit - bit + 1;
                let mask = if count == 64 {
                    u64::MAX
                } else {
                    ((1u64 << count) - 1) << bit
                };
                let slot = &execution.pre_store_pages[word];
                slot.set(slot.get() | mask);
                page = (word + 1) << 6;
            }
        }
        execution.pre_store_lo.set(lo);
        execution.pre_store_hi.set(hi);
    });
}

#[cfg(test)]
pub(super) fn pre_store_page_watched(page: usize) -> bool {
    if page >= RDRAM_PAGES {
        return false;
    }
    EXECUTION.with(|execution| (execution.pre_store_pages[page >> 6].get() >> (page & 63)) & 1 != 0)
}

/// Run any armed pre-store coherence hook BEFORE writing guest bytes to `storage`.
///
/// Checks the thread-local `[pre_store_lo, pre_store_hi)` bounding box and
/// exact 4 KiB physical page bitmap inline on `EXECUTION` so disarmed stores
/// and stores into unwatched pages between disjoint render targets stay off
/// the slow path.
#[inline(always)]
pub(super) fn pre_store_guest_write_with(
    execution: &ExecutionState,
    storage: &mut [u8],
    physical: u32,
    len: u32,
) {
    let hit = if physical >= execution.pre_store_hi.get()
        || physical.saturating_add(len) <= execution.pre_store_lo.get()
    {
        false
    } else {
        let first_page = (physical as usize) >> 12;
        let last_page = (physical.saturating_add(len.saturating_sub(1)) as usize) >> 12;
        if first_page == last_page {
            if first_page >= RDRAM_PAGES {
                true
            } else {
                (execution.pre_store_pages[first_page >> 6].get() >> (first_page & 63)) & 1 != 0
            }
        } else if last_page >= RDRAM_PAGES {
            true
        } else {
            (first_page..=last_page).any(|page| {
                (execution.pre_store_pages[page >> 6].get() >> (page & 63)) & 1 != 0
            })
        }
    };
    if hit {
        super::write_watch::pre_cpu_store(storage, physical, len);
    }
}

pub(super) fn pre_store_guest_write(storage: &mut [u8], physical: u32, len: u32) {
    EXECUTION.with(|execution| pre_store_guest_write_with(execution, storage, physical, len));
}

#[inline]
pub(super) fn write_watch_armed() -> bool {
    WATCH_FAST.load(std::sync::atomic::Ordering::Relaxed) & WATCH_RANGES_BIT != 0
}

/// The bytes of its aligned word or doubleword that a store writes. SWL, SWR,
/// SDL and SDR write part of it; the runtime stores the merged whole.
#[derive(Clone, Copy, PartialEq, Eq)]
struct WrittenBytes {
    skip: u32,
    len: u32,
}

impl WrittenBytes {
    const WORD: Self = Self { skip: 0, len: 4 };
    const DOUBLEWORD: Self = Self { skip: 0, len: 8 };

    /// The bytes a merge store writes at `misalign` in a unit of `width`: from
    /// there to the unit's end (SWL, SDL), or up to and with it (SWR, SDR).
    #[inline(always)]
    const fn left(misalign: u32, width: u32) -> Self {
        Self {
            skip: misalign,
            len: width - misalign,
        }
    }

    #[inline(always)]
    const fn right(misalign: u32) -> Self {
        Self {
            skip: 0,
            len: misalign + 1,
        }
    }
}

/// The allocation belongs to one emulation thread. Worker copies may travel,
/// but publishing them must advance the same TLS that validated the turn.
pub struct RdramOwner {
    base: usize,
    _not_send: std::marker::PhantomData<*mut ()>,
}

static LIVE_RDRAM: std::sync::Mutex<Vec<(std::ops::Range<usize>, std::thread::ThreadId)>> =
    std::sync::Mutex::new(Vec::new());

struct HostHookCells {
    local_rdram: std::cell::Cell<Option<usize>>,
    host_lookup: std::cell::Cell<Option<HostLookup>>,
    host_pause: std::cell::Cell<Option<HostPause>>,
    host_section_resident: std::cell::Cell<Option<HostSectionResident>>,
    mmio_read: std::cell::Cell<Option<MmioRead>>,
    mi_repeat: std::cell::Cell<Option<MiRepeat>>,
    mmio_write: std::cell::Cell<Option<MmioWrite>>,
    mmio_hooks_self_reporting: std::cell::Cell<bool>,
    rcp_interrupt_line: std::cell::Cell<Option<RcpInterruptLine>>,
    held_thread_switch: std::cell::Cell<Option<HeldThreadSwitch>>,
    unsupported_observer: std::cell::Cell<Option<UnsupportedObserver>>,
    function_entry_observer: std::cell::Cell<Option<FunctionEntryObserver>>,
    exception_return_observer: std::cell::Cell<Option<ExceptionReturnObserver>>,
}

impl HostHookCells {
    const fn new() -> Self {
        Self {
            local_rdram: std::cell::Cell::new(None),
            host_lookup: std::cell::Cell::new(None),
            host_pause: std::cell::Cell::new(None),
            host_section_resident: std::cell::Cell::new(None),
            mmio_read: std::cell::Cell::new(None),
            mi_repeat: std::cell::Cell::new(None),
            mmio_write: std::cell::Cell::new(None),
            mmio_hooks_self_reporting: std::cell::Cell::new(false),
            rcp_interrupt_line: std::cell::Cell::new(None),
            held_thread_switch: std::cell::Cell::new(None),
            unsupported_observer: std::cell::Cell::new(None),
            function_entry_observer: std::cell::Cell::new(None),
            exception_return_observer: std::cell::Cell::new(None),
        }
    }
}

#[derive(Clone, Copy)]
struct HostHookCell<T: Copy + 'static>(fn(&HostHookCells) -> &std::cell::Cell<T>);

#[allow(dead_code)]
impl<T: Copy + 'static> HostHookCell<T> {
    #[inline]
    fn get(&self) -> T {
        HOST_HOOKS.with(|hooks| (self.0)(hooks).get())
    }

    #[inline]
    fn set(&self, value: T) {
        HOST_HOOKS.with(|hooks| (self.0)(hooks).set(value));
    }

    #[inline]
    fn replace(&self, value: T) -> T {
        HOST_HOOKS.with(|hooks| (self.0)(hooks).replace(value))
    }

    #[inline]
    fn with<R>(&self, f: impl FnOnce(&std::cell::Cell<T>) -> R) -> R {
        HOST_HOOKS.with(|hooks| f((self.0)(hooks)))
    }

    #[inline]
    fn try_with<R>(
        &self,
        f: impl FnOnce(&std::cell::Cell<T>) -> R,
    ) -> Result<R, std::thread::AccessError> {
        HOST_HOOKS.try_with(|hooks| f((self.0)(hooks)))
    }
}

thread_local! {
    /// Packs the per-thread runtime host hook pointers into one TLS slot so
    /// Android Bionic's 128-key `pthread_key_t` limit is not exhausted.
    static HOST_HOOKS: HostHookCells = const { HostHookCells::new() };
}

static LOCAL_RDRAM: HostHookCell<Option<usize>> = HostHookCell(|h| &h.local_rdram);
/// Recompiled execution is single-threaded by design (`docs/DESIGN.md` section
/// 2), so the override belongs to the executing host thread. A
/// thread-local `Cell` also lets tests install an isolated resolver
/// without unsafe global mutation or cross-test serialization.
static HOST_LOOKUP: HostHookCell<Option<HostLookup>> = HostHookCell(|h| &h.host_lookup);
static HOST_PAUSE: HostHookCell<Option<HostPause>> = HostHookCell(|h| &h.host_pause);
static HOST_SECTION_RESIDENT: HostHookCell<Option<HostSectionResident>> =
    HostHookCell(|h| &h.host_section_resident);
static MMIO_READ: HostHookCell<Option<MmioRead>> = HostHookCell(|h| &h.mmio_read);
static MI_REPEAT: HostHookCell<Option<MiRepeat>> = HostHookCell(|h| &h.mi_repeat);
static MMIO_WRITE: HostHookCell<Option<MmioWrite>> = HostHookCell(|h| &h.mmio_write);
static MMIO_HOOKS_SELF_REPORTING: HostHookCell<bool> =
    HostHookCell(|h| &h.mmio_hooks_self_reporting);
static RCP_INTERRUPT_LINE: HostHookCell<Option<RcpInterruptLine>> =
    HostHookCell(|h| &h.rcp_interrupt_line);
static HELD_THREAD_SWITCH: HostHookCell<Option<HeldThreadSwitch>> =
    HostHookCell(|h| &h.held_thread_switch);
static UNSUPPORTED_OBSERVER: HostHookCell<Option<UnsupportedObserver>> =
    HostHookCell(|h| &h.unsupported_observer);
static FUNCTION_ENTRY_OBSERVER: HostHookCell<Option<FunctionEntryObserver>> =
    HostHookCell(|h| &h.function_entry_observer);
static EXCEPTION_RETURN_OBSERVER: HostHookCell<Option<ExceptionReturnObserver>> =
    HostHookCell(|h| &h.exception_return_observer);

impl RdramOwner {
    pub fn register(base: *const u8, len: usize) -> Self {
        let base = base.addr();
        let range = base..base.checked_add(len).expect("RDRAM address overflow");
        assert!(LOCAL_RDRAM.get().is_none(), "RDRAM already registered");
        let mut live = LIVE_RDRAM.lock().unwrap();
        if live
            .iter()
            .any(|(r, _)| r.start < range.end && range.start < r.end)
        {
            drop(live);
            panic!("overlapping live RDRAM registrations");
        }
        LOCAL_RDRAM.set(Some(base));
        live.push((range, std::thread::current().id()));
        Self {
            base,
            _not_send: std::marker::PhantomData,
        }
    }

    /// Unregistered scratch storage is private to the caller.
    pub fn assert_publisher(base: *const u8) {
        if LOCAL_RDRAM.get() == Some(base.addr()) {
            return;
        }
        let owner = LIVE_RDRAM
            .lock()
            .unwrap()
            .iter()
            .find(|(range, _)| range.contains(&base.addr()))
            .map(|(_, owner)| *owner);
        if let Some(owner) = owner {
            assert_eq!(
                owner,
                std::thread::current().id(),
                "live RDRAM publication off the emulation thread"
            );
        }
    }
}

impl Drop for RdramOwner {
    fn drop(&mut self) {
        let _ = LOCAL_RDRAM.try_with(|base| base.set(None));
        let mut live = LIVE_RDRAM
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        live.retain(|(range, _)| range.start != self.base);
        LIVE_RDRAM.clear_poison();
    }
}

pub struct Rdram<'a> {
    mem: &'a mut [u8],
    #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
    id: RdramViewId,
    /// Write epochs are per thread, so a view must stay on the thread that
    /// records its writes.
    _not_send: std::marker::PhantomData<*mut ()>,
}

/// Process-unique identity of one [`Rdram`] view. Write epochs index pages by
/// physical address, which two views over different buffers share.
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RdramViewId(u64);

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
impl RdramViewId {
    fn next() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        Self(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }
}

/// The common signature of every typed-Rust recompiled function.
///
/// This is the safe-Rust equivalent of N64Recomp's MIT-licensed
/// `recomp_func_t = void(uint8_t *rdram, recomp_context *ctx)`
/// (`refs/N64RecompSource/include/recomp.h:443-451`). The three explicit
/// higher-ranked lifetimes keep the context borrow, the `Rdram` view borrow,
/// and the underlying byte-slice borrow independent; no pointer conversion or
/// lifetime erasure is involved.
pub type RecompFunc =
    for<'ctx, 'view, 'rdram> fn(&'ctx mut RecompContext, &'view mut Rdram<'rdram>);

/// Invalid input to [`HostFunctionCatalogV1`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostFunctionCatalogErrorV1 {
    MisalignedTarget { target: u32 },
    DuplicateTarget { target: u32 },
}

/// Exact, enumerable host-function targets installed beside generated code.
///
/// This catalog deliberately carries no resolver-policy authority: it proves
/// only its own sorted target/function association. In particular, creating a
/// catalog neither installs nor supersedes the legacy [`HostLookup`] hook.
/// An empty catalog is valid and represents a program with no host targets.
#[derive(Clone, Debug)]
pub struct HostFunctionCatalogV1 {
    target_pcs: std::sync::Arc<[u32]>,
    functions: Vec<RecompFunc>,
}

impl HostFunctionCatalogV1 {
    pub fn new(mut entries: Vec<(u32, RecompFunc)>) -> Result<Self, HostFunctionCatalogErrorV1> {
        if let Some(&(target, _)) = entries.iter().find(|(target, _)| !target.is_multiple_of(4)) {
            return Err(HostFunctionCatalogErrorV1::MisalignedTarget { target });
        }
        entries.sort_unstable_by_key(|(target, _)| *target);
        if let Some(pair) = entries.windows(2).find(|pair| pair[0].0 == pair[1].0) {
            return Err(HostFunctionCatalogErrorV1::DuplicateTarget { target: pair[0].0 });
        }
        let (target_pcs, functions): (Vec<u32>, Vec<RecompFunc>) = entries.into_iter().unzip();
        Ok(Self {
            target_pcs: target_pcs.into(),
            functions,
        })
    }

    /// Canonical ascending target inventory, independent of input order.
    pub fn target_pcs(&self) -> &[u32] {
        &self.target_pcs
    }

    #[inline]
    pub(crate) fn shared_target_pcs(&self) -> std::sync::Arc<[u32]> {
        std::sync::Arc::clone(&self.target_pcs)
    }

    pub fn is_empty(&self) -> bool {
        self.target_pcs.is_empty()
    }

    pub fn len(&self) -> usize {
        self.target_pcs.len()
    }

    pub fn resolve(&self, target: u32) -> Option<RecompFunc> {
        self.target_pcs
            .binary_search(&target)
            .ok()
            .map(|index| self.functions[index])
    }

    #[inline]
    pub fn overlaps_range(&self, range: std::ops::Range<u32>) -> bool {
        if self.target_pcs.is_empty() {
            return false;
        }
        let idx = self.target_pcs.partition_point(|&pc| pc < range.start);
        self.target_pcs.get(idx).is_some_and(|&pc| pc < range.end)
    }
}

/// Host lookup hook used for functions that must be supplied by the runtime
/// instead of executing a recompiled body (libultra shims, exception/TLB
/// handling, and other host-owned boundaries).
pub type HostLookup = fn(u32) -> Option<RecompFunc>;
/// Cooperative-yield hook for the N64Recomp `pause_self` self-loop rule.
pub type HostPause = fn();
/// Residency query for one registered overlay section index.
///
/// Bank-switched ROM overlays share a VRAM window. In one trace, `bank1_text` and
/// `bank4_text` both link at `0x800E1B90`, and `bank2_text`/`bank3_text` both
/// at `0x8011C900`. A flat `vram -> fn` table cannot express which bank is
/// currently PI-swapped in, so the emitted dispatcher asks the host, whose
/// `SectionRegistry` already tracks residency from the guest's own DMA.
///
/// `true` means that section index is currently resident. An unregistered or
/// unknown index answers `false`; the dispatcher turns "no resident claimant"
/// and "more than one resident claimant" alike into a named trap rather than
/// choosing a bank.
pub type HostSectionResident = fn(usize) -> bool;
/// Optional raw word-MMIO read. `None` means the address is ordinary memory.
pub type MmioRead = fn(u64) -> Option<u32>;
/// Optional raw word-MMIO write. `true` means the device consumed the write.
pub type MmioWrite = fn(u64, u32) -> bool;

/// Read and consume the live MI repeat latch, including after a state restore.
pub type MiRepeat = fn() -> Option<u8>;

pub fn set_mi_repeat_hook(hook: MiRepeat) {
    MI_REPEAT.set(Some(hook));
}
/// The exact byte-producing mechanism responsible for one committed guest
/// RDRAM mutation.
///
/// This is a fixed architectural denominator, not an open-ended diagnostic
/// label. Every public external-write gateway below selects exactly one
/// variant; callers cannot submit an unattributed write event.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum WriterChannel {
    CpuInstructionStore,
    PiDma,
    SiDma,
    SpDma,
    RspExecutionOrHleWriteback,
    RdpRenderer,
    HostAbi,
    BootstrapOrImport,
}

/// One attributed post-commit guest write. Only aligned CPU halfword stores
/// carry a value because public RDRAM hidden-bit behavior assigns semantics
/// to that exact operation; other effects remain exact attributed ranges.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum GuestWriteEvent {
    Range {
        channel: WriterChannel,
        physical_offset: u32,
        len: u32,
    },
    NonRdpWrite16 {
        channel: WriterChannel,
        logical_offset: u32,
        value: u16,
    },
}

impl GuestWriteEvent {
    pub const fn channel(self) -> WriterChannel {
        match self {
            Self::Range { channel, .. } | Self::NonRdpWrite16 { channel, .. } => channel,
        }
    }

    pub const fn range(self) -> (u32, u32) {
        match self {
            Self::Range {
                physical_offset,
                len,
                ..
            } => (physical_offset, len),
            Self::NonRdpWrite16 { logical_offset, .. } => (logical_offset, 2),
        }
    }
}

/// Post-commit physical RDRAM write observer. Executable invalidation and
/// renderer notification are multiplexed by the host callback.
pub type WriteObserver = fn(GuestWriteEvent);

/// One successful checked arbitrary-PC guest data load from physical RDRAM.
/// The length conservatively covers the bytes touched by the backing read.
/// Whole-function generated runners and host-side snapshots do not publish
/// these events.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct GuestReadEvent {
    pub physical_offset: u32,
    pub len: u32,
}

pub type ReadObserver = fn(GuestReadEvent);

/// Whether one committed guest write changed bytes owned by the active
/// executable image.
///
/// The ordinary observation callback above remains notification-only. A live
/// block-program owner installs this second callback only when it can prove
/// that a write intersects one of its registered executable regions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestWriteBoundary {
    Continue,
    ExecutableChanged,
}

pub type GuestWriteBoundaryObserver = fn(GuestWriteEvent) -> GuestWriteBoundary;

/// Host callback reached immediately before translated code preserves a loud
/// panic for an instruction shape this runtime does not model.
pub type UnsupportedObserver = fn(&str);

/// Stable identity emitted at the first statement of every translated
/// whole-function body. The enclosing artifact identity remains host-owned;
/// `(vram, symbol)` distinguishes functions within that artifact without
/// depending on native addresses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TranslatedFunctionIdentity {
    pub vram: u32,
    pub symbol: &'static str,
}

impl TranslatedFunctionIdentity {
    pub const fn new(vram: u32, symbol: &'static str) -> Self {
        Self { vram, symbol }
    }
}

/// Opaque version marker exported by newly generated whole-function modules.
/// Passing a generated module's marker to the ABI is the explicit assertion
/// that every callable in that artifact contains the entry hook.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FunctionEntryObservationSchema(u32);

/// Entry-observation schema implemented by this emitter/runtime pair.
pub const FUNCTION_ENTRY_OBSERVATION_SCHEMA: FunctionEntryObservationSchema =
    FunctionEntryObservationSchema(1);

/// Host callback reached by an emitted body before its first translated
/// instruction executes.
pub type FunctionEntryObserver = fn(TranslatedFunctionIdentity);

const RDRAM_PAGES: usize = RDRAM_LEN / 4096;
const PRE_STORE_BITMAP_WORDS: usize = RDRAM_PAGES / 64;
const _: () = assert!(RDRAM_PAGES.is_multiple_of(64));

/// What translated code touches at every instruction or store, in one
/// const-initialized thread-local: a runner pays for one address lookup
/// however many of these it uses, with no lazy-init or borrow check.
pub(crate) struct ExecutionState {
    /// Instructions retired before this turn and within it. The executor
    /// charges them once, at the checkpoint, together with MMIO stalls.
    retired_before_turn: std::cell::Cell<u32>,
    retired_in_turn: std::cell::Cell<u32>,
    pub(crate) stall_cycles: std::cell::Cell<u32>,
    pub(crate) cpu_stall_cycles: std::cell::Cell<u32>,
    /// Pending [`PostInstructionBoundaries`] bits.
    boundaries: std::cell::Cell<u8>,
    native_image_written: std::cell::Cell<bool>,
    pub(crate) local_native_images_disjoint: std::cell::Cell<bool>,
    pub(crate) clock: crate::cpi::ClockState,
    read_observer: std::cell::Cell<Option<ReadObserver>>,
    /// Half-open physical bounding box `[pre_store_lo, pre_store_hi)` for
    /// pre-store coherence flushing (`u32::MAX, 0` when disarmed).
    pub(crate) pre_store_lo: std::cell::Cell<u32>,
    pub(crate) pre_store_hi: std::cell::Cell<u32>,
    /// Exact 4 KiB physical page bitmap over `[0, RDRAM_LEN)` for pre-store
    /// coherence checks so CPU stores in the gap between watched targets avoid
    /// false-positive `COLD` exits and `pre_cpu_store` calls.
    pub(crate) pre_store_pages: [std::cell::Cell<u64>; PRE_STORE_BITMAP_WORDS],
    guest_writes: GuestWriteState,
}

impl ExecutionState {
    /// Elapsed guest cycles at the current instruction, excluding its own stall.
    #[inline]
    pub(crate) fn elapsed_cycles(&self) -> u64 {
        let (base, retired) = self.retired();
        u64::from(base) + u64::from(retired) + u64::from(self.stall_cycles.get())
    }

    #[inline]
    pub(crate) fn charge_stall_cycles(&self, cycles: u32) {
        let owed = self.stall_cycles.get().checked_add(cycles);
        self.stall_cycles
            .set(owed.expect("MMIO stall cycle count overflow"));
    }

    #[inline]
    pub(crate) fn charge_cpu_stall_cycles(&self, cycles: u32) {
        self.charge_stall_cycles(cycles);
        self.cpu_stall_cycles
            .set(self.cpu_stall_cycles.get().wrapping_add(cycles));
    }

    /// See [`block_exit_request_pending`].
    #[inline]
    pub(crate) fn block_exit_request_pending(&self) -> bool {
        const REQUESTS: u8 =
            PostInstructionBoundaries::EXECUTABLE_WRITE | PostInstructionBoundaries::WATCHED_STORE;
        self.boundaries.get() & REQUESTS != 0
    }

    /// Whether somebody wants every load. Generated code of a span tells nobody.
    #[inline]
    pub(crate) fn reads_are_observed(&self) -> bool {
        self.read_observer.get().is_some()
    }

    pub(crate) fn native_lookup_pending(&self) -> bool {
        self.native_image_written.get()
    }

    #[inline]
    pub(crate) fn mark_single_page(&self, offset: u32) {
        self.guest_writes.mark_single_page(offset);
    }

    pub(crate) fn unobserved_epochs(&self) -> Option<(*mut u64, *const std::cell::Cell<u64>)> {
        let writes = &self.guest_writes;
        (writes.write_observer.get().is_none() && writes.boundary_observer.get().is_none())
            .then(|| (writes.epoch.as_ptr(), writes.page_epochs.as_ptr()))
    }

    fn retired(&self) -> (u32, u32) {
        (self.retired_before_turn.get(), self.retired_in_turn.get())
    }

    #[inline(always)]
    pub(crate) fn set_retired(&self, (before, within): (u32, u32)) {
        self.retired_before_turn.set(before);
        self.retired_in_turn.set(within);
    }

    #[inline(always)]
    pub(crate) fn set_retired_in_turn(&self, retired: u32) {
        self.retired_in_turn.set(retired);
    }

    #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
    #[inline(always)]
    pub(crate) fn retire_straight_instruction(&self, retired: u32) -> bool {
        self.retired_in_turn.set(retired);
        self.boundaries.get() == 0
    }

    #[inline(always)]
    pub(crate) fn post_instruction_boundaries_pending(&self) -> bool {
        self.boundaries.get() != 0
    }

    #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
    #[inline(always)]
    pub(crate) fn take_interrupt_window_boundary(&self) -> bool {
        let bits = self.boundaries.get();
        if bits & PostInstructionBoundaries::INTERRUPT_WINDOW == 0 {
            return false;
        }
        self.boundaries
            .set(bits & !PostInstructionBoundaries::INTERRUPT_WINDOW);
        true
    }

    #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
    #[inline(always)]
    pub(crate) fn guest_write_epoch(&self) -> u64 {
        self.guest_writes.epoch.get()
    }

    #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
    #[inline(always)]
    pub(crate) fn external_rdram_writer_epoch(&self) -> u64 {
        self.guest_writes.external_writers.get()
    }
}

/// Per-thread guest-write tracking.
///
/// `epoch` advances on every declared write and every observer replacement and
/// is never reset, so an epoch value names one instant of the thread's life.
/// At one write per nanosecond a `u64` lasts 584 years.
struct GuestWriteState {
    write_observer: std::cell::Cell<Option<WriteObserver>>,
    boundary_observer: std::cell::Cell<Option<GuestWriteBoundaryObserver>>,
    boundary_bounded: std::cell::Cell<bool>,
    boundary_lo: std::cell::Cell<u32>,
    boundary_hi: std::cell::Cell<u32>,
    boundary_pages_active: std::cell::Cell<bool>,
    boundary_pages: [std::cell::Cell<u64>; PRE_STORE_BITMAP_WORDS],
    epoch: std::cell::Cell<u64>,
    external_writers: std::cell::Cell<u64>,
    page_epochs: [std::cell::Cell<u64>; RDRAM_PAGES],
}

impl GuestWriteState {
    const fn new() -> Self {
        Self {
            write_observer: std::cell::Cell::new(None),
            boundary_observer: std::cell::Cell::new(None),
            boundary_bounded: std::cell::Cell::new(false),
            boundary_lo: std::cell::Cell::new(0),
            boundary_hi: std::cell::Cell::new(0),
            boundary_pages_active: std::cell::Cell::new(false),
            boundary_pages: [const { std::cell::Cell::new(0) }; PRE_STORE_BITMAP_WORDS],
            epoch: std::cell::Cell::new(0),
            external_writers: std::cell::Cell::new(0),
            page_epochs: [const { std::cell::Cell::new(0) }; RDRAM_PAGES],
        }
    }

    #[inline(always)]
    fn boundary_observer_for(&self, offset: u32, len: u32) -> Option<GuestWriteBoundaryObserver> {
        let obs = self.boundary_observer.get()?;
        if self.boundary_bounded.get() {
            let end = offset.saturating_add(len);
            if offset >= self.boundary_hi.get() || end <= self.boundary_lo.get() {
                return None;
            }
            if self.boundary_pages_active.get() && end <= RDRAM_LEN as u32 && len > 0 {
                let start_page = (offset as usize) >> 12;
                let end_page = (end.saturating_sub(1) as usize) >> 12;
                if start_page == end_page {
                    if (self.boundary_pages[start_page >> 6].get() >> (start_page & 63)) & 1 == 0 {
                        return None;
                    }
                } else {
                    let mut hit = false;
                    for page in start_page..=end_page {
                        if (self.boundary_pages[page >> 6].get() >> (page & 63)) & 1 != 0 {
                            hit = true;
                            break;
                        }
                    }
                    if !hit {
                        return None;
                    }
                }
            }
        }
        Some(obs)
    }

    #[inline]
    fn advance_epoch(&self) -> u64 {
        let next = self.epoch.get() + 1;
        self.epoch.set(next);
        next
    }

    #[inline]
    pub(crate) fn mark_single_page(&self, offset: u32) {
        let next = self.advance_epoch();
        if let Some(slot) = self.page_epochs.get((offset as usize) >> 12) {
            slot.set(next);
        }
    }

    #[inline]
    fn mark_pages(&self, offset: u32, len: u32) {
        let next = self.advance_epoch();
        let start = (offset as usize) >> 12;
        let end = (offset as usize)
            .saturating_add(len as usize)
            .saturating_sub(1)
            >> 12;
        if start == end {
            if let Some(slot) = self.page_epochs.get(start) {
                slot.set(next);
            }
        } else {
            let last = end.min(self.page_epochs.len() - 1);
            for slot in &self.page_epochs[start..=last] {
                slot.set(next);
            }
        }
    }
}

thread_local! {
    static EXECUTION: ExecutionState = const {
        ExecutionState {
            retired_before_turn: std::cell::Cell::new(0),
            retired_in_turn: std::cell::Cell::new(0),
            stall_cycles: std::cell::Cell::new(0),
            cpu_stall_cycles: std::cell::Cell::new(0),
            boundaries: std::cell::Cell::new(0),
            native_image_written: std::cell::Cell::new(false),
            local_native_images_disjoint: std::cell::Cell::new(false),
            clock: crate::cpi::ClockState::new(),
            read_observer: std::cell::Cell::new(None),
            pre_store_lo: std::cell::Cell::new(u32::MAX),
            pre_store_hi: std::cell::Cell::new(0),
            pre_store_pages: [const { std::cell::Cell::new(0) }; PRE_STORE_BITMAP_WORDS],
            guest_writes: GuestWriteState::new(),
        }
    };
}

#[inline]
pub(crate) fn with_execution<R>(run: impl FnOnce(&ExecutionState) -> R) -> R {
    EXECUTION.with(run)
}

/// Install (or clear) the current thread's host-function resolver, returning
/// the previous resolver.
///
/// Generated dispatchers consult this hook before their sorted recompiled table.
/// A host can therefore bind a vram to a safe typed adapter over an fn64 shim;
/// vrams deliberately omitted from the recompiled table fail loudly if the host
/// has not installed their adapter. The function-pointer seam itself is
/// entirely safe Rust: no `transmute`, raw pointer, or ABI cast is involved.
pub fn set_host_lookup(resolver: Option<HostLookup>) -> Option<HostLookup> {
    HOST_LOOKUP.with(|slot| slot.replace(resolver))
}

/// Install the host's cooperative-yield adapter for translated self-loops.
pub fn set_host_pause(pause: Option<HostPause>) -> Option<HostPause> {
    HOST_PAUSE.with(|slot| slot.replace(pause))
}

/// Install (or clear) the overlay-residency query the emitted dispatcher uses
/// to disambiguate a VRAM claimed by more than one bank. Returns the previous
/// query.
pub fn set_host_section_resident(
    resident: Option<HostSectionResident>,
) -> Option<HostSectionResident> {
    HOST_SECTION_RESIDENT.with(|slot| slot.replace(resident))
}

/// Whether the host reports overlay section `index` as currently resident.
///
/// With no query installed this is `false` for every index, so a host that
/// never wired residency traps on a contested vram instead of guessing.
#[inline]
pub fn host_section_resident(index: usize) -> bool {
    HOST_SECTION_RESIDENT.with(|slot| slot.get().is_some_and(|query| query(index)))
}

/// Resolve a VRAM claimed by two or more overlay banks to the body belonging
/// to the bank the guest currently has resident.
///
/// `claimants` is `(section_index, name, func)` for every bank claiming this
/// vram, in ascending section order. Exactly one resident claimant resolves;
/// zero and two-or-more are both named traps. There is no "first claimant"
/// default: running the wrong bank produces plausible-looking wrong behavior,
/// which is the failure mode `AGENTS.md`'s loud-trap rule exists to prevent.
pub fn resolve_banked_function(
    vram: u32,
    claimants: &[(usize, &'static str, RecompFunc)],
) -> RecompFunc {
    let mut resident = claimants
        .iter()
        .filter(|&&(section, _, _)| host_section_resident(section));
    match (resident.next(), resident.next()) {
        (Some(&(_, _, func)), None) => func,
        (None, _) => {
            let names = describe_claimants(claimants);
            trap_unsupported(format!(
                "lookup: vram {vram:#010X} is claimed by {} overlay banks and none is resident \
                 ({names}) -- the guest has not PI-swapped in the bank that owns this address, \
                 so no body can be dispatched. Per AGENTS.md this is a loud trap, never a \
                 first-claimant guess: running the wrong bank would branch to a plausible \
                 wrong body.",
                claimants.len()
            ))
        }
        (Some(_), Some(_)) => {
            let names = describe_claimants(claimants);
            let resident_names = describe_claimants(
                &claimants
                    .iter()
                    .filter(|&&(section, _, _)| host_section_resident(section))
                    .copied()
                    .collect::<Vec<_>>(),
            );
            trap_unsupported(format!(
                "lookup: vram {vram:#010X} is claimed by {} overlay banks and MORE THAN ONE is \
                 resident (resident: {resident_names}; all claimants: {names}) -- two banks \
                 cannot occupy the same VRAM window simultaneously, so the residency the host \
                 reports is inconsistent with bank-switch semantics. Fix the residency source \
                 rather than picking a claimant here.",
                claimants.len()
            ))
        }
    }
}

fn describe_claimants(claimants: &[(usize, &'static str, RecompFunc)]) -> String {
    claimants
        .iter()
        .map(|(section, name, _)| format!("section {section} `{name}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Install the raw word-MMIO boundary used by emitted `lw`/`sw` operations.
/// The hooks are thread-local like host lookup because guest execution is
/// single-threaded; ordinary RDRAM accesses remain direct checked slice I/O.
/// Installing or clearing them starts a new run, so it also discards any
/// stall an earlier run left uncharged and starts with cold timing caches.
pub fn set_mmio_hooks(
    read: Option<MmioRead>,
    write: Option<MmioWrite>,
) -> (Option<MmioRead>, Option<MmioWrite>) {
    EXECUTION.with(|execution| {
        execution.set_retired((0, 0));
        execution.stall_cycles.set(0);
        execution.cpu_stall_cycles.set(0);
    });
    crate::cpi::reset_caches();
    MMIO_HOOKS_SELF_REPORTING.set(false);
    let previous_read = MMIO_READ.with(|slot| slot.replace(read));
    let previous_write = MMIO_WRITE.with(|slot| slot.replace(write));
    (previous_read, previous_write)
}

/// Like [`set_mmio_hooks`], for a host whose installed read/write callbacks
/// themselves call [`note_external_rdram_writer`] whenever an MMIO access
/// actually mutates RDRAM (rather than invalidating all cached dynamic code
/// pages on every read-only status poll or SP DMEM access).
pub fn set_mmio_hooks_self_reporting(
    read: Option<MmioRead>,
    write: Option<MmioWrite>,
) -> (Option<MmioRead>, Option<MmioWrite>) {
    let previous = set_mmio_hooks(read, write);
    MMIO_HOOKS_SELF_REPORTING.set(true);
    previous
}

/// Run one bank or mapped turn with the enclosing dispatch's retired
/// instruction offset. Unified slices can nest a static dispatch.
#[inline]
pub fn with_mmio_turn<R>(retired: u32, run: impl FnOnce() -> R) -> R {
    struct Restore((u32, u32));
    impl Drop for Restore {
        fn drop(&mut self) {
            EXECUTION.with(|execution| execution.set_retired(self.0));
        }
    }
    let _restore = EXECUTION.with(|execution| {
        let prior = execution.retired();
        let base = prior.0.checked_add(retired).expect("nested MMIO offset overflow");
        execution.set_retired((base, 0));
        Restore(prior)
    });
    run()
}

/// Retired instructions accumulated by enclosing turns of the current slice.
#[inline]
pub(crate) fn mmio_turn_base() -> u32 {
    EXECUTION.with(|execution| execution.retired().0)
}

/// Publish the turn-local offset before the next access. The block clock
/// uses retired instructions. Issue timing adds unbooked prefix stalls and
/// gives an executed slot its own offset one cycle after the branch.
#[inline]
pub(crate) fn set_mmio_turn_retired(retired: u32) {
    EXECUTION.with(|execution| execution.retired_in_turn.set(retired));
}

/// [`set_mmio_turn_retired`], returning whether no boundary request is
/// pending: all an ordinary instruction owes the host between two others.
#[inline]
pub(crate) fn retire_straight_instruction(retired: u32) -> bool {
    EXECUTION.with(|execution| {
        execution.retired_in_turn.set(retired);
        execution.boundaries.get() == 0
    })
}

/// Whether an executable-write boundary is pending, left pending.
#[inline]
pub(crate) fn executable_write_boundary_pending() -> bool {
    EXECUTION.with(|execution| {
        PostInstructionBoundaries(execution.boundaries.get()).executable_write()
    })
}

/// Whether the end of a block owes an executable-write exit or a watched
/// store's release, both left pending.
#[inline]
pub(crate) fn block_exit_request_pending() -> bool {
    EXECUTION.with(ExecutionState::block_exit_request_pending)
}

/// Elapsed guest cycles at the current instruction, excluding its own stall.
pub fn mmio_elapsed_cycles() -> u64 {
    EXECUTION.with(ExecutionState::elapsed_cycles)
}

/// Record CPU cycles a device access stalled the guest. The runner charges
/// them with the slice's retired instructions at its next checkpoint
/// ([`take_mmio_stall_cycles`]); until then interior Count reads include
/// them ([`mmio_stall_cycles`]).
pub fn charge_mmio_stall_cycles(cycles: u32) {
    EXECUTION.with(|execution| execution.charge_stall_cycles(cycles));
}

/// Record CPU pipeline and instruction-fetch stalls ([`crate::cpi`]) in the
/// same account as device-access stalls.
#[inline]
pub fn charge_cpu_stall_cycles(cycles: u32) {
    EXECUTION.with(|execution| {
        execution.charge_stall_cycles(cycles);
        execution
            .cpu_stall_cycles
            .set(execution.cpu_stall_cycles.get().wrapping_add(cycles));
    });
}

/// CPU pipeline and instruction-fetch stall cycles booked in the open slice.
#[inline]
pub fn cpu_stall_cycles() -> u32 {
    EXECUTION.with(|execution| execution.cpu_stall_cycles.get())
}

/// Device-access stall cycles not yet charged to the executor.
#[inline]
pub fn mmio_stall_cycles() -> u32 {
    EXECUTION.with(|execution| execution.stall_cycles.get())
}

/// Drain the device-access stall cycles for the runner's checkpoint.
pub fn take_mmio_stall_cycles() -> u32 {
    EXECUTION.with(|execution| {
        execution.set_retired((0, 0));
        execution.cpu_stall_cycles.set(0);
        execution.stall_cycles.replace(0)
    })
}

/// Run host-side work that reads guest memory through the MMIO hooks (an
/// image hash, say) without charging its device accesses to the guest.
pub fn without_mmio_stall_charges<R>(host_work: impl FnOnce() -> R) -> R {
    let owed = mmio_stall_cycles();
    let cpu_owed = cpu_stall_cycles();
    let result = host_work();
    EXECUTION.with(|execution| {
        execution.stall_cycles.set(owed);
        execution.cpu_stall_cycles.set(cpu_owed);
    });
    result
}

pub fn set_write_observer(observer: Option<WriteObserver>) -> Option<WriteObserver> {
    EXECUTION.with(|execution| execution.guest_writes.write_observer.replace(observer))
}

/// Install (or clear) the current thread's checked arbitrary-PC data-load
/// observer, returning the previous observer. The copied callback may replace
/// or clear itself; recursive checked loads recursively invoke it. A callback
/// panic propagates after the backing read and leaves the callback installed.
pub fn set_read_observer(observer: Option<ReadObserver>) -> Option<ReadObserver> {
    with_execution(|execution| execution.read_observer.replace(observer))
}

/// Install the live executable-owner callback and clear any request belonging
/// to the previous owner.
pub fn set_guest_write_boundary_observer(
    observer: Option<GuestWriteBoundaryObserver>,
) -> Option<GuestWriteBoundaryObserver> {
    clear_boundary(PostInstructionBoundaries::EXECUTABLE_WRITE);
    EXECUTION.with(|execution| {
        let state = &execution.guest_writes;
        let session_start = state.advance_epoch();
        for slot in &state.page_epochs {
            slot.set(session_start);
        }
        state.boundary_bounded.set(false);
        state.boundary_pages_active.set(false);
        state.boundary_observer.replace(observer)
    })
}

/// Narrow the active boundary observer to writes overlapping `[lo, hi)`.
/// Writes strictly outside `[lo, hi)` are guaranteed to return
/// `GuestWriteBoundary::Continue` and skip the indirect callback.
/// Cleared automatically whenever [`set_guest_write_boundary_observer`] is called.
pub fn enable_guest_write_boundary_bounds(lo: u32, hi: u32) {
    EXECUTION.with(|execution| {
        let state = &execution.guest_writes;
        state.boundary_lo.set(lo);
        state.boundary_hi.set(hi);
        state.boundary_bounded.set(true);
        state.boundary_pages_active.set(false);
    });
}

/// Update `[lo, hi)` if bounded filtering is currently enabled on the active
/// boundary observer.
pub fn update_guest_write_boundary_bounds(lo: u32, hi: u32) {
    EXECUTION.with(|execution| {
        let state = &execution.guest_writes;
        if state.boundary_bounded.get() {
            state.boundary_lo.set(lo);
            state.boundary_hi.set(hi);
            state.boundary_pages_active.set(false);
        }
    });
}

/// Update both the `[lo, hi)` bounding box and exact 4 KiB page bitmap for
/// the active boundary observer from two lists of physical `[start, end)` spans.
/// Skips calling the indirect boundary observer on every stack/heap/framebuffer
/// page in the gaps between disjoint code and active-overlay regions.
pub fn update_guest_write_boundary_ranges(
    ranges_a: &[(u32, u32)],
    ranges_b: &[(u32, u32)],
    enable: bool,
) {
    EXECUTION.with(|execution| {
        let state = &execution.guest_writes;
        if !enable && !state.boundary_bounded.get() {
            return;
        }
        let mut lo = u32::MAX;
        let mut hi = 0u32;
        let mut words = [0u64; PRE_STORE_BITMAP_WORDS];
        let rdram_len = RDRAM_LEN as u32;
        for &(start, end) in ranges_a.iter().chain(ranges_b.iter()) {
            if start >= end {
                continue;
            }
            lo = lo.min(start);
            hi = hi.max(end);
            if start < rdram_len {
                let clamped_end = end.min(rdram_len);
                let first_page = (start as usize) >> 12;
                let last_page = ((clamped_end - 1) as usize) >> 12;
                for page in first_page..=last_page {
                    words[page >> 6] |= 1u64 << (page & 63);
                }
            }
        }
        if hi == 0 {
            lo = 0;
        }
        state.boundary_lo.set(lo);
        state.boundary_hi.set(hi);
        for (slot, word) in state.boundary_pages.iter().zip(words) {
            slot.set(word);
        }
        state.boundary_pages_active.set(true);
        if enable {
            state.boundary_bounded.set(true);
        }
    });
}

/// Last-write token for a physical RDRAM range. It moves only for declared
/// writes and observer replacement, and never repeats a value, so it cannot by itself prove the bytes unchanged; see
/// [`note_external_rdram_writer`].
pub fn guest_write_token(offset: u32, len: u32) -> u64 {
    assert!(len > 0, "guest-write token range must be nonempty");
    let start = offset as usize / 4096;
    let end = (offset as usize)
        .checked_add(len as usize)
        .and_then(|end| end.checked_sub(1))
        .expect("guest-write token range overflow")
        / 4096;
    EXECUTION.with(|execution| {
        let state = &execution.guest_writes;
        assert!(
            end < state.page_epochs.len(),
            "guest-write token range exceeds RDRAM"
        );
        state.page_epochs[start..=end]
            .iter()
            .map(std::cell::Cell::get)
            .max()
            .unwrap_or(0)
    })
}

/// Everything that can have changed the bytes of one RDRAM code page: the view
/// it was read through, the page's declared writes, and every point where an undeclared writer could
/// have run. Equal stamps mean the page is unchanged.
///
/// [`guest_write_token`] alone is not enough. It moves only for declared
/// writes, and renderer, HLE and C-shim writers declare just the bytes they
/// change inside the watched executable ranges.
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CodePageStamp {
    view: RdramViewId,
    page_epoch: u64,
    external_writers: u64,
}

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
impl CodePageStamp {
    pub(crate) fn record_changes(
        self,
        previous: Self,
        counts: &mut crate::fetch::DynamicHistogram,
    ) {
        counts.page_written += u64::from(self.page_epoch != previous.page_epoch);
        counts.external_writer += u64::from(self.external_writers != previous.external_writers);
        counts.new_view += u64::from(self.view != previous.view);
    }
}

/// Record that code outside the attributed [`Rdram`] stores may have written
/// RDRAM, so cached instruction verification must be redone.
///
/// Reached on every ordinary [`set_mmio_hooks`] call (a device access can
/// commit DMA, RSP or RDP work; [`set_mmio_hooks_self_reporting`] callbacks
/// invoke this directly on their RDRAM-mutating paths), on every mutable
/// backing borrow and new [`Rdram`] view, and from the host at the boundaries
/// where it holds a raw RDRAM pointer. It fires no observer and leaves
/// [`guest_write_token`] and [`guest_write_epoch`] alone.
#[inline]
pub fn note_external_rdram_writer() {
    EXECUTION.with(|execution| {
        let writers = &execution.guest_writes.external_writers;
        writers.set(writers.get() + 1);
    });
}

/// Mark the exact 4 KiB physical RDRAM pages written by an external writer
/// whose modified physical byte range `[offset, offset + len)` is completely
/// known (such as validated T4 raw-DPC guest write copyback). Untouched code
/// pages retain their cached `CodePageStamp` while any overlapping code page
/// is immediately invalidated and `guest_write_epoch` advances for SMC checks.
#[inline]
pub fn mark_external_rdram_pages(offset: u32, len: u32) {
    if len == 0 {
        return;
    }
    let first_page = (offset as usize) >> 12;
    let last_page = (offset as usize)
        .checked_add(len as usize)
        .and_then(|end| end.checked_sub(1))
        .map_or(usize::MAX, |last| last >> 12);
    EXECUTION.with(|execution| {
        let state = &execution.guest_writes;
        if last_page >= state.page_epochs.len() {
            let writers = &state.external_writers;
            writers.set(writers.get() + 1);
            return;
        }
        let next = state.advance_epoch();
        for slot in &state.page_epochs[first_page..=last_page] {
            slot.set(next);
        }
    });
}

/// Monotonic counter bumped whenever an unattributed external writer may have
/// modified RDRAM. Callers can sample it across a dynamic turn in O(1) to tell
/// whether an MMIO callback or raw writer ran during the turn.
#[inline]
pub fn external_rdram_writer_epoch() -> u64 {
    EXECUTION.with(|execution| execution.guest_writes.external_writers.get())
}

/// Global guest-write epoch across all of RDRAM. Advances on every guest write
/// through [`Rdram`] and every boundary-observer replacement; callers can
/// sample it across a non-unsafe dynamic turn to detect write-free turns in O(1).
#[inline]
pub fn guest_write_epoch() -> u64 {
    EXECUTION.with(|execution| execution.guest_writes.epoch.get())
}

/// A declared write names its pages. Raw callbacks can only invalidate the
/// entire view. Both kinds of publication are local to the emulation thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GuestWriteMark {
    epoch: u64,
    external_writers: u64,
    _not_send: std::marker::PhantomData<*mut ()>,
}

impl GuestWriteMark {
    #[inline]
    fn capture(state: &GuestWriteState) -> Self {
        Self {
            epoch: state.epoch.get(),
            external_writers: state.external_writers.get(),
            _not_send: std::marker::PhantomData,
        }
    }

    #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
    #[inline(always)]
    pub(crate) fn capture_with(execution: &ExecutionState) -> Self {
        Self::capture(&execution.guest_writes)
    }

    #[inline]
    pub(crate) fn now() -> Self {
        EXECUTION.with(|execution| Self::capture(&execution.guest_writes))
    }

    /// Only a direct-mapped turn can use one contiguous physical range.
    #[inline]
    pub(crate) fn renew(&mut self, physical: std::ops::Range<u32>) -> bool {
        EXECUTION.with(|execution| {
            let state = &execution.guest_writes;
            let now = Self::capture(state);
            if now == *self {
                return false;
            }
            let since = std::mem::replace(self, now);
            let pages = physical.start as usize >> 12..(physical.end as usize).div_ceil(1 << 12);
            now.external_writers != since.external_writers
                || state.page_epochs[pages]
                    .iter()
                    .any(|page| page.get() > since.epoch)
        })
    }
}

/// Place this thread's epoch where a long run would have left it.
#[cfg(test)]
pub(crate) fn seed_guest_write_epoch(epoch: u64) {
    EXECUTION.with(|execution| execution.guest_writes.epoch.set(epoch));
}

/// Consume one post-store executable invalidation request.
///
/// Generated and interpreted runners call this only at architectural
/// instruction boundaries. A control-transfer owner deliberately waits until
/// its delay slot has completed, so invalidation cannot split the pair.
#[inline]
pub fn take_executable_write_boundary() -> bool {
    take_boundary(PostInstructionBoundaries::EXECUTABLE_WRITE)
}

/// Discard a boundary request after an external writer's owner has already
/// published the replacement executable generation.
///
/// Device DMA and RSP writeback use the same post-commit notification seam as
/// CPU stores, but execute while no translated runner is active. Their host
/// boundary processes the replacement directly; retaining the request would
/// make the next generation stop after its first instruction for a write that
/// has already been serviced.
pub fn discard_executable_write_boundary() {
    clear_boundary(PostInstructionBoundaries::EXECUTABLE_WRITE);
}

/// Record that native code whose runner checks its own words may have changed.
///
/// Closes the interleaving `a turn of image A overwrites A, or a copy during it
/// retires A -> its direct transfer enters A's runner again`. The dispatcher
/// returns to the host at the end of the turn, which applies any pending write
/// and looks the next entry up again. No instruction boundary and no scheduler
/// step is added.
pub fn request_native_image_lookup() {
    EXECUTION.with(|execution| execution.native_image_written.set(true));
}

/// Consume a [`request_native_image_lookup`]. The host does so only while no
/// translated code runs.
#[inline]
pub fn take_native_image_lookup() -> bool {
    EXECUTION.with(|execution| execution.native_image_written.replace(false))
}

/// End the slice before the next instruction when an interrupt becomes
/// deliverable or an issue-clock write changes the next timer deadline.
#[inline]
pub fn request_interrupt_window_boundary() {
    request_boundary(PostInstructionBoundaries::INTERRUPT_WINDOW);
}

/// Consume a pending interrupt-window request at an instruction boundary.
#[inline]
pub fn take_interrupt_window_boundary() -> bool {
    take_boundary(PostInstructionBoundaries::INTERRUPT_WINDOW)
}

/// Drop a request the dispatcher's own interrupt sample already covers.
#[inline]
pub fn discard_interrupt_window_boundary() {
    clear_boundary(PostInstructionBoundaries::INTERRUPT_WINDOW);
}

/// Level of the RCP interrupt output the guest CPU sees on IP2 right now.
/// The host owns MI and its delivery policy, so translated code only samples
/// it; `false` when the host does not expose RCP interrupts to the guest.
pub type RcpInterruptLine = fn() -> bool;

/// Install (or clear) the current thread's IP2 level probe, returning the
/// previous one and dropping any interrupt-window request made under it.
pub fn set_rcp_interrupt_line(probe: Option<RcpInterruptLine>) -> Option<RcpInterruptLine> {
    clear_boundary(PostInstructionBoundaries::INTERRUPT_WINDOW);
    RCP_INTERRUPT_LINE.with(|slot| slot.replace(probe))
}

/// Called after an ERET took effect, with the context it left and its target.
pub type ExceptionReturnObserver = fn(&super::RecompContext, u32);

/// Install (or clear) the current thread's ERET observer.
pub fn set_exception_return_observer(observer: Option<ExceptionReturnObserver>) {
    EXCEPTION_RETURN_OBSERVER.with(|slot| slot.set(observer));
}

#[inline]
pub(crate) fn notify_exception_return(ctx: &super::RecompContext, target: u32) {
    if let Some(observe) = EXCEPTION_RETURN_OBSERVER.with(std::cell::Cell::get) {
        observe(ctx, target);
    }
}

/// HostKernel only: whether a runnable thread outranks the running one. The
/// executor switches to it at the running thread's first checkpoint where an
/// RCP or timer interrupt is admissible; until then the guest has every
/// interrupt that could switch threads masked.
pub type HeldThreadSwitch = fn() -> bool;

/// Install (or clear) the current thread's held-switch probe, returning the
/// previous one and dropping any interrupt-window request made under it.
pub fn set_held_thread_switch(probe: Option<HeldThreadSwitch>) -> Option<HeldThreadSwitch> {
    clear_boundary(PostInstructionBoundaries::INTERRUPT_WINDOW);
    HELD_THREAD_SWITCH.with(|slot| slot.replace(probe))
}

#[inline]
pub(crate) fn thread_switch_held() -> bool {
    HELD_THREAD_SWITCH.with(|slot| slot.get().is_some_and(|probe| probe()))
}

/// The live IP2 level when an RCP interrupt-line probe is installed.
/// `None` when no host probe is active (for standalone CPU unit tests that
/// write `cop0_cause` directly).
#[inline]
pub(crate) fn live_rcp_interrupt_line_level() -> Option<bool> {
    RCP_INTERRUPT_LINE.with(|slot| slot.get().map(|probe| probe()))
}

/// The live IP2 level. Cause.IP2 in a context is a copy refreshed only at the
/// runner's interrupt sample, so a line raised since then is visible here and
/// not there.
#[inline]
pub(crate) fn rcp_interrupt_line_level() -> bool {
    live_rcp_interrupt_line_level().unwrap_or(false)
}

/// Run one modeled register store and record an interrupt-window request if
/// it takes the live RCP line from low to high (an MI_MASK unmask or an
/// MI_INTR set); the sample decides takeability. RDRAM is never an RCP
/// register and skips the probe.
#[inline]
pub(crate) fn mmio_store_with_rcp_edge<R>(vaddr: u64, write: impl FnOnce() -> R) -> R {
    if Rdram::physical_rdram_offset(vaddr).is_some() {
        return write();
    }
    let line_before = rcp_interrupt_line_level();
    let result = write();
    if !line_before && rcp_interrupt_line_level() {
        request_interrupt_window_boundary();
    }
    result
}

/// Requests an instruction boundary may owe its runner, drained together.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PostInstructionBoundaries(u8);

impl PostInstructionBoundaries {
    const EXECUTABLE_WRITE: u8 = 1;
    const INTERRUPT_WINDOW: u8 = 2;
    /// Diagnostic only; never part of a drained value.
    const WATCHED_STORE: u8 = 4;

    pub const fn executable_write(self) -> bool {
        self.0 & Self::EXECUTABLE_WRITE != 0
    }

    pub const fn interrupt_window(self) -> bool {
        self.0 & Self::INTERRUPT_WINDOW != 0
    }

    /// The interrupt-window request alone, for a caller that serves only the
    /// executable write at this boundary.
    pub const fn interrupt_window_only(self) -> Self {
        Self(self.0 & Self::INTERRUPT_WINDOW)
    }

    /// Put back requests the caller drained but cannot serve at this
    /// boundary.
    pub fn restore(self) {
        if self.0 != 0 {
            request_boundary(self.0);
        }
    }
}

/// Whether any boundary request is pending. Drains nothing.
#[inline]
pub(crate) fn post_instruction_boundaries_pending() -> bool {
    EXECUTION.with(|execution| execution.boundaries.get() != 0)
}

/// Drain every pending boundary request with one thread-local read.
#[inline]
pub fn take_post_instruction_boundaries() -> PostInstructionBoundaries {
    take_post_instruction_boundaries_after(|| StoreSite::Unattributed)
}

/// [`take_post_instruction_boundaries`] at a boundary that knows which
/// instruction just retired. `site` runs only for a store the write watch
/// is holding.
#[inline]
pub(crate) fn take_post_instruction_boundaries_after(
    site: impl FnOnce() -> StoreSite,
) -> PostInstructionBoundaries {
    let bits = EXECUTION.with(|execution| {
        let pending = &execution.boundaries;
        let bits = pending.get();
        if bits != 0 {
            pending.set(0);
        }
        bits
    });
    if bits & PostInstructionBoundaries::WATCHED_STORE != 0 {
        super::write_watch::release_held_store(site());
    }
    PostInstructionBoundaries(bits & !PostInstructionBoundaries::WATCHED_STORE)
}

pub(super) fn request_watched_store_boundary() {
    request_boundary(PostInstructionBoundaries::WATCHED_STORE);
}

/// Report a held watched store, if there is one, as made at `site`.
pub(crate) fn release_watched_store_boundary(site: StoreSite) {
    if take_boundary(PostInstructionBoundaries::WATCHED_STORE) {
        super::write_watch::release_held_store(site);
    }
}

pub(super) fn clear_watched_store_boundary() {
    clear_boundary(PostInstructionBoundaries::WATCHED_STORE);
}

#[inline]
fn take_boundary(bit: u8) -> bool {
    EXECUTION.with(|execution| {
        let pending = &execution.boundaries;
        let bits = pending.get();
        if bits & bit == 0 {
            return false;
        }
        pending.set(bits & !bit);
        true
    })
}

#[inline]
fn request_boundary(bit: u8) {
    EXECUTION.with(|execution| execution.boundaries.set(execution.boundaries.get() | bit));
}

#[inline]
fn clear_boundary(bit: u8) {
    EXECUTION.with(|execution| execution.boundaries.set(execution.boundaries.get() & !bit));
}

/// Install the host's unsupported-instruction evidence sink. The translated
/// lane remains independently usable: without a sink, the same named panic
/// still fires.
pub fn set_unsupported_observer(
    observer: Option<UnsupportedObserver>,
) -> Option<UnsupportedObserver> {
    UNSUPPORTED_OBSERVER.with(|slot| slot.replace(observer))
}

/// Install the current thread's translated-function entry observer.
pub fn set_function_entry_observer(
    observer: Option<FunctionEntryObserver>,
) -> Option<FunctionEntryObserver> {
    FUNCTION_ENTRY_OBSERVER.with(|slot| slot.replace(observer))
}

/// Record entry into one emitted whole-function body. Generated code places
/// this call before initializing its local dispatch PC, so direct calls,
/// lookup-resolved calls, tail calls, and root entry share one boundary.
#[inline]
pub fn notify_function_entry(identity: TranslatedFunctionIdentity) {
    FUNCTION_ENTRY_OBSERVER.with(|slot| {
        if let Some(observer) = slot.get() {
            observer(identity);
        }
    });
}

/// Record and preserve the loud endpoint for unsupported translated CPU
/// behavior. Generated bodies use this instead of open-coded panics so the
/// fixed-cycle journal cannot miss an early abort.
#[cold]
#[inline(never)]
pub fn trap_unsupported(context: impl Into<String>) -> ! {
    let context = context.into();
    UNSUPPORTED_OBSERVER.with(|slot| {
        if let Some(observer) = slot.get() {
            observer(&context);
        }
    });
    panic!("{context}")
}

#[inline]
fn dispatch_write_observers(
    write_observer: Option<WriteObserver>,
    boundary_observer: Option<GuestWriteBoundaryObserver>,
    event: GuestWriteEvent,
) {
    if let Some(observer) = write_observer {
        observer(event);
    }
    if let Some(observer) = boundary_observer {
        if observer(event) == GuestWriteBoundary::ExecutableChanged {
            // Closes the exact interleaving `generation-A store commits -> A
            // executes a later translated instruction -> host retires A`.
            // The runner consumes this only after the current instruction, or
            // after the complete branch/delay pair when the store is its slot.
            request_boundary(PostInstructionBoundaries::EXECUTABLE_WRITE);
        }
    }
}

/// Fast post-commit path for an aligned 1/2/4/8-byte CPU store inside physical
/// RDRAM (`offset < RDRAM_LEN`), which cannot span two 4 KiB pages.
#[inline]
fn notify_cpu_instruction_store_aligned(offset: u32, len: u32) {
    let (write_observer, boundary_observer) = EXECUTION.with(|execution| {
        let state = &execution.guest_writes;
        state.mark_single_page(offset);
        (
            state.write_observer.get(),
            state.boundary_observer_for(offset, len),
        )
    });
    if write_observer.is_some() || boundary_observer.is_some() {
        dispatch_write_observers(
            write_observer,
            boundary_observer,
            GuestWriteEvent::Range {
                channel: WriterChannel::CpuInstructionStore,
                physical_offset: offset,
                len,
            },
        );
    }
}

/// Common post-commit implementation. It stays private so external producers
/// must choose one of the exact channel-specific gateways below.
#[inline]
fn notify_attributed_guest_write(channel: WriterChannel, offset: u32, len: u32) {
    if len != 0 {
        let (write_observer, boundary_observer) = EXECUTION.with(|execution| {
            let state = &execution.guest_writes;
            state.mark_pages(offset, len);
            (
                state.write_observer.get(),
                state.boundary_observer_for(offset, len),
            )
        });
        if matches!(
            channel,
            WriterChannel::PiDma | WriterChannel::SiDma | WriterChannel::SpDma
        ) {
            crate::run_evidence::dma_write(offset, len);
        }
        if channel != WriterChannel::CpuInstructionStore && write_watch_armed() {
            super::write_watch::external_write(channel, offset, len);
        }
        if write_observer.is_some() || boundary_observer.is_some() {
            dispatch_write_observers(
                write_observer,
                boundary_observer,
                GuestWriteEvent::Range {
                    channel,
                    physical_offset: offset,
                    len,
                },
            );
        }
    }
}

/// Report a generated-C or other externally adapted CPU instruction store.
#[inline]
pub fn notify_cpu_instruction_store(offset: u32, len: u32) {
    notify_attributed_guest_write(WriterChannel::CpuInstructionStore, offset, len);
}

pub fn notify_pi_dma_write(offset: u32, len: u32) {
    notify_attributed_guest_write(WriterChannel::PiDma, offset, len);
}

pub fn notify_si_dma_write(offset: u32, len: u32) {
    notify_attributed_guest_write(WriterChannel::SiDma, offset, len);
}

pub fn notify_sp_dma_write(offset: u32, len: u32) {
    notify_attributed_guest_write(WriterChannel::SpDma, offset, len);
}

pub fn notify_rsp_execution_or_hle_writeback(offset: u32, len: u32) {
    notify_attributed_guest_write(WriterChannel::RspExecutionOrHleWriteback, offset, len);
}

pub fn notify_rdp_renderer_write(offset: u32, len: u32) {
    notify_attributed_guest_write(WriterChannel::RdpRenderer, offset, len);
}

pub fn notify_host_abi_write(offset: u32, len: u32) {
    notify_attributed_guest_write(WriterChannel::HostAbi, offset, len);
}

pub fn notify_bootstrap_or_import_write(offset: u32, len: u32) {
    notify_attributed_guest_write(WriterChannel::BootstrapOrImport, offset, len);
}

pub(crate) fn c_store_allowed() -> bool {
    WATCH_FAST.load(std::sync::atomic::Ordering::Relaxed) == WATCH_DISABLED
}

#[inline]
pub(crate) fn publish_c_store_in(
    execution: &ExecutionState,
    offset: u32,
    width: u32,
    value: u32,
) {
    let state = &execution.guest_writes;
    state.mark_single_page(offset);
    let write_observer = state.write_observer.get();
    let boundary_observer = state.boundary_observer_for(offset, width);
    if write_observer.is_some() || boundary_observer.is_some() {
        let event = if width == 2 {
            GuestWriteEvent::NonRdpWrite16 {
                channel: WriterChannel::CpuInstructionStore,
                logical_offset: offset,
                value: value as u16,
            }
        } else {
            GuestWriteEvent::Range {
                channel: WriterChannel::CpuInstructionStore,
                physical_offset: offset,
                len: width,
            }
        };
        dispatch_write_observers(write_observer, boundary_observer, event);
    }
}

/// Notify one aligned CPU halfword store after the visible bytes commit.
#[inline]
fn notify_cpu_instruction_store16(logical_offset: u32, value: u16) {
    let (write_observer, boundary_observer) = EXECUTION.with(|execution| {
        let state = &execution.guest_writes;
        state.mark_single_page(logical_offset);
        (
            state.write_observer.get(),
            state.boundary_observer_for(logical_offset, 2),
        )
    });
    if write_observer.is_some() || boundary_observer.is_some() {
        dispatch_write_observers(
            write_observer,
            boundary_observer,
            GuestWriteEvent::NonRdpWrite16 {
                channel: WriterChannel::CpuInstructionStore,
                logical_offset,
                value,
            },
        );
    }
}

/// Yield the active emulated thread at an unconditional branch-to-self.
pub fn pause_self() {
    HOST_PAUSE.with(|slot| {
        slot.get()
            .unwrap_or_else(|| panic!("pause_self: rs host installed no coroutine-yield adapter"))(
        )
    });
}

/// Resolve `vram` through the current thread's host-function resolver.
#[inline]
pub fn resolve_host_function(vram: u32) -> Option<RecompFunc> {
    HOST_LOOKUP.with(|slot| slot.get().and_then(|resolver| resolver(vram)))
}

/// Invoke a statically-known recompiled target unless the host resolver overrides
/// its vram. This is the direct-JAL counterpart of generated `lookup(vram)`:
/// libultra functions whose bodies contain no privileged instruction still
/// must enter the executor-backed host shim rather than bypassing it merely
/// because the Rust recompiler could translate their machine code.
#[inline]
pub fn call_host_or_recompiled(
    vram: u32,
    recompiled: RecompFunc,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
) {
    resolve_host_function(vram).unwrap_or(recompiled)(ctx, mem);
}

/// Whether RDRAM storage, which keeps each guest word in native byte lanes,
/// holds exactly `words`.
#[inline]
pub fn storage_holds_words(storage: &[u8], words: &[u32]) -> bool {
    /// Compared without a branch, so that the compiler can use vectors.
    const RUN: usize = 16;
    storage.len() == 4 * words.len()
        && storage
            .chunks(4 * RUN)
            .zip(words.chunks(RUN))
            .all(|(storage, words)| {
                storage
                    .chunks_exact(4)
                    .zip(words)
                    .fold(0, |differs, (live, &word)| {
                        differs | (u32::from_ne_bytes(live.try_into().unwrap()) ^ word)
                    })
                    == 0
            })
}

impl<'a> Rdram<'a> {
    /// Wrap a byte buffer as rdram. The buffer should be [`RDRAM_LEN`] bytes;
    /// shorter buffers simply make more addresses fall out of bounds (a loud
    /// panic on access) rather than corrupting host memory.
    pub fn new(mem: &'a mut [u8]) -> Self {
        RdramOwner::assert_publisher(mem.as_ptr());
        note_external_rdram_writer();
        Rdram {
            mem,
            #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
            id: RdramViewId::next(),
            _not_send: std::marker::PhantomData,
        }
    }

    /// `None` for a page outside RDRAM, whose bytes no epoch tracks.
    #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
    #[inline(always)]
    pub(crate) fn code_page_stamp_with(
        &self,
        execution: &ExecutionState,
        physical: u32,
    ) -> Option<CodePageStamp> {
        let state = &execution.guest_writes;
        Some(CodePageStamp {
            view: self.id,
            page_epoch: state.page_epochs.get(physical as usize >> 12)?.get(),
            external_writers: state.external_writers.get(),
        })
    }

    #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
    #[inline]
    pub fn code_page_stamp(&self, physical: u32) -> Option<CodePageStamp> {
        EXECUTION.with(|execution| self.code_page_stamp_with(execution, physical))
    }

    /// C stores publish to the same page journal before the next instruction.
    pub(crate) fn c_turn_storage(&mut self) -> &mut [u8] {
        self.mem
    }

    /// Borrow the shared backing allocation at the runtime ABI seam. Normal
    /// emitted code has no reason to use this; fn64's rs-lane host adapters use
    /// it to call the existing, audited `*_recomp` marshalling layer without
    /// allocating or copying a second RDRAM image.
    ///
    /// # This is an UNATTRIBUTED write path
    ///
    /// Every normal guest store goes through [`Self::store_w`]/`store_h`/
    /// `store_b`, which call `notify_cpu_instruction_store` and so declare
    /// themselves to the canonical mutation journal. Bytes written through this
    /// slice declare nothing. If they land in a watched executable range, the
    /// next dispatch fails as "unjournaled executable mutation" -- correctly,
    /// but by then the writer is gone and the panic names only the address.
    ///
    /// It is `#[doc(hidden)]` rather than removed because exactly one caller
    /// genuinely needs a raw pointer: `recompiled::runners`' FR-stable C shim
    /// adapter, which hands it to the audited `*_recomp` layer that does its
    /// own attribution. It is not a general-purpose accessor, and new callers
    /// should use [`Self::store_w`] or the transacted host-memory API in
    /// `fn64_abi` instead.
    #[doc(hidden)]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        note_external_rdram_writer();
        self.mem
    }

    /// Borrow the backing allocation for reading.
    ///
    /// The shared counterpart to [`Self::as_mut_slice`], for callers that only
    /// need to read. The canonical mutation journal wants this: it snapshots
    /// the watched region at every dispatch boundary, and going through a
    /// per-byte closure costs a bounds check and a lane XOR per byte over a
    /// 1 MiB region.
    pub fn as_slice(&self) -> &[u8] {
        self.mem
    }

    /// Snapshot one physical RDRAM interval in guest byte order.
    ///
    /// Canonical executable-image reconciliation uses this read-only API so
    /// the ABI owner never needs another mutable slice or raw pointer merely
    /// to prove that no unjournaled writer changed a precompiled backing.
    pub fn copy_physical_bytes(&self, physical_start: u32, byte_len: u32) -> Vec<u8> {
        let physical_end = physical_start
            .checked_add(byte_len)
            .unwrap_or_else(|| panic!("physical RDRAM snapshot range overflow"));
        assert!(
            physical_end <= RDRAM_LEN as u32,
            "physical RDRAM snapshot [{physical_start:#010x}, {physical_end:#010x}) exceeds {RDRAM_LEN:#x} bytes"
        );
        (physical_start..physical_end)
            .map(|physical| self.load_physical_bu(physical))
            .collect()
    }

    /// Snapshot one 4 KiB physical RDRAM page in canonical big-endian guest
    /// byte order without heap allocation. Returns `false` if `physical_page`
    /// is not 4 KiB-aligned or lies beyond this view's backing slice.
    pub fn copy_physical_page_into(&self, physical_page: u32, dst: &mut [u8; 4096]) -> bool {
        if !physical_page.is_multiple_of(4096) {
            return false;
        }
        let Some(start) = usize::try_from(physical_page).ok() else {
            return false;
        };
        let Some(end) = start.checked_add(4096) else {
            return false;
        };
        let Some(src) = self.mem.get(start..end) else {
            return false;
        };
        for (src_word, dst_word) in src.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
            let word = u32::from_ne_bytes(src_word.try_into().unwrap());
            dst_word.copy_from_slice(&word.to_be_bytes());
        }
        true
    }

    /// Translate a canonical KSEG0/KSEG1 address to its generated-code backing
    /// offset. Physical RDRAM aliases share the low 29-bit device prefix;
    /// non-RDRAM direct windows retain N64Recomp's sparse `address - KSEG0`
    /// layout. Modeled RCP/PIF words are excluded because their installed hook
    /// is the sole device authority.
    #[inline]
    pub(super) fn direct_storage_offset(vaddr: u64) -> Option<usize> {
        if Self::is_rcp_mmio(vaddr) {
            return None;
        }

        let upper = vaddr >> 32;
        let low = vaddr as u32;
        let canonical_32 = upper == 0 || upper == u32::MAX as u64;
        let direct_segment = (0x8000_0000..0xc000_0000).contains(&low);
        if !canonical_32 || !direct_segment {
            return None;
        }

        let physical = low & 0x1fff_ffff;
        Some(if physical < RDRAM_LEN as u32 {
            physical as usize
        } else {
            low.wrapping_sub(0x8000_0000) as usize
        })
    }

    #[inline]
    fn backing_offset(vaddr: u64) -> usize {
        if let Some(offset) = Self::direct_storage_offset(vaddr) {
            return offset;
        }
        let physical = (vaddr as u32) & 0x1fff_ffff;
        let reason = if Self::is_rcp_mmio(vaddr) {
            "modeled word-only device access was not consumed by the installed hook"
        } else {
            "only zero- or sign-extended KSEG0/KSEG1 are modeled"
        };
        trap_unsupported(format!(
            "Rdram: unsupported mapped address {vaddr:#018x} resolves to physical {physical:#x}; {reason}"
        ))
    }

    /// Resolve a KSEG0/KSEG1 address in SP memory's 256 KiB decode window
    /// to its canonical uncached DMEM/IMEM address.
    ///
    /// SP DMEM/IMEM (public `rcp.h` `SP_DMEM_START`..`SP_IMEM_END`,
    /// physical `0x0400_0000..0x0400_2000`) repeat every 8 KiB up to
    /// `0x0404_0000`: ISC ares `n64/rsp/io.cpp` `RSP::readWord`/`writeWord`
    /// route every `address <= 0x0403'ffff` to DMEM or IMEM by
    /// `address & 0x1000`. A cached (KSEG0) access is architecturally legal:
    /// the VR4300 fills or writes back a data-cache line over SysAD. fn64
    /// models no data cache, so the cached alias reaches the same device
    /// bytes, the policy RDRAM aliases already follow. Cached RCP *register*
    /// access is not aliased: a line fill there has no modeled device meaning
    /// and stays a loud unbacked fault.
    #[inline]
    fn sp_memory_alias(vaddr: u64) -> Option<SpMemoryAlias> {
        let upper = vaddr >> 32;
        let low = vaddr as u32;
        let canonical_32 = upper == 0 || upper == u32::MAX as u64;
        let physical = low & 0x1fff_ffff;
        if !canonical_32 || !(0x0400_0000..0x0404_0000).contains(&physical) {
            return None;
        }
        let caching = match low {
            0x8000_0000..0xa000_0000 => SpMemoryCaching::Cached,
            0xa000_0000..0xc000_0000 => SpMemoryCaching::Uncached,
            _ => return None,
        };
        Some(SpMemoryAlias {
            canonical: (vaddr & !0xffff_ffff) | u64::from(0xa400_0000 | (physical & 0x1fff)),
            caching,
        })
    }

    #[inline]
    fn read_mmio_word(vaddr: u64) -> Option<u32> {
        let vaddr = Self::sp_memory_alias(vaddr).map_or(vaddr, |alias| alias.canonical);
        if !Self::may_be_mmio(vaddr) {
            return None;
        }
        let read = MMIO_READ.with(std::cell::Cell::get)?;
        let word = read(vaddr);
        if !MMIO_HOOKS_SELF_REPORTING.get() {
            note_external_rdram_writer();
        }
        word
    }

    /// Cheap rejection for addresses no MMIO window can claim.
    ///
    /// `try_load_w` and friends consult MMIO BEFORE the backed-memory fast
    /// path, because a device register must win over stale RDRAM. That
    /// ordering is correct, but it meant every ordinary guest word load walked
    /// the whole window chain -- PIF, cartridge, device, RCP interrupt -- and
    /// took the host lock, only to be rejected.
    ///
    /// Sampling the block runner put **98.5% of total runtime** in
    /// `read_raw_mmio_word` (5877 of 5965 samples) for exactly this reason. An
    /// address histogram then showed the callers were KSEG0 RDRAM addresses
    /// like `0x800771fc`, each seen a handful of times -- not a hot register,
    /// just ordinary memory paying MMIO dispatch on every access.
    ///
    /// Every real N64 MMIO window lives in KSEG1 (`0xA0000000..0xC0000000`),
    /// which is uncached precisely because it is device space. Testing the
    /// segment first keeps the MMIO-before-memory ordering intact while making
    /// the common case two compares.
    /// Fast-reject canonical KSEG0/KSEG1 RDRAM (`physical < RDRAM_LEN`), which
    /// can never alias an MMIO or peripheral window, while routing all higher
    /// KSEG0/KSEG1 physical windows (RCP MMIO, PI domains, PIF RAM, unpopulated
    /// RDRAM slots) through the installed MMIO hook.
    #[inline(always)]
    fn may_be_mmio(vaddr: u64) -> bool {
        let low = vaddr as u32;
        if vaddr & !0xffff_ffff == XKPHYS_UNCACHED {
            return ABOVE_KSEG1.contains(&low);
        }
        (0x8000_0000..0xC000_0000).contains(&low) && (low & 0x1FFF_FFFF) >= RDRAM_LEN as u32
    }

    #[inline]
    fn write_mmio_word(vaddr: u64, value: u32) -> bool {
        // Canonical KSEG0/KSEG1 RDRAM (`physical < RDRAM_LEN`) is never an MMIO
        // register; fast-rejecting it avoids a TLS lookup and indirect MMIO hook
        // call on every guest store while preserving both KSEG0 and KSEG1 PIF RAM
        // (`0x1FC0_07C0..0x1FC0_0800`) and all RCP device windows.
        if Self::physical_rdram_offset(vaddr).is_some() {
            return false;
        }
        let vaddr = Self::sp_memory_alias(vaddr).map_or(vaddr, |alias| alias.canonical);
        let Some(write) = MMIO_WRITE.with(std::cell::Cell::get) else {
            return false;
        };
        let consumed = mmio_store_with_rcp_edge(vaddr, || write(vaddr, value));
        if !MMIO_HOOKS_SELF_REPORTING.get() {
            note_external_rdram_writer();
        }
        consumed
    }

    #[inline]
    fn load_backed_word(&self, vaddr: u64) -> i32 {
        let p = Self::backing_offset(vaddr);
        i32::from_ne_bytes(self.mem[p..p + 4].try_into().unwrap())
    }

    #[inline]
    fn repeat_store(&mut self, vaddr: u64, pattern: u64) -> bool {
        if vaddr & (1 << 29) == 0 || MMIO_WRITE.get().is_none() {
            return false;
        }
        let Some(start) = Self::physical_rdram_offset(vaddr) else {
            return false;
        };
        self.repeat_physical(start, pattern)
    }

    #[inline]
    fn repeat_physical(&mut self, start: u32, pattern: u64) -> bool {
        let Some(length) = MI_REPEAT.get().and_then(|take| take()) else {
            return false;
        };
        // The byte limit counts from the aligned doubleword. The MI burst
        // wraps within a 2 KiB row. Use the cached alias to avoid reentry
        // while preserving the ordinary store observers (ambiguity 53).
        let bytes = pattern.to_be_bytes();
        let end = (start & !7) + u32::from(length);
        for i in start..end {
            let offset = (start & !0x7ff) | (i & 0x7ff);
            self.store_b(
                RDRAM_VBASE + u64::from(offset),
                u32::from(bytes[(i & 7) as usize]),
            );
        }
        true
    }

    #[inline]
    fn repeat_word(&mut self, vaddr: u64, word: u32) -> bool {
        self.repeat_store(vaddr, (u64::from(word) << 32) | u64::from(word))
    }

    #[inline]
    fn store_backed_word(&mut self, vaddr: u64, value: u32, written: WrittenBytes) {
        if written == WrittenBytes::WORD && self.repeat_word(vaddr, value) {
            return;
        }
        if let Some(offset) = Self::physical_rdram_offset(vaddr) {
            pre_store_guest_write(self.mem, offset + written.skip, written.len);
        }
        let p = Self::backing_offset(vaddr);
        self.mem[p..p + 4].copy_from_slice(&value.to_ne_bytes());
        if let Some(offset) = Self::physical_rdram_offset(vaddr) {
            watch_guest_store(
                self.mem,
                offset + written.skip,
                written.len,
                u64::from(value),
                "store_backed_word",
            );
            notify_cpu_instruction_store(offset, 4);
        }
    }

    /// Canonical physical RDRAM offset for cached or uncached CPU aliases.
    /// Only the direct segments are accepted: masking KUSEG would silently
    /// add unsupported TLB behavior. Device/renderer observations are named
    /// in the same physical RDRAM space as the visible backing bytes.
    #[inline]
    pub(super) fn physical_rdram_offset(vaddr: u64) -> Option<u32> {
        let upper = vaddr >> 32;
        let low = vaddr as u32;
        let canonical_32 = upper == 0 || upper == u32::MAX as u64;
        let direct_segment = (0x8000_0000..0xc000_0000).contains(&low);
        let physical = low & 0x1fff_ffff;
        (canonical_32 && direct_segment && physical < RDRAM_LEN as u32).then_some(physical)
    }

    #[inline]
    fn notify_translated_rdram_read(vaddr: u64, len: u32) {
        if let Some(offset) = Self::physical_rdram_offset(vaddr) {
            if let Some(observer) = with_execution(|execution| execution.read_observer.get()) {
                observer(GuestReadEvent {
                    physical_offset: offset,
                    len,
                });
            }
        }
    }

    /// Generated-C's proxy exposes RCP registers and PIF RAM through the
    /// RCP's 32-bit SysAD word transaction. Subword CPU reads select the
    /// addressed big-endian lane from that word; subword writes shift the
    /// register into that lane and send the whole word. Keep the typed
    /// lane on that identical boundary instead of falling through to sparse
    /// host storage.
    #[inline]
    fn is_rcp_mmio(vaddr: u64) -> bool {
        let upper = vaddr >> 32;
        let low = vaddr as u32;
        let canonical_32 = upper == 0 || upper == u32::MAX as u64;
        if canonical_32 && (0xa400_0000..0xa490_0000).contains(&low) {
            return true;
        }
        if Self::sp_memory_alias(vaddr).is_some() {
            return true;
        }
        let physical = low & 0x1fff_ffff;
        canonical_32
            && (0x8000_0000..0xc000_0000).contains(&low)
            && (0x1fc0_07c0..0x1fc0_0800).contains(&physical)
    }

    /// RDRAM and its registers. The rest of the RCP's bus moves one word at a
    /// time (`docs/HARDWARE-AMBIGUITY.md`, entry 39).
    fn is_rdram_bus(vaddr: u64) -> bool {
        let low = vaddr as u32;
        matches!(vaddr >> 32, 0 | 0xffff_ffff)
            && (0x8000_0000..0xc000_0000).contains(&low)
            && low & 0x1fff_ffff < 0x0400_0000
    }

    /// Unpopulated RDRAM (`0x0080_0000..0x03F0_0000`) and Rambus RDRAM chip
    /// configuration registers (`0x03F0_0000..=0x03FF_FFFF`) above installed
    /// 8 MiB RDRAM. Must be checked ahead of sparse host backing so live
    /// sparse allocations covering `0x03F0_0000..=0x03FF_FFFF` route merge
    /// stores directly to the MMIO register/bus hooks without reading or
    /// merging sparse backing bytes.
    #[inline]
    fn is_non_ram_rdram_bus(vaddr: u64) -> bool {
        let low = vaddr as u32;
        let physical = low & 0x1fff_ffff;
        matches!(vaddr >> 32, 0 | 0xffff_ffff)
            && (0x8000_0000..0xc000_0000).contains(&low)
            && (RDRAM_LEN as u32..0x0400_0000).contains(&physical)
    }

    #[inline]
    fn write_bus_wl(vaddr: u64, val: u64) -> bool {
        let address = vaddr & !3;
        let shift = (vaddr & 3) * 8;
        let word = (val >> shift) as u32;
        if Self::sp_memory_alias(address).is_some() {
            return Self::write_bus_lanes(address, word, u32::MAX >> shift);
        }
        Self::is_non_ram_rdram_bus(address) && Self::write_mmio_word(address, word)
    }

    #[inline]
    fn write_bus_wr(vaddr: u64, val: u32) -> bool {
        let address = vaddr & !3;
        let shift = 24 - (vaddr & 3) * 8;
        let word = val << shift;
        if Self::sp_memory_alias(address).is_some() {
            return Self::write_bus_lanes(address, word, u32::MAX << shift);
        }
        Self::is_non_ram_rdram_bus(address) && Self::write_mmio_word(address, word)
    }

    #[inline]
    fn write_rdram_bus_dl(vaddr: u64, val: u64) -> bool {
        let dword_addr = vaddr & !0x7;
        if !Self::is_non_ram_rdram_bus(dword_addr) {
            return false;
        }
        let misalign = (vaddr & 0x7) as u32;
        match misalign {
            0 => Self::write_mmio_dword(dword_addr, val),
            1..=3 => {
                Self::write_mmio_word(dword_addr, (val >> (32 + misalign * 8)) as u32)
                    && Self::write_mmio_word(dword_addr + 4, (val >> (misalign * 8)) as u32)
            }
            4 => Self::write_mmio_word(dword_addr + 4, (val >> 32) as u32),
            _ => Self::write_mmio_word(dword_addr + 4, (val >> (misalign * 8)) as u32),
        }
    }

    #[inline]
    fn write_rdram_bus_dr(vaddr: u64, val: u64) -> bool {
        let dword_addr = vaddr & !0x7;
        if !Self::is_non_ram_rdram_bus(dword_addr) {
            return false;
        }
        let misalign = (vaddr & 0x7) as u32;
        match misalign {
            7 => Self::write_mmio_dword(dword_addr, val),
            0..=3 => Self::write_mmio_word(dword_addr, (val as u32) << (24 - misalign * 8)),
            _ => {
                Self::write_mmio_word(dword_addr, (val >> ((misalign - 3) * 8)) as u32)
                    && Self::write_mmio_word(
                        dword_addr + 4,
                        (val as u32) << (24 - (misalign - 4) * 8),
                    )
            }
        }
    }

    fn read_rdram_bus_word(vaddr: u64) -> Option<u32> {
        Self::is_rdram_bus(vaddr)
            .then(|| Self::read_mmio_word(vaddr))
            .flatten()
    }

    fn read_rdram_bus_dword(vaddr: u64) -> Option<u64> {
        let high = Self::read_rdram_bus_word(vaddr)?;
        let low = Self::read_rdram_bus_word(vaddr + 4)?;
        Some(u64::from(high) << 32 | u64::from(low))
    }

    /// Store a doubleword to a device, which takes the first word on the bus: the
    /// upper one. RDRAM registers take both. No device is behind the data cache.
    fn write_mmio_dword(vaddr: u64, value: u64) -> bool {
        let both = Self::is_rdram_bus(vaddr);
        let uncached = (0xa000_0000..0xc000_0000).contains(&(vaddr as u32))
            || vaddr & !0xffff_ffff == XKPHYS_UNCACHED;
        (both || uncached)
            && Self::write_mmio_word(vaddr, (value >> 32) as u32)
            && (!both || Self::write_mmio_word(vaddr + 4, value as u32))
    }

    #[inline]
    fn reject_unsupported_mmio_width(vaddr: u64, width: u32, is_write: bool) {
        if Self::is_rcp_mmio(vaddr) {
            let operation = if is_write { "write" } else { "read" };
            trap_unsupported(format!(
                "Rdram: raw MMIO {operation} at {vaddr:#018x} used unsupported {width}-byte access; the RCP SysAD boundary models byte, halfword, and word transactions"
            ));
        }
    }

    /// The address the RCP takes for a byte or halfword access. It ignores the
    /// size and answers with a word: the aligned one everywhere but on the PI
    /// bus, whose two halfword cycles start at the CPU's own address. The CPU
    /// still picks its lane as if the word were aligned, so a cartridge LH at
    /// offset 2 gets the halfword at 4 (n64brew "Memory map", "Physical Memory
    /// Map accesses"; n64-systemtest `cart: Read16` and `cart: Read8`).
    #[inline]
    fn lane_word_address(vaddr: u64) -> u64 {
        let low = vaddr as u32;
        let direct = matches!(vaddr >> 32, 0 | 0xffff_ffff)
            && (0x8000_0000..0xc000_0000).contains(&low)
            && PI_BUS.contains(&(low & 0x1fff_ffff))
            && !PIF_BUS.contains(&(low & 0x1fff_ffff));
        let above_kseg1 = vaddr & !0xffff_ffff == XKPHYS_UNCACHED && ABOVE_KSEG1.contains(&low);
        if direct || above_kseg1 {
            vaddr & !1
        } else {
            vaddr & !3
        }
    }

    #[inline]
    fn read_mmio_lane(vaddr: u64, width: u32) -> Option<u32> {
        let word = Self::read_mmio_word(Self::lane_word_address(vaddr))?;
        let shift = match width {
            1 => 24 - ((vaddr as u32 & 3) * 8),
            2 => 16 - ((vaddr as u32 & 2) * 8),
            _ => return None,
        };
        let mask = if width == 1 { 0xff } else { 0xffff };
        Some((word >> shift) & mask)
    }

    #[inline]
    fn lane_shift(vaddr: u64, width: u32) -> u32 {
        match width {
            1 => 24 - ((vaddr as u32 & 3) * 8),
            2 => 16 - ((vaddr as u32 & 2) * 8),
            _ => unreachable!("expected SB or SH"),
        }
    }

    /// An uncached SB or SH puts the register on the bus, shifted so that its
    /// low byte or halfword is in the addressed lane. The RCP ignores the size
    /// and takes the whole word: register bits above the lane, zeros below it
    /// (n64brew "Memory map"; n64-systemtest `spmem: SB`, `pifram: SB`). A
    /// cached SP-memory store instead merges into its data-cache line, whose
    /// writeback carries the untouched bytes, so that alias merges into the
    /// current word.
    #[inline]
    fn write_mmio_lane(vaddr: u64, width: u32, rt: u32) -> bool {
        let shift = Self::lane_shift(vaddr, width);
        let mask = (if width == 1 { 0xff } else { 0xffff }) << shift;
        Self::write_bus_lanes(Self::lane_word_address(vaddr), rt << shift, mask)
    }

    /// SysAD carries a whole shifted word. Only a cached SP line merges the
    /// selected lanes before writeback (n64-systemtest spmem and MI repeat).
    fn write_bus_lanes(address: u64, word: u32, mask: u32) -> bool {
        if mask != u32::MAX && Self::sp_memory_alias(address)
            .is_some_and(|alias| alias.caching == SpMemoryCaching::Cached)
        {
            let Some(current) = Self::read_mmio_word(address) else {
                return false;
            };
            return Self::write_mmio_word(address, (current & !mask) | (word & mask));
        }
        Self::write_mmio_word(address, word)
    }

    /// Effective virtual address of a `off(base)` operand: full-width MIPS III
    /// addition of the 64-bit base and sign-extended 16-bit offset.
    #[inline]
    pub fn eff_addr(base_val: u64, off: i16) -> u64 {
        base_val.wrapping_add(off as i64 as u64)
    }

    // --- Aligned loads ---

    #[cold]
    #[inline(never)]
    fn load_w_slow(&self, vaddr: u64) -> i32 {
        assert_eq!(vaddr & 3, 0, "unaligned LW at {vaddr:#018x}");
        if let Some(value) = Self::read_mmio_word(vaddr) {
            return value as i32;
        }
        self.load_backed_word(vaddr)
    }

    /// Load a sign-extended word. Returns the `i32` the caller sign-extends
    /// into a GPR.
    ///
    /// Perf: fast-path sign-extended KSEG0 physical RDRAM (`RDRAM_VBASE..+RDRAM_LEN`),
    /// which is disjoint from all MMIO windows (`0xA000_0000..0xC000_0000` and PIF),
    /// and outline all non-KSEG0/MMIO/fault paths as cold so callers inline the
    /// common load without spilling registers.
    #[inline(always)]
    pub fn load_w(&self, vaddr: u64) -> i32 {
        let off = vaddr.wrapping_sub(RDRAM_VBASE);
        if (off & 3) == 0 && off < RDRAM_LEN as u64 {
            let p = off as usize;
            if let Some(bytes) = self.mem.get(p..p + 4) {
                return i32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            }
        }
        self.load_w_slow(vaddr)
    }

    /// The instruction word at a physical RDRAM address, read with no MMIO
    /// hook and no trap; `None` when unaligned or outside backed RDRAM.
    pub fn physical_rdram_word(&self, physical: u32) -> Option<u32> {
        if physical & 3 != 0 || physical as usize >= RDRAM_LEN {
            return None;
        }
        let p = physical as usize;
        let bytes = self.mem.get(p..p + 4)?;
        Some(u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    #[cold]
    #[inline(never)]
    fn load_h_slow(&self, vaddr: u64) -> i16 {
        assert_eq!(vaddr & 1, 0, "unaligned LH at {vaddr:#018x}");
        if let Some(value) = Self::read_mmio_lane(vaddr, 2) {
            return value as i16;
        }
        let p = Self::backing_offset(vaddr) ^ 2;
        i16::from_ne_bytes(self.mem[p..p + 2].try_into().unwrap())
    }

    /// Load a sign-extended halfword (byte offset XOR 2).
    #[inline(always)]
    pub fn load_h(&self, vaddr: u64) -> i16 {
        let off = vaddr.wrapping_sub(RDRAM_VBASE);
        if (off & 1) == 0 && off < RDRAM_LEN as u64 {
            let p = (off as usize) ^ 2;
            if let Some(bytes) = self.mem.get(p..p + 2) {
                return i16::from_ne_bytes([bytes[0], bytes[1]]);
            }
        }
        self.load_h_slow(vaddr)
    }

    /// Load a zero-extended halfword (byte offset XOR 2).
    #[inline(always)]
    pub fn load_hu(&self, vaddr: u64) -> u16 {
        self.load_h(vaddr) as u16
    }

    #[cold]
    #[inline(never)]
    fn load_b_slow(&self, vaddr: u64) -> i8 {
        if let Some(value) = Self::read_mmio_lane(vaddr, 1) {
            return value as i8;
        }
        let p = Self::backing_offset(vaddr) ^ 3;
        self.mem[p] as i8
    }

    /// Load a sign-extended byte (byte offset XOR 3).
    #[inline(always)]
    pub fn load_b(&self, vaddr: u64) -> i8 {
        let off = vaddr.wrapping_sub(RDRAM_VBASE);
        if off < RDRAM_LEN as u64 {
            let p = (off as usize) ^ 3;
            if let Some(&byte) = self.mem.get(p) {
                return byte as i8;
            }
        }
        self.load_b_slow(vaddr)
    }

    #[cold]
    #[inline(never)]
    fn load_bu_slow(&self, vaddr: u64) -> u8 {
        if let Some(value) = Self::read_mmio_lane(vaddr, 1) {
            return value as u8;
        }
        let p = Self::backing_offset(vaddr) ^ 3;
        self.mem[p]
    }

    /// Load a zero-extended byte (byte offset XOR 3).
    #[inline(always)]
    pub fn load_bu(&self, vaddr: u64) -> u8 {
        let off = vaddr.wrapping_sub(RDRAM_VBASE);
        if off < RDRAM_LEN as u64 {
            let p = (off as usize) ^ 3;
            if let Some(&byte) = self.mem.get(p) {
                return byte;
            }
        }
        self.load_bu_slow(vaddr)
    }

    /// Read one explicitly admitted physical RDRAM byte without reconstructing
    /// a virtual alias. Generation-digest selection uses this after validating
    /// its complete VA-to-physical backing map.
    #[inline]
    pub(crate) fn load_physical_bu(&self, physical: u32) -> u8 {
        assert!(
            physical < RDRAM_LEN as u32,
            "physical RDRAM byte {physical:#010x} exceeds the 8 MiB device"
        );
        let p = usize::try_from(physical).expect("physical RDRAM offset exceeds usize") ^ 3;
        *self.mem.get(p).unwrap_or_else(|| {
            panic!(
                "physical RDRAM byte {physical:#010x} exceeds the installed {}-byte backing",
                self.mem.len()
            )
        })
    }

    /// Whether RDRAM at `physical` holds exactly `words`.
    #[inline]
    pub(crate) fn holds_words(&self, physical: u32, words: &[u32]) -> bool {
        let start = physical as usize;
        self.mem
            .get(start..start + 4 * words.len())
            .is_some_and(|live| storage_holds_words(live, words))
    }

    /// Read one 4-byte-aligned physical 32-bit word only when all four bytes
    /// lie inside the installed RDRAM allocation. Live mapped instruction
    /// admission uses this checked form so a translated fetch beyond backing
    /// becomes a typed CPU fault rather than an indexing panic.
    #[cfg_attr(
        not(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime")),
        allow(dead_code)
    )]
    #[inline]
    pub(crate) fn try_load_physical_w(&self, physical: u32) -> Option<u32> {
        if (physical & 3) != 0 || physical >= RDRAM_LEN as u32 {
            return None;
        }
        let p = usize::try_from(physical).ok()?;
        let bytes = self.mem.get(p..p + 4)?;
        Some(u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    pub(crate) fn line_backed<const WORDS: usize>(&self, physical: u32) -> bool {
        Self::line_range::<WORDS>(physical).is_some_and(|range| range.end <= self.mem.len())
    }

    /// The aligned words around `physical` that a cache line of `WORDS` holds.
    /// `None` outside RDRAM.
    pub(crate) fn read_line<const WORDS: usize>(&self, physical: u32) -> Option<[u32; WORDS]> {
        let bytes = self.mem.get(Self::line_range::<WORDS>(physical)?)?;
        let mut words = bytes.chunks_exact(4).map(|word| u32::from_ne_bytes(word.try_into().unwrap()));
        Some(std::array::from_fn(|_| words.next().expect("a line of words")))
    }

    /// MI Repeat replaces the entire dirty write with the last doubleword
    /// on the bus, starting at the victim's physical line address (ambiguity 53).
    pub(crate) fn write_back_data_line(&mut self, physical: u32, words: &[u32; 4]) {
        let pattern = (u64::from(words[2]) << 32) | u64::from(words[3]);
        // An invalid victim must reach the usual writeback fault with MI intact.
        if !self.line_backed::<4>(physical) || !self.repeat_physical(physical, pattern) {
            self.write_line(physical, words);
        }
    }

    /// Write a cache line back. One store on the bus, whatever instruction
    /// pushed the line out.
    pub(crate) fn write_line<const WORDS: usize>(&mut self, physical: u32, words: &[u32; WORDS]) {
        let range = Self::line_range::<WORDS>(physical);
        if range
            .as_ref()
            .is_none_or(|range| range.end > self.mem.len())
        {
            trap_unsupported(format!(
                "a dirty cache line would be written back to {physical:#010x}, outside RDRAM"
            ))
        }
        let range = range.expect("checked above");
        let (offset, len) = (range.start as u32, 4 * WORDS as u32);
        pre_store_guest_write(self.mem, offset, len);
        let bytes = &mut self.mem[range];
        for (stored, word) in bytes.chunks_exact_mut(4).zip(words) {
            stored.copy_from_slice(&word.to_ne_bytes());
        }
        watch_guest_store(self.mem, offset, len, u64::from(words[0]), "cache line write-back");
        notify_cpu_instruction_store(offset, len);
    }

    fn line_range<const WORDS: usize>(physical: u32) -> Option<std::ops::Range<usize>> {
        let start = physical as usize & !(4 * WORDS - 1);
        (start < RDRAM_LEN).then_some(start..start + 4 * WORDS)
    }

    // --- Aligned stores ---

    #[cold]
    #[inline(never)]
    fn store_w_slow(&mut self, vaddr: u64, val: u32, written: WrittenBytes) {
        assert_eq!(vaddr & 3, 0, "unaligned SW at {vaddr:#018x}");
        if Self::write_mmio_word(vaddr, val) {
            return;
        }
        self.store_backed_word(vaddr, val, written);
    }

    /// Store the low word of `val`.
    #[inline]
    pub fn store_w(&mut self, vaddr: u64, val: u32) {
        self.store_merged_w(vaddr, val, WrittenBytes::WORD);
    }

    #[inline(always)]
    fn store_merged_w(&mut self, vaddr: u64, val: u32, written: WrittenBytes) {
        let off = vaddr.wrapping_sub(RDRAM_VBASE);
        if (off & 3) == 0 && off < RDRAM_LEN as u64 {
            let p = off as usize;
            if p + 4 <= self.mem.len() {
                pre_store_guest_write(self.mem, off as u32 + written.skip, written.len);
                self.mem[p..p + 4].copy_from_slice(&val.to_ne_bytes());
                watch_guest_store(
                    self.mem,
                    off as u32 + written.skip,
                    written.len,
                    u64::from(val),
                    "store_backed_word",
                );
                notify_cpu_instruction_store_aligned(off as u32, 4);
                return;
            }
        }
        self.store_w_slow(vaddr, val, written);
    }

    #[cold]
    #[inline(never)]
    fn store_h_slow(&mut self, vaddr: u64, rt: u32) {
        assert_eq!(vaddr & 1, 0, "unaligned SH at {vaddr:#018x}");
        if Self::write_mmio_lane(vaddr, 2, rt)
            || self.repeat_word(vaddr, rt << Self::lane_shift(vaddr, 2))
        {
            return;
        }
        if let Some(offset) = Self::physical_rdram_offset(vaddr) {
            pre_store_guest_write(self.mem, offset, 2);
        }
        let val = rt as u16;
        let p = Self::backing_offset(vaddr) ^ 2;
        self.mem[p..p + 2].copy_from_slice(&val.to_ne_bytes());
        if let Some(offset) = Self::physical_rdram_offset(vaddr) {
            watch_guest_store(self.mem, offset, 2, u64::from(val), "store_h");
            notify_cpu_instruction_store16(offset, val);
        }
    }

    /// Store the low halfword of `rt` (byte offset XOR 2). A device gets the
    /// whole register; see `write_mmio_lane`.
    #[inline]
    pub fn store_h(&mut self, vaddr: u64, rt: u32) {
        let val = rt as u16;
        let off = vaddr.wrapping_sub(RDRAM_VBASE);
        if (off & 1) == 0 && off < RDRAM_LEN as u64 {
            let p = (off as usize) ^ 2;
            if p + 2 <= self.mem.len() {
                pre_store_guest_write(self.mem, off as u32, 2);
                self.mem[p..p + 2].copy_from_slice(&val.to_ne_bytes());
                watch_guest_store(self.mem, off as u32, 2, u64::from(val), "store_h");
                notify_cpu_instruction_store16(off as u32, val);
                return;
            }
        }
        self.store_h_slow(vaddr, rt);
    }

    #[cold]
    #[inline(never)]
    fn store_b_slow(&mut self, vaddr: u64, rt: u32) {
        if Self::write_mmio_lane(vaddr, 1, rt)
            || self.repeat_word(vaddr, rt << Self::lane_shift(vaddr, 1))
        {
            return;
        }
        if let Some(offset) = Self::physical_rdram_offset(vaddr) {
            pre_store_guest_write(self.mem, offset, 1);
        }
        let val = rt as u8;
        let p = Self::backing_offset(vaddr) ^ 3;
        self.mem[p] = val;
        if let Some(offset) = Self::physical_rdram_offset(vaddr) {
            watch_guest_store(self.mem, offset, 1, u64::from(val), "store_b");
            notify_cpu_instruction_store_aligned(offset, 1);
        }
    }

    /// Store the low byte of `rt` (byte offset XOR 3). A device gets the whole
    /// register; see `write_mmio_lane`.
    #[inline]
    pub fn store_b(&mut self, vaddr: u64, rt: u32) {
        let val = rt as u8;
        let off = vaddr.wrapping_sub(RDRAM_VBASE);
        if off < RDRAM_LEN as u64 {
            let p = (off as usize) ^ 3;
            if p < self.mem.len() {
                pre_store_guest_write(self.mem, off as u32, 1);
                self.mem[p] = val;
                watch_guest_store(self.mem, off as u32, 1, u64::from(val), "store_b");
                notify_cpu_instruction_store_aligned(off as u32, 1);
                return;
            }
        }
        self.store_b_slow(vaddr, rt);
    }

    // --- Unaligned word loads/stores (LWL/LWR/SWL/SWR) ---
    //
    // Semantics clean-roomed from the MIPS III ISA: the pair of instructions
    // together load/store a full word straddling an alignment boundary. We
    // mirror N64Recomp's `do_lwl`/`do_lwr`/`do_swl`/`do_swr` helper math,
    // which is itself the ISA definition.

    /// Load-word-left: merge the high bytes of the addressed word into the
    /// high end of `initial` (the current register value).
    #[inline]
    pub fn load_wl(&self, initial: u64, vaddr: u64) -> i32 {
        Self::merge_wl(initial, vaddr, self.load_w(vaddr & !0x3) as u32)
    }

    #[inline]
    pub(crate) fn merge_wl(initial: u64, vaddr: u64, loaded: u32) -> i32 {
        let misalign = (vaddr & 0x3) as u32;
        let mask = !(0xFFFF_FFFFu32 << (misalign * 8));
        let masked = (initial as u32) & mask;
        (masked | (loaded << (misalign * 8))) as i32
    }

    /// Load-word-right: merge the low bytes into the low end of `initial`.
    #[inline]
    pub fn load_wr(&self, initial: u64, vaddr: u64) -> u64 {
        Self::merge_wr(initial, vaddr, self.load_w(vaddr & !0x3) as u32)
    }

    /// Only a load of all four bytes sign-extends. A shorter one leaves the
    /// bytes above it alone, all the way up (docs/HARDWARE-AMBIGUITY.md,
    /// entry 45).
    #[inline]
    pub(crate) fn merge_wr(initial: u64, vaddr: u64, loaded: u32) -> u64 {
        let unused = 24 - (vaddr & 0x3) as u32 * 8;
        if unused == 0 {
            return loaded as i32 as i64 as u64;
        }
        initial & !u64::from(u32::MAX >> unused) | u64::from(loaded >> unused)
    }

    /// Store-word-left using the full 64-bit source GPR so SysAD repeat bursts
    /// observe the shifted upper bits `(val >> (misalign * 8)) as u32`.
    #[inline]
    pub fn store_wl_reg(&mut self, vaddr: u64, val: u64) {
        let word_addr = vaddr & !0x3;
        let misalign = (vaddr & 0x3) as u32;
        if Self::write_bus_wl(vaddr, val) {
            return;
        }
        if Self::is_rcp_mmio(word_addr) {
            if misalign != 0 {
                Self::reject_unsupported_mmio_width(vaddr, 4 - misalign, true);
            }
            self.store_w(word_addr, val as u32);
            return;
        }
        let bus_word = (val >> (misalign * 8)) as u32;
        if self.repeat_word(vaddr, bus_word) {
            return;
        }
        if let Some(offset) = Self::physical_rdram_offset(word_addr) {
            pre_store_guest_write(self.mem, offset, 4);
        }
        let initial = self.load_w(word_addr) as u32;
        let masked = initial & !(0xFFFF_FFFFu32 >> (misalign * 8));
        let shifted = (val as u32) >> (misalign * 8);
        self.store_merged_w(word_addr, masked | shifted, WrittenBytes::left(misalign, 4));
    }

    /// Store-word-left.
    #[inline]
    pub fn store_wl(&mut self, vaddr: u64, val: u32) {
        self.store_wl_reg(vaddr, u64::from(val));
    }

    /// Store-word-right.
    #[inline]
    pub fn store_wr(&mut self, vaddr: u64, val: u32) {
        let word_addr = vaddr & !0x3;
        let misalign = (vaddr & 0x3) as u32;
        if Self::write_bus_wr(vaddr, val) {
            return;
        }
        if Self::is_rcp_mmio(word_addr) {
            if misalign != 3 {
                Self::reject_unsupported_mmio_width(vaddr, misalign + 1, true);
            }
            self.store_w(word_addr, val);
            return;
        }
        let shifted = val << (24 - misalign * 8);
        if self.repeat_word(word_addr, shifted) {
            return;
        }
        if let Some(offset) = Self::physical_rdram_offset(word_addr) {
            pre_store_guest_write(self.mem, offset, 4);
        }
        let initial = self.load_w(word_addr) as u32;
        let masked = initial & !(0xFFFF_FFFFu32 << (24 - misalign * 8));
        self.store_merged_w(word_addr, masked | shifted, WrittenBytes::right(misalign));
    }

    // --- 64-bit doubleword loads/stores (LD/SD/LLD/SCD) ---
    //
    // Clean-roomed from the MIPS III ISA and matching N64Recomp's
    // `load_doubleword`/`SD` macros exactly: a doubleword is the two 32-bit
    // words at `vaddr+0` (the high half) and `vaddr+4` (the low half). Each
    // half goes through the ordinary native-endian word path
    // (`load_w`/`store_w`) with no sub-word swizzle. Logically, the high guest
    // word remains at `vaddr+0` and the low guest word at `vaddr+4`.

    #[cold]
    #[inline(never)]
    fn load_d_slow(&self, vaddr: u64) -> u64 {
        Self::reject_unsupported_mmio_width(vaddr, 8, false);
        assert_eq!(vaddr & 7, 0, "unaligned LD at {vaddr:#018x}");
        let hi = self.load_w(vaddr) as u32 as u64;
        let lo = self.load_w(vaddr.wrapping_add(4)) as u32 as u64;
        (hi << 32) | lo
    }

    /// Load a 64-bit doubleword: `(hi_word << 32) | lo_word` where `hi_word` is
    /// at `vaddr+0` and `lo_word` at `vaddr+4`.
    #[inline(always)]
    pub fn load_d(&self, vaddr: u64) -> u64 {
        let off = vaddr.wrapping_sub(RDRAM_VBASE);
        if (off & 7) == 0 && off < RDRAM_LEN as u64 {
            let p = off as usize;
            if let Some(bytes) = self.mem.get(p..p + 8) {
                let hi = u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as u64;
                let lo = u32::from_ne_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as u64;
                return (hi << 32) | lo;
            }
        }
        self.load_d_slow(vaddr)
    }

    #[cold]
    #[inline(never)]
    fn store_d_slow(&mut self, vaddr: u64, val: u64, written: WrittenBytes) {
        assert_eq!(vaddr & 7, 0, "unaligned SD at {vaddr:#018x}");
        if written == WrittenBytes::DOUBLEWORD && Self::write_mmio_dword(vaddr, val) {
            return;
        }
        Self::reject_unsupported_mmio_width(vaddr, 8, true);
        if written == WrittenBytes::DOUBLEWORD && self.repeat_store(vaddr, val) {
            return;
        }
        if let Some(offset) = Self::physical_rdram_offset(vaddr) {
            pre_store_guest_write(self.mem, offset + written.skip, written.len);
            let high = Self::backing_offset(vaddr);
            let low = Self::backing_offset(vaddr.wrapping_add(4));
            // Match N64Recomp's low-word then high-word commit order. The
            // observer runs only after both halves are coherent.
            self.mem[low..low + 4].copy_from_slice(&(val as u32).to_ne_bytes());
            self.mem[high..high + 4].copy_from_slice(&((val >> 32) as u32).to_ne_bytes());
            watch_guest_store(self.mem, offset + written.skip, written.len, val, "store_d");
            notify_cpu_instruction_store_aligned(offset, 8);
        } else {
            self.store_w(vaddr.wrapping_add(4), val as u32);
            self.store_w(vaddr, (val >> 32) as u32);
        }
    }

    /// Store a 64-bit doubleword: the high word to `vaddr+0`, the low word to
    /// `vaddr+4`, followed by one post-commit eight-byte write range.
    #[inline]
    pub fn store_d(&mut self, vaddr: u64, val: u64) {
        self.store_merged_d(vaddr, val, WrittenBytes::DOUBLEWORD);
    }

    #[inline(always)]
    fn store_merged_d(&mut self, vaddr: u64, val: u64, written: WrittenBytes) {
        let off = vaddr.wrapping_sub(RDRAM_VBASE);
        if (off & 7) == 0 && off < RDRAM_LEN as u64 {
            let p = off as usize;
            if p + 8 <= self.mem.len() {
                pre_store_guest_write(self.mem, off as u32 + written.skip, written.len);
                self.mem[p + 4..p + 8].copy_from_slice(&(val as u32).to_ne_bytes());
                self.mem[p..p + 4].copy_from_slice(&((val >> 32) as u32).to_ne_bytes());
                watch_guest_store(
                    self.mem,
                    off as u32 + written.skip,
                    written.len,
                    val,
                    "store_d",
                );
                notify_cpu_instruction_store_aligned(off as u32, 8);
                return;
            }
        }
        self.store_d_slow(vaddr, val, written);
    }

    // --- Unaligned doubleword loads/stores (LDL/LDR/SDL/SDR) ---
    //
    // The 64-bit analogue of LWL/LWR/SWL/SWR: the pair together moves a full
    // doubleword straddling an 8-byte boundary. Math mirrors N64Recomp's
    // `do_ldl`/`do_ldr`/`do_sdl`/`do_sdr`, which is the ISA definition. The
    // aligned dword the shift operates on is at `vaddr & !7`, and the shift
    // distances use the 3-bit misalignment (0..7).

    /// Load-doubleword-left: merge the high bytes of the addressed doubleword
    /// into the high end of `initial` (the current register value).
    #[inline]
    pub fn load_dl(&self, initial: u64, vaddr: u64) -> u64 {
        Self::merge_dl(initial, vaddr, self.load_d(vaddr & !0x7))
    }

    #[inline]
    pub(crate) fn merge_dl(initial: u64, vaddr: u64, loaded: u64) -> u64 {
        let misalign = (vaddr & 0x7) as u32;
        let masked = initial & !(0xFFFF_FFFF_FFFF_FFFFu64 << (misalign * 8));
        masked | (loaded << (misalign * 8))
    }

    /// Load-doubleword-right: merge the low bytes into the low end of `initial`.
    #[inline]
    pub fn load_dr(&self, initial: u64, vaddr: u64) -> u64 {
        Self::merge_dr(initial, vaddr, self.load_d(vaddr & !0x7))
    }

    #[inline]
    pub(crate) fn merge_dr(initial: u64, vaddr: u64, loaded: u64) -> u64 {
        let misalign = (vaddr & 0x7) as u32;
        let masked = initial & !(0xFFFF_FFFF_FFFF_FFFFu64 >> (56 - misalign * 8));
        masked | (loaded >> (56 - misalign * 8))
    }

    /// Store-doubleword-left.
    #[inline]
    pub fn store_dl(&mut self, vaddr: u64, val: u64) {
        let dword_addr = vaddr & !0x7;
        let misalign = (vaddr & 0x7) as u32;
        if Self::write_rdram_bus_dl(vaddr, val) {
            return;
        }
        // On VR4300's 32-bit SysAD bus, unaligned SDL at offsets 1..=3 splits
        // into a partial word store on word 0 followed by a word store on word 1
        // (so MI Repeat is consumed by word 0 and word 1 writes normally).
        let repeated = match misalign {
            0 => self.repeat_store(dword_addr, val),
            1..=3 => {
                if self.repeat_word(vaddr, (val >> (32 + misalign * 8)) as u32) {
                    self.store_w(dword_addr + 4, (val >> (misalign * 8)) as u32);
                    true
                } else {
                    false
                }
            }
            4 => self.repeat_word(dword_addr + 4, (val >> 32) as u32),
            _ => self.repeat_word(vaddr, (val >> (misalign * 8)) as u32),
        };
        if repeated {
            return;
        }
        if let Some(offset) = Self::physical_rdram_offset(dword_addr) {
            pre_store_guest_write(self.mem, offset, 8);
        }
        let initial = self.load_d(dword_addr);
        let masked = initial & !(0xFFFF_FFFF_FFFF_FFFFu64 >> (misalign * 8));
        let shifted = val >> (misalign * 8);
        self.store_merged_d(dword_addr, masked | shifted, WrittenBytes::left(misalign, 8));
    }

    /// Store-doubleword-right.
    #[inline]
    pub fn store_dr(&mut self, vaddr: u64, val: u64) {
        let dword_addr = vaddr & !0x7;
        let misalign = (vaddr & 0x7) as u32;
        if Self::write_rdram_bus_dr(vaddr, val) {
            return;
        }
        // On VR4300's 32-bit SysAD bus, unaligned SDR at offsets 4..=6 splits
        // into a word store on word 0 followed by a partial word store on word 1
        // (so MI Repeat is consumed by word 0 and word 1 writes normally).
        let repeated = match misalign {
            7 => self.repeat_store(dword_addr, val),
            0..=3 => self.repeat_word(dword_addr, (val as u32) << (24 - misalign * 8)),
            _ => {
                if self.repeat_word(dword_addr, (val >> ((misalign - 3) * 8)) as u32) {
                    self.store_wr(vaddr, val as u32);
                    true
                } else {
                    false
                }
            }
        };
        if repeated {
            return;
        }
        if let Some(offset) = Self::physical_rdram_offset(dword_addr) {
            pre_store_guest_write(self.mem, offset, 8);
        }
        let initial = self.load_d(dword_addr);
        let masked = initial & !(0xFFFF_FFFF_FFFF_FFFFu64 << (56 - misalign * 8));
        let shifted = val << (56 - misalign * 8);
        self.store_merged_d(dword_addr, masked | shifted, WrittenBytes::right(misalign));
    }

    // --- Checked accessors for the bank/sparse block-runner lane (U4) ---
    //
    // The historical whole-function lane calls the unchecked accessors above:
    // an access outside backed generated-code storage is a host panic there,
    // and that panicking semantics is deliberately preserved. The block-runner
    // lane instead needs
    // a typed VR4300 memory fault it can turn into `BlockExit::Fault`, so it
    // calls these `try_` variants. On success they perform the identical access
    // as their unchecked twin; on an out-of-bounds effective address they
    // return `Err(vaddr)` carrying the faulting guest virtual address, and
    // touch no memory. This models "access outside supplied backing storage";
    // it is not full VR4300 address-error/TLB semantics (see U4 in
    // `docs/UNIVERSAL-RUNTIME-PLAN.md`).

    /// True iff the `width`-byte range beginning at storage offset `p` lies
    /// wholly inside backed storage. Every checked accessor reduces to
    /// this after applying its own swizzle so the admitted set matches exactly
    /// which unchecked accesses would not panic.
    #[inline]
    fn storage_range_backed(&self, p: usize, width: usize) -> bool {
        p.checked_add(width)
            .is_some_and(|end| end <= self.mem.len())
    }

    /// Translate and bound a checked-lane access without entering the
    /// unchecked lane's loud unsupported-address trap. `try_*` callers must
    /// return the original virtual address as a typed fault for every
    /// non-direct segment, including opt-in MMIO windows with no installed port.
    #[inline]
    fn virtual_range_backed(&self, vaddr: u64, lane_xor: usize, width: usize) -> bool {
        Self::direct_storage_offset(vaddr)
            .is_some_and(|p| self.storage_range_backed(p ^ lane_xor, width))
    }

    /// Resolve the typed MMU result into the direct alias understood by
    /// the shared RDRAM/device backing layout. Physical addresses that KSEG1
    /// does not reach keep their XKPHYS name. Those outside [`ABOVE_KSEG1`]
    /// remain a loud unbacked boundary; they are never truncated into a
    /// different page.
    #[inline]
    fn translated_backing_address(
        ctx: &RecompContext,
        vaddr: u64,
        access: DataAccessKind,
    ) -> Result<u64, DataAccessError> {
        let (translated, uncached) = ctx.translate_data_address_uncached(vaddr, access)?;
        match translated {
            TranslatedDataAddress::Direct(address) => {
                if uncached && (address as u32 & 0x1fff_ffff) < 0x0400_0000 {
                    Ok(address | (1 << 29))
                } else {
                    Ok(address)
                }
            }
            TranslatedDataAddress::DirectPhysical(physical)
            | TranslatedDataAddress::Mapped(physical)
                if physical < 0x2000_0000 =>
            {
                // Preserve architectural cacheability on the RDRAM bus
                // (0x0000_0000..0x0400_0000) so cached TLB/XKPHYS stores
                // (EntryLo.C != 2 / VA[61:59] != 2) stay on the KSEG0 alias
                // and cannot consume MI Repeat, while uncached accesses use KSEG1.
                let base = if physical < 0x0400_0000 && !uncached {
                    RDRAM_VBASE
                } else {
                    0xffff_ffff_a000_0000
                };
                Ok(base | u64::from(physical))
            }
            TranslatedDataAddress::DirectPhysical(physical)
            | TranslatedDataAddress::Mapped(physical)
                if ABOVE_KSEG1.contains(&physical) =>
            {
                Ok(XKPHYS_UNCACHED | u64::from(physical))
            }
            TranslatedDataAddress::DirectPhysical(_) | TranslatedDataAddress::Mapped(_) => {
                Err(DataAccessError::Unbacked { vaddr })
            }
        }
    }

    /// Misses and clean-to-dirty transitions run in the stepper, which can
    /// visit an event during a transfer. A span may be abandoned after a peek.
    #[inline]
    pub fn timed_span_address(
        &self,
        ctx: &RecompContext,
        vaddr: u64,
        access: DataAccessKind,
        width: u64,
        any_alignment: bool,
    ) -> Option<u64> {
        let at = self.span_address(ctx, vaddr, access, width, any_alignment)?;
        crate::cpi::span_data_access(ctx, vaddr, access).then_some(at)
    }

    /// A span can access backed RDRAM without further translation. Loads use
    /// KSEG0. Stores must keep the translated alias because an uncached store
    /// can consume MI repeat. `None` ends the span.
    #[inline(always)]
    pub fn span_address(
        &self,
        ctx: &RecompContext,
        vaddr: u64,
        access: DataAccessKind,
        width: u64,
        any_alignment: bool,
    ) -> Option<u64> {
        let below = vaddr & (width - 1);
        if below != 0 && !any_alignment {
            return None;
        }
        if ctx.maps_kseg_directly(vaddr) {
            let offset = vaddr & 0x1fff_ffff;
            let start = (offset - below) as usize;
            if offset < RDRAM_LEN as u64 && self.mem.get(start..start + width as usize).is_some() {
                return Some(match access {
                    DataAccessKind::Load => RDRAM_VBASE | offset,
                    DataAccessKind::Store => {
                        if (ctx.cop0_config.raw() & 0b111) == 2 {
                            0xffff_ffff_a000_0000 | offset
                        } else {
                            vaddr
                        }
                    }
                });
            }
        }
        self.span_address_slow(ctx, vaddr, access, width)
    }

    #[cold]
    #[inline(never)]
    fn span_address_slow(
        &self,
        ctx: &RecompContext,
        vaddr: u64,
        access: DataAccessKind,
        width: u64,
    ) -> Option<u64> {
        if ctx.reverse_endian_active() {
            return None;
        }
        let below = vaddr & (width - 1);
        let address = Self::translated_backing_address(ctx, vaddr - below, access).ok()?;
        let offset = Self::physical_rdram_offset(address)?;
        self.storage_range_backed(offset as usize, width as usize)
            .then_some(match access {
                DataAccessKind::Load => RDRAM_VBASE | u64::from(offset) | below,
                DataAccessKind::Store => address | below,
            })
    }

    #[inline]
    fn translated_load_address(ctx: &RecompContext, vaddr: u64) -> Result<u64, DataAccessError> {
        Self::translated_backing_address(ctx, vaddr, DataAccessKind::Load)
    }

    #[inline]
    fn translated_store_address(ctx: &RecompContext, vaddr: u64) -> Result<u64, DataAccessError> {
        Self::translated_backing_address(ctx, vaddr, DataAccessKind::Store)
    }

    /// Perform the architectural translation/access-bit checks for a store
    /// without touching backing memory. SC/SCD use this before consulting the
    /// LLbit: a failed conditional store still addresses memory and can raise
    /// a TLB refill, invalid, or modified exception.
    pub fn check_store_translation(ctx: &RecompContext, vaddr: u64) -> Result<(), DataAccessError> {
        ctx.translate_data_address(vaddr, DataAccessKind::Store)
            .map(|_| ())
    }

    /// Whether the aligned-word effective address is backed (LW/LWU/LL/…).
    #[inline]
    fn word_backed(&self, vaddr: u64) -> bool {
        self.virtual_range_backed(vaddr, 0, 4)
    }

    /// Whether the aligned-doubleword effective address is backed (LD/SD/…).
    #[inline]
    fn dword_backed(&self, vaddr: u64) -> bool {
        self.virtual_range_backed(vaddr, 0, 8)
    }

    /// Checked LW/LWU (aligned word). See the module note on the block lane.
    #[inline]
    pub fn try_load_w(&self, vaddr: u64) -> Result<i32, u64> {
        assert_eq!(vaddr & 3, 0, "unaligned LW at {vaddr:#018x}");
        if let Some(value) = Self::read_mmio_word(vaddr) {
            return Ok(value as i32);
        }
        if self.word_backed(vaddr) {
            Ok(self.load_backed_word(vaddr))
        } else {
            Err(vaddr)
        }
    }

    #[inline(always)]
    fn finish_direct_kseg_load_with(
        execution: &ExecutionState,
        ctx: &RecompContext,
        vaddr: u64,
        pa: u32,
        len: u32,
        elapsed: Option<u32>,
    ) {
        let cached = vaddr & (1 << 29) == 0 && (ctx.cop0_config.raw() & 0b111) != 2;
        if let Some(elapsed) = elapsed {
            execution.retired_in_turn.set(elapsed);
        }
        if cached {
            crate::primary_cache::access(
                &execution.clock.dcache,
                vaddr,
                pa,
                DataAccessKind::Load,
            );
        }
        if let Some(observer) = execution.read_observer.get() {
            observer(GuestReadEvent {
                physical_offset: pa,
                len,
            });
        }
    }

    #[inline(always)]
    fn finish_direct_kseg_load(
        ctx: &RecompContext,
        vaddr: u64,
        pa: u32,
        len: u32,
        elapsed: Option<u32>,
    ) {
        EXECUTION.with(|execution| {
            Self::finish_direct_kseg_load_with(execution, ctx, vaddr, pa, len, elapsed);
        });
    }

    #[inline(always)]
    fn finish_direct_kseg_store_with(
        execution: &ExecutionState,
        ctx: &RecompContext,
        vaddr: u64,
        pa: u32,
        event: GuestWriteEvent,
        elapsed: Option<u32>,
    ) {
        let cached = vaddr & (1 << 29) == 0 && (ctx.cop0_config.raw() & 0b111) != 2;
        if let Some(elapsed) = elapsed {
            execution.retired_in_turn.set(elapsed);
        }
        let state = &execution.guest_writes;
        state.mark_single_page(pa);
        if cached {
            crate::primary_cache::access(
                &execution.clock.dcache,
                vaddr,
                pa,
                DataAccessKind::Store,
            );
        }
        let write_observer = state.write_observer.get();
        let (_, len) = event.range();
        let boundary_observer = state.boundary_observer_for(pa, len);
        if write_observer.is_some() || boundary_observer.is_some() {
            dispatch_write_observers(write_observer, boundary_observer, event);
        }
    }

    #[inline(always)]
    fn finish_direct_kseg_store(
        ctx: &RecompContext,
        vaddr: u64,
        pa: u32,
        event: GuestWriteEvent,
        elapsed: Option<u32>,
    ) {
        EXECUTION.with(|execution| {
            Self::finish_direct_kseg_store_with(execution, ctx, vaddr, pa, event, elapsed);
        });
    }

    #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
    #[inline(always)]
    pub(crate) fn direct_kseg_load_w_with(
        &self,
        execution: &ExecutionState,
        ctx: &RecompContext,
        vaddr: u64,
        pa: u32,
        elapsed: u32,
    ) -> Option<i32> {
        let p = pa as usize;
        let bytes = self.mem.get(p..p + 4)?;
        let word = i32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        Self::finish_direct_kseg_load_with(execution, ctx, vaddr, pa, 4, Some(elapsed));
        Some(word)
    }

    #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
    #[inline(always)]
    pub(crate) fn direct_kseg_load_d_with(
        &self,
        execution: &ExecutionState,
        ctx: &RecompContext,
        vaddr: u64,
        pa: u32,
        elapsed: u32,
    ) -> Option<u64> {
        let p = pa as usize;
        let bytes = self.mem.get(p..p + 8)?;
        let hi = u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as u64;
        let lo = u32::from_ne_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as u64;
        Self::finish_direct_kseg_load_with(execution, ctx, vaddr, pa, 8, Some(elapsed));
        Some((hi << 32) | lo)
    }

    #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
    #[inline(always)]
    pub(crate) fn direct_kseg_load_h_with(
        &self,
        execution: &ExecutionState,
        ctx: &RecompContext,
        vaddr: u64,
        pa: u32,
        elapsed: u32,
    ) -> Option<i16> {
        let p = (pa as usize) ^ 2;
        let bytes = self.mem.get(p..p + 2)?;
        let val = i16::from_ne_bytes([bytes[0], bytes[1]]);
        Self::finish_direct_kseg_load_with(execution, ctx, vaddr, pa, 2, Some(elapsed));
        Some(val)
    }

    #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
    #[inline(always)]
    pub(crate) fn direct_kseg_load_b_with(
        &self,
        execution: &ExecutionState,
        ctx: &RecompContext,
        vaddr: u64,
        pa: u32,
        elapsed: u32,
    ) -> Option<i8> {
        let p = (pa as usize) ^ 3;
        let byte = *self.mem.get(p)? as i8;
        Self::finish_direct_kseg_load_with(execution, ctx, vaddr, pa, 1, Some(elapsed));
        Some(byte)
    }

    #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
    #[inline(always)]
    pub(crate) fn direct_kseg_store_w_with(
        &mut self,
        execution: &ExecutionState,
        ctx: &RecompContext,
        vaddr: u64,
        pa: u32,
        val: u32,
        elapsed: u32,
    ) -> bool {
        let p = pa as usize;
        if p + 4 > self.mem.len() {
            return false;
        }
        if vaddr & (1 << 29) != 0 {
            execution.retired_in_turn.set(elapsed);
            if self.repeat_word(vaddr, val) {
                return true;
            }
        } else if (ctx.cop0_config.raw() & 0b111) == 2 {
            return false;
        }
        pre_store_guest_write_with(execution, self.mem, pa, 4);
        self.mem[p..p + 4].copy_from_slice(&val.to_ne_bytes());
        watch_guest_store(self.mem, pa, 4, u64::from(val), "store_backed_word");
        Self::finish_direct_kseg_store_with(
            execution,
            ctx,
            vaddr,
            pa,
            GuestWriteEvent::Range {
                channel: WriterChannel::CpuInstructionStore,
                physical_offset: pa,
                len: 4,
            },
            Some(elapsed),
        );
        true
    }

    #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
    #[inline(always)]
    pub(crate) fn direct_kseg_store_d_with(
        &mut self,
        execution: &ExecutionState,
        ctx: &RecompContext,
        vaddr: u64,
        pa: u32,
        val: u64,
        elapsed: u32,
    ) -> bool {
        let p = pa as usize;
        if p + 8 > self.mem.len() {
            return false;
        }
        if vaddr & (1 << 29) != 0 {
            execution.retired_in_turn.set(elapsed);
            if self.repeat_store(vaddr, val) {
                return true;
            }
        } else if (ctx.cop0_config.raw() & 0b111) == 2 {
            return false;
        }
        pre_store_guest_write_with(execution, self.mem, pa, 8);
        self.mem[p + 4..p + 8].copy_from_slice(&(val as u32).to_ne_bytes());
        self.mem[p..p + 4].copy_from_slice(&((val >> 32) as u32).to_ne_bytes());
        watch_guest_store(self.mem, pa, 8, val, "store_d");
        Self::finish_direct_kseg_store_with(
            execution,
            ctx,
            vaddr,
            pa,
            GuestWriteEvent::Range {
                channel: WriterChannel::CpuInstructionStore,
                physical_offset: pa,
                len: 8,
            },
            Some(elapsed),
        );
        true
    }

    #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
    #[inline(always)]
    pub(crate) fn direct_kseg_store_h_with(
        &mut self,
        execution: &ExecutionState,
        ctx: &RecompContext,
        vaddr: u64,
        pa: u32,
        rt: u32,
        elapsed: u32,
    ) -> bool {
        let val = rt as u16;
        let p = (pa as usize) ^ 2;
        if p + 2 > self.mem.len() {
            return false;
        }
        if vaddr & (1 << 29) != 0 {
            execution.retired_in_turn.set(elapsed);
            if self.repeat_word(vaddr, rt << Self::lane_shift(vaddr, 2)) {
                return true;
            }
        } else if (ctx.cop0_config.raw() & 0b111) == 2 {
            return false;
        }
        pre_store_guest_write_with(execution, self.mem, pa, 2);
        self.mem[p..p + 2].copy_from_slice(&val.to_ne_bytes());
        watch_guest_store(self.mem, pa, 2, u64::from(val), "store_h");
        Self::finish_direct_kseg_store_with(
            execution,
            ctx,
            vaddr,
            pa,
            GuestWriteEvent::NonRdpWrite16 {
                channel: WriterChannel::CpuInstructionStore,
                logical_offset: pa,
                value: val,
            },
            Some(elapsed),
        );
        true
    }

    #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
    #[inline(always)]
    pub(crate) fn direct_kseg_store_b_with(
        &mut self,
        execution: &ExecutionState,
        ctx: &RecompContext,
        vaddr: u64,
        pa: u32,
        rt: u32,
        elapsed: u32,
    ) -> bool {
        let val = rt as u8;
        let p = (pa as usize) ^ 3;
        if p >= self.mem.len() {
            return false;
        }
        if vaddr & (1 << 29) != 0 {
            execution.retired_in_turn.set(elapsed);
            if self.repeat_word(vaddr, rt << Self::lane_shift(vaddr, 1)) {
                return true;
            }
        } else if (ctx.cop0_config.raw() & 0b111) == 2 {
            return false;
        }
        pre_store_guest_write_with(execution, self.mem, pa, 1);
        self.mem[p] = val;
        watch_guest_store(self.mem, pa, 1, u64::from(val), "store_b");
        Self::finish_direct_kseg_store_with(
            execution,
            ctx,
            vaddr,
            pa,
            GuestWriteEvent::Range {
                channel: WriterChannel::CpuInstructionStore,
                physical_offset: pa,
                len: 1,
            },
            Some(elapsed),
        );
        true
    }

    pub fn try_load_w_translated(
        &self,
        ctx: &RecompContext,
        vaddr: u64,
    ) -> Result<i32, DataAccessError> {
        if ctx.maps_kseg_directly(vaddr) {
            let pa = vaddr as u32 & 0x1fff_ffff;
            if let Some(word) = self.try_load_physical_w(pa) {
                Self::finish_direct_kseg_load(ctx, vaddr, pa, 4, None);
                return Ok(word as i32);
            }
        }
        let translated = Self::translated_load_address(ctx, vaddr)? ^ ctx.re_xor(4);
        let value = self
            .try_load_w(translated)
            .map_err(|_| DataAccessError::Unbacked { vaddr })?;
        crate::cpi::data_access(ctx, vaddr, DataAccessKind::Load);
        Self::notify_translated_rdram_read(translated, 4);
        Ok(value)
    }

    /// Checked LH (aligned, sign-extended halfword).
    #[inline]
    pub fn try_load_h(&self, vaddr: u64) -> Result<i16, u64> {
        assert_eq!(vaddr & 1, 0, "unaligned LH at {vaddr:#018x}");
        if let Some(value) = Self::read_mmio_lane(vaddr, 2) {
            return Ok(value as i16);
        }
        if self.virtual_range_backed(vaddr, 2, 2) {
            Ok(self.load_h(vaddr))
        } else {
            Err(vaddr)
        }
    }

    pub fn try_load_h_translated(
        &self,
        ctx: &RecompContext,
        vaddr: u64,
    ) -> Result<i16, DataAccessError> {
        if ctx.maps_kseg_directly(vaddr) && (vaddr & 1) == 0 {
            let pa = vaddr as u32 & 0x1fff_ffff;
            if pa < RDRAM_LEN as u32 {
                let p = (pa as usize) ^ 2;
                if let Some(bytes) = self.mem.get(p..p + 2) {
                    let value = i16::from_ne_bytes([bytes[0], bytes[1]]);
                    Self::finish_direct_kseg_load(ctx, vaddr, pa, 2, None);
                    return Ok(value);
                }
            }
        }
        let translated = Self::translated_load_address(ctx, vaddr)? ^ ctx.re_xor(6);
        let value = self
            .try_load_h(translated)
            .map_err(|_| DataAccessError::Unbacked { vaddr })?;
        crate::cpi::data_access(ctx, vaddr, DataAccessKind::Load);
        Self::notify_translated_rdram_read(translated, 2);
        Ok(value)
    }

    /// Checked LHU (aligned, zero-extended halfword).
    #[inline]
    pub fn try_load_hu(&self, vaddr: u64) -> Result<u16, u64> {
        self.try_load_h(vaddr).map(|v| v as u16)
    }

    pub fn try_load_hu_translated(
        &self,
        ctx: &RecompContext,
        vaddr: u64,
    ) -> Result<u16, DataAccessError> {
        self.try_load_h_translated(ctx, vaddr).map(|v| v as u16)
    }

    /// Checked LB (sign-extended byte).
    #[inline]
    pub fn try_load_b(&self, vaddr: u64) -> Result<i8, u64> {
        if let Some(value) = Self::read_mmio_lane(vaddr, 1) {
            return Ok(value as i8);
        }
        if self.virtual_range_backed(vaddr, 3, 1) {
            Ok(self.load_b(vaddr))
        } else {
            Err(vaddr)
        }
    }

    pub fn try_load_b_translated(
        &self,
        ctx: &RecompContext,
        vaddr: u64,
    ) -> Result<i8, DataAccessError> {
        if ctx.maps_kseg_directly(vaddr) {
            let pa = vaddr as u32 & 0x1fff_ffff;
            if pa < RDRAM_LEN as u32 {
                let p = (pa as usize) ^ 3;
                if let Some(&byte) = self.mem.get(p) {
                    Self::finish_direct_kseg_load(ctx, vaddr, pa, 1, None);
                    return Ok(byte as i8);
                }
            }
        }
        let translated = Self::translated_load_address(ctx, vaddr)? ^ ctx.re_xor(7);
        let value = self
            .try_load_b(translated)
            .map_err(|_| DataAccessError::Unbacked { vaddr })?;
        crate::cpi::data_access(ctx, vaddr, DataAccessKind::Load);
        Self::notify_translated_rdram_read(translated, 1);
        Ok(value)
    }

    /// Checked LBU (zero-extended byte).
    #[inline]
    pub fn try_load_bu(&self, vaddr: u64) -> Result<u8, u64> {
        if let Some(value) = Self::read_mmio_lane(vaddr, 1) {
            return Ok(value as u8);
        }
        if self.virtual_range_backed(vaddr, 3, 1) {
            Ok(self.load_bu(vaddr))
        } else {
            Err(vaddr)
        }
    }

    pub fn try_load_bu_translated(
        &self,
        ctx: &RecompContext,
        vaddr: u64,
    ) -> Result<u8, DataAccessError> {
        self.try_load_b_translated(ctx, vaddr).map(|v| v as u8)
    }

    /// LWL and LWR issue one aligned bus read, then merge in the CPU (VR4300 ISA).
    #[inline]
    pub fn try_load_wl(&self, initial: u64, vaddr: u64) -> Result<i32, u64> {
        self.try_load_w(vaddr & !3)
            .map(|word| Self::merge_wl(initial, vaddr, word as u32))
            .map_err(|_| vaddr)
    }

    pub fn try_load_wl_translated(
        &self,
        ctx: &RecompContext,
        initial: u64,
        vaddr: u64,
    ) -> Result<i32, DataAccessError> {
        let translated = Self::translated_load_address(ctx, vaddr)? ^ ctx.re_xor(7);
        let value = self
            .try_load_wl(initial, translated)
            .map_err(|_| DataAccessError::Unbacked { vaddr })?;
        crate::cpi::data_access(ctx, vaddr, DataAccessKind::Load);
        Self::notify_translated_rdram_read(translated & !0x3, 4);
        Ok(value)
    }

    /// Checked LWR.
    #[inline]
    pub fn try_load_wr(&self, initial: u64, vaddr: u64) -> Result<u64, u64> {
        self.try_load_w(vaddr & !3)
            .map(|word| Self::merge_wr(initial, vaddr, word as u32))
            .map_err(|_| vaddr)
    }

    pub fn try_load_wr_translated(
        &self,
        ctx: &RecompContext,
        initial: u64,
        vaddr: u64,
    ) -> Result<u64, DataAccessError> {
        let translated = Self::translated_load_address(ctx, vaddr)? ^ ctx.re_xor(7);
        let value = self
            .try_load_wr(initial, translated)
            .map_err(|_| DataAccessError::Unbacked { vaddr })?;
        crate::cpi::data_access(ctx, vaddr, DataAccessKind::Load);
        Self::notify_translated_rdram_read(translated & !0x3, 4);
        Ok(value)
    }

    /// Checked LD/LLD (aligned doubleword).
    #[inline]
    pub fn try_load_d(&self, vaddr: u64) -> Result<u64, u64> {
        if self.dword_backed(vaddr) {
            Ok(self.load_d(vaddr))
        } else {
            Self::read_rdram_bus_dword(vaddr).ok_or(vaddr)
        }
    }

    pub fn try_load_d_translated(
        &self,
        ctx: &RecompContext,
        vaddr: u64,
    ) -> Result<u64, DataAccessError> {
        if ctx.maps_kseg_directly(vaddr) && (vaddr & 7) == 0 {
            let pa = vaddr as u32 & 0x1fff_ffff;
            if pa < RDRAM_LEN as u32 {
                let p = pa as usize;
                if let Some(bytes) = self.mem.get(p..p + 8) {
                    let hi = u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as u64;
                    let lo = u32::from_ne_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as u64;
                    Self::finish_direct_kseg_load(ctx, vaddr, pa, 8, None);
                    return Ok((hi << 32) | lo);
                }
            }
        }
        let translated = Self::translated_load_address(ctx, vaddr)?;
        let value = self
            .try_load_d(translated)
            .map_err(|_| DataAccessError::Unbacked { vaddr })?;
        crate::cpi::data_access(ctx, vaddr, DataAccessKind::Load);
        Self::notify_translated_rdram_read(translated, 8);
        Ok(value)
    }

    /// Checked LDL.
    #[inline]
    pub fn try_load_dl(&self, initial: u64, vaddr: u64) -> Result<u64, u64> {
        if self.dword_backed(vaddr & !0x7) {
            Ok(self.load_dl(initial, vaddr))
        } else {
            Self::read_rdram_bus_dword(vaddr & !0x7)
                .map(|dword| Self::merge_dl(initial, vaddr, dword))
                .ok_or(vaddr)
        }
    }

    pub fn try_load_dl_translated(
        &self,
        ctx: &RecompContext,
        initial: u64,
        vaddr: u64,
    ) -> Result<u64, DataAccessError> {
        let translated = Self::translated_load_address(ctx, vaddr)? ^ ctx.re_xor(7);
        let value = self
            .try_load_dl(initial, translated)
            .map_err(|_| DataAccessError::Unbacked { vaddr })?;
        crate::cpi::data_access(ctx, vaddr, DataAccessKind::Load);
        Self::notify_translated_rdram_read(translated & !0x7, 8);
        Ok(value)
    }

    /// Checked LDR.
    #[inline]
    pub fn try_load_dr(&self, initial: u64, vaddr: u64) -> Result<u64, u64> {
        if self.dword_backed(vaddr & !0x7) {
            Ok(self.load_dr(initial, vaddr))
        } else {
            Self::read_rdram_bus_dword(vaddr & !0x7)
                .map(|dword| Self::merge_dr(initial, vaddr, dword))
                .ok_or(vaddr)
        }
    }

    pub fn try_load_dr_translated(
        &self,
        ctx: &RecompContext,
        initial: u64,
        vaddr: u64,
    ) -> Result<u64, DataAccessError> {
        let translated = Self::translated_load_address(ctx, vaddr)? ^ ctx.re_xor(7);
        let value = self
            .try_load_dr(initial, translated)
            .map_err(|_| DataAccessError::Unbacked { vaddr })?;
        crate::cpi::data_access(ctx, vaddr, DataAccessKind::Load);
        Self::notify_translated_rdram_read(translated & !0x7, 8);
        Ok(value)
    }

    /// Checked SW.
    #[inline]
    pub fn try_store_w(&mut self, vaddr: u64, val: u32) -> Result<(), u64> {
        assert_eq!(vaddr & 3, 0, "unaligned SW at {vaddr:#018x}");
        if Self::write_mmio_word(vaddr, val) {
            return Ok(());
        }
        if self.word_backed(vaddr) {
            self.store_backed_word(vaddr, val, WrittenBytes::WORD);
            Ok(())
        } else {
            Err(vaddr)
        }
    }

    pub fn try_store_w_translated(
        &mut self,
        ctx: &RecompContext,
        vaddr: u64,
        val: u32,
    ) -> Result<(), DataAccessError> {
        if ctx.in_kernel_mode()
            && (ctx.cop0_config.raw() & 0b111) != 2
            && vaddr.wrapping_sub(RDRAM_VBASE) < RDRAM_LEN as u64
            && (vaddr & 3) == 0
        {
            let pa = vaddr as u32 & 0x1fff_ffff;
            let p = pa as usize;
            if p + 4 <= self.mem.len() {
                pre_store_guest_write(self.mem, pa, 4);
                self.mem[p..p + 4].copy_from_slice(&val.to_ne_bytes());
                watch_guest_store(self.mem, pa, 4, u64::from(val), "store_backed_word");
                Self::finish_direct_kseg_store(
                    ctx,
                    vaddr,
                    pa,
                    GuestWriteEvent::Range {
                        channel: WriterChannel::CpuInstructionStore,
                        physical_offset: pa,
                        len: 4,
                    },
                    None,
                );
                return Ok(());
            }
        }
        let translated = Self::translated_store_address(ctx, vaddr)? ^ ctx.re_xor(4);
        self.try_store_w(translated, val)
            .map_err(|_| DataAccessError::Unbacked { vaddr })?;
        crate::cpi::data_access(ctx, vaddr, DataAccessKind::Store);
        Ok(())
    }

    /// Checked SH.
    #[inline]
    pub fn try_store_h(&mut self, vaddr: u64, rt: u32) -> Result<(), u64> {
        assert_eq!(vaddr & 1, 0, "unaligned SH at {vaddr:#018x}");
        if Self::write_mmio_lane(vaddr, 2, rt) {
            return Ok(());
        }
        if self.virtual_range_backed(vaddr, 2, 2) {
            self.store_h(vaddr, rt);
            Ok(())
        } else {
            Err(vaddr)
        }
    }

    pub fn try_store_h_translated(
        &mut self,
        ctx: &RecompContext,
        vaddr: u64,
        rt: u32,
    ) -> Result<(), DataAccessError> {
        if ctx.in_kernel_mode()
            && (ctx.cop0_config.raw() & 0b111) != 2
            && vaddr.wrapping_sub(RDRAM_VBASE) < RDRAM_LEN as u64
            && (vaddr & 1) == 0
        {
            let pa = vaddr as u32 & 0x1fff_ffff;
            let val = rt as u16;
            let p = (pa as usize) ^ 2;
            if p + 2 <= self.mem.len() {
                pre_store_guest_write(self.mem, pa, 2);
                self.mem[p..p + 2].copy_from_slice(&val.to_ne_bytes());
                watch_guest_store(self.mem, pa, 2, u64::from(val), "store_h");
                Self::finish_direct_kseg_store(
                    ctx,
                    vaddr,
                    pa,
                    GuestWriteEvent::NonRdpWrite16 {
                        channel: WriterChannel::CpuInstructionStore,
                        logical_offset: pa,
                        value: val,
                    },
                    None,
                );
                return Ok(());
            }
        }
        let translated = Self::translated_store_address(ctx, vaddr)? ^ ctx.re_xor(6);
        self.try_store_h(translated, rt)
            .map_err(|_| DataAccessError::Unbacked { vaddr })?;
        crate::cpi::data_access(ctx, vaddr, DataAccessKind::Store);
        Ok(())
    }

    /// Checked SB.
    #[inline]
    pub fn try_store_b(&mut self, vaddr: u64, rt: u32) -> Result<(), u64> {
        if Self::write_mmio_lane(vaddr, 1, rt) {
            return Ok(());
        }
        if self.virtual_range_backed(vaddr, 3, 1) {
            self.store_b(vaddr, rt);
            Ok(())
        } else {
            Err(vaddr)
        }
    }

    pub fn try_store_b_translated(
        &mut self,
        ctx: &RecompContext,
        vaddr: u64,
        rt: u32,
    ) -> Result<(), DataAccessError> {
        if ctx.in_kernel_mode()
            && (ctx.cop0_config.raw() & 0b111) != 2
            && vaddr.wrapping_sub(RDRAM_VBASE) < RDRAM_LEN as u64
        {
            let pa = vaddr as u32 & 0x1fff_ffff;
            let val = rt as u8;
            let p = (pa as usize) ^ 3;
            if p < self.mem.len() {
                pre_store_guest_write(self.mem, pa, 1);
                self.mem[p] = val;
                watch_guest_store(self.mem, pa, 1, u64::from(val), "store_b");
                Self::finish_direct_kseg_store(
                    ctx,
                    vaddr,
                    pa,
                    GuestWriteEvent::Range {
                        channel: WriterChannel::CpuInstructionStore,
                        physical_offset: pa,
                        len: 1,
                    },
                    None,
                );
                return Ok(());
            }
        }
        let translated = Self::translated_store_address(ctx, vaddr)? ^ ctx.re_xor(7);
        self.try_store_b(translated, rt)
            .map_err(|_| DataAccessError::Unbacked { vaddr })?;
        crate::cpi::data_access(ctx, vaddr, DataAccessKind::Store);
        Ok(())
    }

    /// Checked SWL using the full 64-bit source register.
    #[inline]
    pub fn try_store_wl_reg(&mut self, vaddr: u64, val: u64) -> Result<(), u64> {
        if Self::write_bus_wl(vaddr, val) {
            return Ok(());
        }
        if self.word_backed(vaddr & !0x3) {
            self.store_wl_reg(vaddr, val);
            Ok(())
        } else {
            Err(vaddr)
        }
    }

    /// Checked SWL (reads and writes the aligned word it straddles).
    #[inline]
    pub fn try_store_wl(&mut self, vaddr: u64, val: u32) -> Result<(), u64> {
        self.try_store_wl_reg(vaddr, u64::from(val))
    }

    pub fn try_store_wl_translated(
        &mut self,
        ctx: &RecompContext,
        vaddr: u64,
        val: u64,
    ) -> Result<(), DataAccessError> {
        let translated = Self::translated_store_address(ctx, vaddr)? ^ ctx.re_xor(7);
        self.try_store_wl_reg(translated, val)
            .map_err(|_| DataAccessError::Unbacked { vaddr })?;
        crate::cpi::data_access(ctx, vaddr, DataAccessKind::Store);
        Ok(())
    }

    /// Checked SWR.
    #[inline]
    pub fn try_store_wr(&mut self, vaddr: u64, val: u32) -> Result<(), u64> {
        if Self::write_bus_wr(vaddr, val) {
            return Ok(());
        }
        if self.word_backed(vaddr & !0x3) {
            self.store_wr(vaddr, val);
            Ok(())
        } else {
            Err(vaddr)
        }
    }

    pub fn try_store_wr_translated(
        &mut self,
        ctx: &RecompContext,
        vaddr: u64,
        val: u32,
    ) -> Result<(), DataAccessError> {
        let translated = Self::translated_store_address(ctx, vaddr)? ^ ctx.re_xor(7);
        self.try_store_wr(translated, val)
            .map_err(|_| DataAccessError::Unbacked { vaddr })?;
        crate::cpi::data_access(ctx, vaddr, DataAccessKind::Store);
        Ok(())
    }

    /// Checked SD/SCD (aligned doubleword).
    #[inline]
    pub fn try_store_d(&mut self, vaddr: u64, val: u64) -> Result<(), u64> {
        if self.dword_backed(vaddr) {
            self.store_d(vaddr, val);
            Ok(())
        } else if Self::write_mmio_dword(vaddr, val) {
            Ok(())
        } else {
            Err(vaddr)
        }
    }

    pub fn try_store_d_translated(
        &mut self,
        ctx: &RecompContext,
        vaddr: u64,
        val: u64,
    ) -> Result<(), DataAccessError> {
        if ctx.in_kernel_mode()
            && (ctx.cop0_config.raw() & 0b111) != 2
            && vaddr.wrapping_sub(RDRAM_VBASE) < RDRAM_LEN as u64
            && (vaddr & 7) == 0
        {
            let pa = vaddr as u32 & 0x1fff_ffff;
            let p = pa as usize;
            if p + 8 <= self.mem.len() {
                pre_store_guest_write(self.mem, pa, 8);
                self.mem[p + 4..p + 8].copy_from_slice(&(val as u32).to_ne_bytes());
                self.mem[p..p + 4].copy_from_slice(&((val >> 32) as u32).to_ne_bytes());
                watch_guest_store(self.mem, pa, 8, val, "store_d");
                Self::finish_direct_kseg_store(
                    ctx,
                    vaddr,
                    pa,
                    GuestWriteEvent::Range {
                        channel: WriterChannel::CpuInstructionStore,
                        physical_offset: pa,
                        len: 8,
                    },
                    None,
                );
                return Ok(());
            }
        }
        let translated = Self::translated_store_address(ctx, vaddr)?;
        self.try_store_d(translated, val)
            .map_err(|_| DataAccessError::Unbacked { vaddr })?;
        crate::cpi::data_access(ctx, vaddr, DataAccessKind::Store);
        Ok(())
    }

    /// Checked SDL.
    #[inline]
    pub fn try_store_dl(&mut self, vaddr: u64, val: u64) -> Result<(), u64> {
        if Self::write_rdram_bus_dl(vaddr, val) {
            return Ok(());
        }
        if self.dword_backed(vaddr & !0x7) {
            self.store_dl(vaddr, val);
            Ok(())
        } else {
            Err(vaddr)
        }
    }

    pub fn try_store_dl_translated(
        &mut self,
        ctx: &RecompContext,
        vaddr: u64,
        val: u64,
    ) -> Result<(), DataAccessError> {
        let translated = Self::translated_store_address(ctx, vaddr)? ^ ctx.re_xor(7);
        self.try_store_dl(translated, val)
            .map_err(|_| DataAccessError::Unbacked { vaddr })?;
        crate::cpi::data_access(ctx, vaddr, DataAccessKind::Store);
        Ok(())
    }

    /// Checked SDR.
    #[inline]
    pub fn try_store_dr(&mut self, vaddr: u64, val: u64) -> Result<(), u64> {
        if Self::write_rdram_bus_dr(vaddr, val) {
            return Ok(());
        }
        if self.dword_backed(vaddr & !0x7) {
            self.store_dr(vaddr, val);
            Ok(())
        } else {
            Err(vaddr)
        }
    }

    pub fn try_store_dr_translated(
        &mut self,
        ctx: &RecompContext,
        vaddr: u64,
        val: u64,
    ) -> Result<(), DataAccessError> {
        let translated = Self::translated_store_address(ctx, vaddr)? ^ ctx.re_xor(7);
        self.try_store_dr(translated, val)
            .map_err(|_| DataAccessError::Unbacked { vaddr })?;
        crate::cpi::data_access(ctx, vaddr, DataAccessKind::Store);
        Ok(())
    }
}

/// Whether a CPU access to SP memory went through the data cache (KSEG0) or
/// straight over SysAD (KSEG1); it decides how a subword store reaches the
/// device word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SpMemoryCaching {
    Cached,
    Uncached,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SpMemoryAlias {
    canonical: u64,
    caching: SpMemoryCaching,
}

#[test]
fn owner_releases_poisoned_registry_on_unwind() {
    // Poisoning this process-wide registry must not affect parallel tests.
    const CHILD: &str = "RDRAM_UNWIND_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "runtime::host::owner_releases_poisoned_registry_on_unwind",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let mem = [0_u8; 4];
    let register = || RdramOwner::register(mem.as_ptr(), mem.len());
    let unwind = std::panic::catch_unwind(|| {
        let _owner = register();
        // The lock guard drops first, poisoning the registry before the owner drops.
        let _live = LIVE_RDRAM.lock().unwrap();
        panic!("unwind with live owner");
    });
    assert_eq!(
        unwind.unwrap_err().downcast_ref::<&str>(),
        Some(&"unwind with live owner")
    );
    assert!(!LIVE_RDRAM.is_poisoned());
    drop(register());
}

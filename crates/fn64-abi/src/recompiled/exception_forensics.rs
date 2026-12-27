//! Diagnostic view of guest exceptions: the faulting instruction with its
//! operands and call context, who wrote the exception vectors or a chosen
//! RDRAM range, and a no-progress cutoff.
//!
//! The sample is part of the opt-in census ([`fn64_diag::armed`]). The others
//! have their own switches, off unless set:
//!
//! - `FN64_EXC_VECTOR_WATCH`: `1` keeps the first [`DEFAULT_VECTOR_WRITES`]
//!   writes into the vector region, a larger number keeps that many.
//! - `FN64_EXC_RAM_WATCH`: physical ranges ([`parse_ranges`]) whose writers
//!   are recorded the same way, up to all of RDRAM.
//! - `FN64_EXC_STORM_CUTOFF`: `1` flags a storm after
//!   [`DEFAULT_STORM_LIMIT`] repeats, a larger number after that many.
//! - `FN64_EXC_SNAPSHOTS`: a private folder for [`machine_snapshot`]'s files.
//!
//! Everything here reads guest state and never writes it.

use super::{machine_snapshot, RsContext};
use crate::rdram_view::ProcessRdram;
use fn64_cpu_runtime::{
    CpuException, CpuFault, CpuFaultKind, GuestPc, Instruction, Rdram, StoreSite,
    WatchedWrite as WriteEvent, WriteWatchHooks, WriterChannel, EXCEPTION_VECTOR_REGION_BYTES,
};
use fn64_diag::exception::{ExceptionStorm, RdramWriter, StorePc, WatchLog, WatchedWrite};
use fn64_runtime::RdramView;
use std::cell::{Cell, RefCell};
use std::fmt::Write as _;

const DEFAULT_VECTOR_WRITES: usize = 16;
const MAX_VECTOR_WRITES: usize = 4096;
const DEFAULT_STORM_LIMIT: u64 = 100_000;
const VECTOR_RANGE: (u32, u32) = (0, EXCEPTION_VECTOR_REGION_BYTES);
const RAM_WRITES: usize = 256;
/// A range no larger than this is compared with its last known bytes at every
/// write and exception. A larger one is compared at field boundaries, sampled
/// exceptions and tracked commits, so a change found there is dated later.
const EAGER_COMPARE_BYTES: u32 = fn64_diag::exception::MAX_LISTED_RAM_BYTES;
const COMPARE_BLOCK_WORDS: usize = 256;

const STATUS_EXL: u32 = 1 << 1;
const K0: usize = 26;
const K1: usize = 27;

// ---------------------------------------------------------------- arming

/// A diagnostic count: unset, empty and `0` are off, `1` takes the default.
/// Anything else that is not a number panics, so a typo cannot pass for a
/// clean run.
fn parse_count(name: &str, value: Option<String>, default: u64) -> Option<u64> {
    match value.as_deref().map(str::trim) {
        None | Some("" | "0") => None,
        Some("1") => Some(default),
        Some(value) => Some(
            value
                .parse()
                .unwrap_or_else(|_| panic!("{name}={value:?} is not a decimal count")),
        ),
    }
}

/// Physical RDRAM ranges as `<start>..<end>[,<start>..<end>]`, in hex with an
/// optional `0x`, end exclusive. Ends must be word-aligned, ordered, inside
/// RDRAM and disjoint; anything else panics.
fn parse_ranges(name: &str, value: Option<String>, rdram_len: usize) -> Vec<(u32, u32)> {
    let value = value.as_deref().map_or("", str::trim);
    if matches!(value, "" | "0") {
        return Vec::new();
    }
    let hex = |text: &str| u32::from_str_radix(text.trim().trim_start_matches("0x"), 16).ok();
    let mut ranges: Vec<(u32, u32)> = value
        .split(',')
        .map(|range| {
            range
                .split_once("..")
                .and_then(|(start, end)| Some((hex(start)?, hex(end)?)))
                .filter(|&(start, end)| {
                    start < end && end as usize <= rdram_len && (start | end) & 3 == 0
                })
                .unwrap_or_else(|| {
                    panic!(
                        "{name}: {range:?} is not a word-aligned physical range <start>..<end> inside {rdram_len:#x} bytes of RDRAM"
                    )
                })
        })
        .collect();
    ranges.sort_unstable();
    assert!(
        ranges.windows(2).all(|pair| pair[0].1 <= pair[1].0),
        "{name}: {value:?} has overlapping ranges"
    );
    ranges
}

/// Arm what the environment asks for. The process RDRAM owner calls this once
/// the allocation is registered, before any guest instruction runs.
///
/// # Safety
/// `rdram` must address `rdram_len` live bytes until [`reset_for_session`].
pub(crate) unsafe fn arm_from_env(rdram: *mut u8, rdram_len: usize) {
    if armed() {
        return;
    }
    let vector_writes = parse_count(
        "FN64_EXC_VECTOR_WATCH",
        crate::diag_env::diag_env("FN64_EXC_VECTOR_WATCH"),
        DEFAULT_VECTOR_WRITES as u64,
    );
    let ram_ranges = parse_ranges(
        "FN64_EXC_RAM_WATCH",
        crate::diag_env::diag_env("FN64_EXC_RAM_WATCH"),
        rdram_len.min(fn64_runtime::rdram::DEFAULT_RDRAM_SIZE),
    );
    let storm_limit = parse_count(
        "FN64_EXC_STORM_CUTOFF",
        crate::diag_env::diag_env("FN64_EXC_STORM_CUTOFF"),
        DEFAULT_STORM_LIMIT,
    );
    let snapshots = crate::diag_env::diag_env("FN64_EXC_SNAPSHOTS")
        .filter(|folder| !matches!(folder.trim(), "" | "0"))
        .and_then(|folder| {
            machine_snapshot::PrivateFolder::open(folder.trim())
                .inspect_err(|why| {
                    eprintln!("[exception-forensics] WARNING: FN64_EXC_SNAPSHOTS is off: its folder {why}");
                })
                .ok()
        });
    if vector_writes.is_none()
        && ram_ranges.is_empty()
        && storm_limit.is_none()
        && snapshots.is_none()
    {
        return;
    }
    if vector_writes.is_some() || !ram_ranges.is_empty() {
        let cap = vector_writes
            .map(|cap| usize::try_from(cap).map_or(MAX_VECTOR_WRITES, |cap| cap.min(MAX_VECTOR_WRITES)));
        // SAFETY: forwarded from this function's contract.
        unsafe { arm_write_watch(rdram, rdram_len, cap, &ram_ranges) };
    }
    if let Some(limit) = storm_limit {
        arm_storm_cutoff(limit);
    }
    let snapshotting = snapshots.is_some();
    if let Some(folder) = snapshots {
        // SAFETY: forwarded from this function's contract.
        machine_snapshot::arm(folder, unsafe { ProcessRdram::new(rdram, rdram_len) });
    }
    eprintln!(
        "[exception-forensics] vector_writes={vector_writes:?} ram_ranges={ram_ranges:x?} storm_limit={storm_limit:?} snapshots={snapshotting} census_armed={}{}",
        fn64_diag::armed(),
        match (fn64_diag::armed(), snapshotting) {
            (true, _) => "",
            (false, false) => " (no --diag-census: nothing will be written)",
            (false, true) => " (no --diag-census: no exception samples; only stall and end snapshots will be written)",
        },
    );
}

/// Whether any `FN64_EXC_*` switch is on. Their records follow one timeline.
pub(crate) fn armed() -> bool {
    watching() || machine_snapshot::on() || STORM.with(|storm| storm.borrow().is_some())
}

/// Watch the vector region, keeping its first `vector_writes`, and each
/// word-aligned range of `ram_ranges`.
///
/// # Safety
/// `rdram` must address `rdram_len` live bytes until [`reset_for_session`].
pub(super) unsafe fn arm_write_watch(
    rdram: *mut u8,
    rdram_len: usize,
    vector_writes: Option<usize>,
    ram_ranges: &[(u32, u32)],
) {
    // SAFETY: forwarded from this function's contract.
    let (base, rdram) = (rdram.cast_const(), unsafe { ProcessRdram::new(rdram, rdram_len) });
    let spans: Vec<Span> = vector_writes
        .map(|_| (WatchLog::Vectors, VECTOR_RANGE))
        .into_iter()
        .chain(ram_ranges.iter().map(|&range| (WatchLog::Ram, range)))
        .map(|(log, (start, end))| {
            assert!(
                end as usize <= rdram_len,
                "exception write watch [{start:#x}, {end:#x}) exceeds RDRAM {rdram_len:#x}"
            );
            Span {
                log,
                start,
                known: live_words(rdram.view(), start, end).collect(),
            }
        })
        .collect();
    let ranges: Vec<_> = spans.iter().map(|span| (span.start, span.end())).collect();
    WATCHING.with(|watching| watching.set(true));
    WATCH.with(|watch| {
        *watch.borrow_mut() = Some(WatchState {
            registered: rdram,
            base,
            spans,
            committing: None,
            deferring: false,
            deferred: Vec::new(),
        });
    });
    if let Some(cap) = vector_writes {
        fn64_diag::exception::watch_vectors(cap);
    }
    if !ram_ranges.is_empty() {
        fn64_diag::exception::watch_ram(RAM_WRITES, ram_ranges);
    }
    fn64_cpu_runtime::set_write_watch(
        &ranges,
        Some(WriteWatchHooks {
            in_translated_code: super::execution::in_translated_dispatch,
            stored: cpu_stored,
            observe: observe_write,
        }),
    );
}

pub(super) fn arm_storm_cutoff(limit: u64) {
    fn64_diag::exception::watch_storms(limit);
    STORM.with(|storm| *storm.borrow_mut() = Some(StormDetector::new(limit)));
    ACTIVE.with(|active| active.set(true));
}

pub(crate) fn reset_for_session() {
    machine_snapshot::reset_for_session();
    fn64_cpu_runtime::set_write_watch(&[], None);
    WATCH.with(|watch| *watch.borrow_mut() = None);
    WATCHING.with(|watching| watching.set(false));
    FIELD.with(|field| field.set(0));
    STORM.with(|storm| *storm.borrow_mut() = None);
    ACTIVE.with(|active| active.set(false));
}

thread_local! {
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
    static WATCH: RefCell<Option<WatchState>> = const { RefCell::new(None) };
    /// Whether [`WATCH`] holds a state, so that an unarmed run borrows nothing.
    static WATCHING: Cell<bool> = const { Cell::new(false) };
    /// VI interrupts so far, counted only while something here is on.
    static FIELD: Cell<u64> = const { Cell::new(0) };
    static STORM: RefCell<Option<StormDetector>> = const { RefCell::new(None) };
}

pub(super) fn active_thread() -> Option<u32> {
    crate::ACTIVE_THREAD_ID.with(|cell| cell.get())
}

/// Count VI interrupts the device model just committed. The host clock calls
/// this between device commits, so a write is stamped with its own field.
pub(crate) fn note_vi_interrupts(count: u32) {
    if count == 0 || !(fn64_diag::armed() || watching() || machine_snapshot::on()) {
        return;
    }
    compare_registered(Compare::Every);
    FIELD.with(|field| field.set(field.get() + u64::from(count)));
    machine_snapshot::field_ended(current_field(), count);
}

/// The host is about to tear the session down; no guest code runs again.
pub(crate) fn note_run_ended() {
    if machine_snapshot::on() {
        compare_registered(Compare::Every);
        machine_snapshot::run_ended();
    }
}

/// The host scheduler is about to resume another coroutine.
pub(crate) fn note_host_thread_switch(from: Option<u32>, to: u32) {
    machine_snapshot::host_thread_switched(from, to);
}

fn current_field() -> u64 {
    FIELD.with(Cell::get)
}

// ------------------------------------------------------- watched writes

/// The guest words of `[start, end)`, which is word-aligned.
fn live_words(live: RdramView<'_>, start: u32, end: u32) -> impl ExactSizeIterator<Item = u32> + '_ {
    live.words(start as usize, (end - start) as usize)
        .unwrap_or_else(|| {
            panic!(
                "watched range [{start:#x}, {end:#x}) exceeds the {:#x}-byte view of RDRAM",
                live.len()
            )
        })
}

#[cfg(test)]
thread_local! {
    static REGISTERED_READS: Cell<u64> = const { Cell::new(0) };
}

/// Views taken through the registered pointer so far.
#[cfg(test)]
pub(super) fn registered_reads() -> u64 {
    REGISTERED_READS.with(Cell::get)
}

/// The watch reads RDRAM through a view the caller derives from the borrow it
/// commits through. Only a writer that itself goes through the registered
/// pointer (device DMA, the host clock's device commits) may be answered by a
/// read through that pointer, and never while a commit's borrow is live.
struct WatchState {
    /// Covers every span until the session resets (`arm_write_watch`).
    registered: ProcessRdram,
    /// Its address, which a view can be checked against without a read.
    base: *const u8,
    /// Ascending and disjoint within each log.
    spans: Vec<Span>,
    /// The writer whose [`attribute`] scope is open: it owns every change no
    /// notification names.
    committing: Option<RdramWriter>,
    /// A commit's borrow is live: notified writes wait in `deferred` for the
    /// view it ends with, in order.
    deferring: bool,
    deferred: Vec<WriteEvent>,
}

/// One watched, word-aligned physical range.
struct Span {
    log: WatchLog,
    start: u32,
    /// The range as of its last comparison.
    known: Vec<u32>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Compare {
    /// The spans, or parts of large ones, that a declared write reaches.
    Declared,
    /// And every range up to [`EAGER_COMPARE_BYTES`].
    Small,
    Every,
}

impl Span {
    fn end(&self) -> u32 {
        self.start + self.known.len() as u32 * 4
    }

    fn is_small(&self) -> bool {
        self.end() - self.start <= EAGER_COMPARE_BYTES
    }

    fn overlaps(&self, (start, end): (u32, u32)) -> bool {
        start < self.end() && self.start < end
    }

    fn word(&self, at: u32) -> Option<u32> {
        let index = at.checked_sub(self.start)? / 4;
        self.known.get(index as usize).copied()
    }

    /// Take the live words of `[start, end)` as known, and add to `runs` each
    /// run of bytes that changed outside every `declared` range.
    fn compare(
        &mut self,
        live: RdramView<'_>,
        (start, end): (u32, u32),
        declared: &[(u32, u32)],
        runs: &mut Vec<(u32, u32)>,
    ) {
        let first = start.max(self.start) & !3;
        let last = end.min(self.end()).next_multiple_of(4);
        let known = &mut self.known[((first - self.start) / 4) as usize..];
        let known = &mut known[..((last - first) / 4) as usize];
        for (block, known) in known.chunks_mut(COMPARE_BLOCK_WORDS).enumerate() {
            let base = first + (block * COMPARE_BLOCK_WORDS) as u32 * 4;
            let words = || live_words(live, base, base + known.len() as u32 * 4);
            // Most of a large range is unchanged, and this test vectorizes.
            let difference = known
                .iter()
                .zip(words())
                .fold(0, |bits, (&known, live)| bits | (known ^ live));
            if difference == 0 {
                continue;
            }
            let words = words();
            for ((known, live), at) in known.iter_mut().zip(words).zip((base..).step_by(4)) {
                let before = std::mem::replace(known, live);
                if before == live {
                    continue;
                }
                for (at, (was, is)) in
                    (at..).zip(before.to_be_bytes().into_iter().zip(live.to_be_bytes()))
                {
                    if was == is || declared.iter().any(|&(start, end)| (start..end).contains(&at)) {
                        continue;
                    }
                    match runs.last_mut() {
                        Some(run) if run.1 == at => run.1 = at + 1,
                        _ => runs.push((at, at + 1)),
                    }
                }
            }
        }
    }
}

const fn event_range(event: &WriteEvent) -> (u32, u32) {
    (
        event.physical_offset,
        event.physical_offset.saturating_add(event.len),
    )
}

impl WatchState {
    fn is_registered(&self, live: RdramView<'_>) -> bool {
        live.storage_slice(0, 0).map(<[u8]>::as_ptr) == Some(self.base)
    }

    /// Take the bytes of every `declared` range as known, and record as
    /// unnamed whatever else changed in a span compared on the way: a small
    /// one with a declared range in it is compared whole, and with
    /// `Compare::Every` they all are.
    fn compare(&mut self, live: RdramView<'_>, declared: &[(u32, u32)], compare: Compare) {
        let unnamed = self.committing.unwrap_or(RdramWriter::Undeclared);
        for log in [WatchLog::Vectors, WatchLog::Ram] {
            let mut runs = Vec::new();
            for span in self.spans.iter_mut().filter(|span| span.log == log) {
                let touched = declared.iter().any(|&range| span.overlaps(range));
                let whole = match compare {
                    Compare::Every => true,
                    Compare::Small => span.is_small(),
                    Compare::Declared => touched && span.is_small(),
                };
                if whole {
                    span.compare(live, (span.start, span.end()), declared, &mut runs);
                } else if touched {
                    for &range in declared {
                        if span.overlaps(range) {
                            span.compare(live, range, declared, &mut runs);
                        }
                    }
                }
            }
            for run in runs {
                self.record(log, unnamed, None, run);
            }
        }
    }

    /// Record writes whose bytes `live` shows, and before them any change
    /// near them that none of them covers.
    fn take_writes(&mut self, live: RdramView<'_>, events: &[WriteEvent]) {
        let declared: Vec<_> = events.iter().map(event_range).collect();
        self.compare(live, &declared, Compare::Declared);
        for event in events {
            self.record_event(event);
        }
    }

    fn with_registered(&mut self, read: impl FnOnce(&mut Self, RdramView<'_>)) {
        debug_assert!(!self.deferring, "a commit's borrow of RDRAM is live");
        #[cfg(test)]
        REGISTERED_READS.with(|reads| reads.set(reads.get() + 1));
        let registered = self.registered;
        read(self, registered.view());
    }

    /// [`Self::take_writes`] of what waited for the commit that just ended.
    fn take_deferred(&mut self, live: RdramView<'_>) {
        let events = std::mem::take(&mut self.deferred);
        if !events.is_empty() {
            self.take_writes(live, &events);
        }
    }

    /// Record one write of bytes that are known already.
    fn record_event(&self, event: &WriteEvent) {
        let store_pc = event.store_site.map(|site| match site {
            StoreSite::Exact(pc) => StorePc::Exact(pc.get()),
            StoreSite::DelaySlotBefore(next) => StorePc::DelaySlotBefore(next.get()),
            StoreSite::Unattributed => StorePc::Unattributed,
            StoreSite::HostHelper => StorePc::HostHelper,
        });
        for log in [WatchLog::Vectors, WatchLog::Ram] {
            self.record(log, writer(event.channel), store_pc, event_range(event));
        }
    }

    /// Log one write once, whatever number of `log`'s spans it overlaps.
    fn record(
        &self,
        log: WatchLog,
        writer: RdramWriter,
        store_pc: Option<StorePc>,
        (start, end): (u32, u32),
    ) {
        let spans = || self.spans.iter().filter(move |span| span.log == log);
        let Some(first) = spans().find(|span| span.overlaps((start, end))) else {
            return;
        };
        let word_at = |at| {
            spans()
                .find_map(|span| span.word(at))
                .expect("a watched word")
        };
        let from = start.max(first.start);
        let first_len = (end.min(first.end()) - from).min(4);
        let mut first_bytes = [0; 4];
        for (at, byte) in (from..from + first_len).zip(&mut first_bytes) {
            *byte = word_at(at).to_be_bytes()[(at & 3) as usize];
        }
        fn64_diag::exception::watched_write(
            log,
            WatchedWrite {
                writer,
                store_pc,
                thread: active_thread(),
                field: current_field(),
                physical: start,
                len: end - start,
                first_bytes,
                first_len: first_len as u8,
            },
            word_at,
        );
    }
}

fn with_watch<R>(act: impl FnOnce(&mut WatchState) -> R) -> Option<R> {
    if !watching() {
        return None;
    }
    WATCH.with(|watch| watch.borrow_mut().as_mut().map(act))
}

pub(super) fn watching() -> bool {
    WATCHING.with(Cell::get)
}

/// Notify each `(start, end)` physical range of one commit, in order, then
/// take their bytes from `live`, the caller's own view of what it committed.
/// The first notification already sees the bytes of every later one, so a
/// writer that commits several ranges must publish them here together.
/// Without a view the writes wait for the next one.
pub(crate) fn publish_batch(
    live: Option<RdramView<'_>>,
    ranges: impl Iterator<Item = (u32, u32)>,
    notify: impl Fn(u32, u32),
) {
    let notify_all = || ranges.for_each(|(start, end)| notify(start, end - start));
    if !watching() {
        return notify_all();
    }
    let outer = with_watch(|state| std::mem::replace(&mut state.deferring, true));
    notify_all();
    let Some(outer) = outer else { return };
    with_watch(|state| {
        state.deferring = outer;
        if let Some(live) = live.filter(|&live| state.is_registered(live)) {
            state.take_deferred(live);
        }
    });
}

/// Run one commit through `rdram` and attribute every watched byte it changes
/// to `channel`. The recompiler's own tracking names only executable bytes, so
/// without this a renderer write elsewhere would be found later with no
/// writer. A commit into other storage than the watched one is only run.
pub(crate) fn attribute<R>(
    channel: WriterChannel,
    rdram: &mut [u8],
    commit: impl FnOnce(&mut [u8]) -> R,
) -> R {
    let entered = with_watch(|state| {
        let live = RdramView::from_storage(rdram);
        state.is_registered(live).then(|| {
            state.take_deferred(live);
            state.compare(live, &[], Compare::Every);
            (
                state.committing.replace(writer(channel)),
                std::mem::replace(&mut state.deferring, true),
            )
        })
    });
    let result = commit(rdram);
    if let Some(Some((committing, deferring))) = entered {
        with_watch(|state| {
            let live = RdramView::from_storage(rdram);
            state.take_deferred(live);
            state.compare(live, &[], Compare::Every);
            (state.committing, state.deferring) = (committing, deferring);
        });
    }
    result
}

const fn writer(channel: WriterChannel) -> RdramWriter {
    match channel {
        WriterChannel::CpuInstructionStore => RdramWriter::CpuStore,
        WriterChannel::PiDma => RdramWriter::PiDma,
        WriterChannel::SiDma => RdramWriter::SiDma,
        WriterChannel::SpDma => RdramWriter::SpDma,
        WriterChannel::RspExecutionOrHleWriteback => RdramWriter::RspWriteback,
        WriterChannel::RdpRenderer => RdramWriter::RdpWrite,
        WriterChannel::HostAbi => RdramWriter::HostAbi,
        WriterChannel::BootstrapOrImport => RdramWriter::Bootstrap,
    }
}

/// A CPU store committed through `storage`: take its bytes now. Its
/// [`observe_write`] follows once its instruction is known.
fn cpu_stored(storage: &[u8], physical: u32, len: u32) -> bool {
    with_watch(|state| {
        let live = RdramView::from_storage(storage);
        let ours = state.is_registered(live);
        if ours {
            state.compare(live, &[(physical, physical + len)], Compare::Declared);
            machine_snapshot::cpu_stored(live, physical, len);
        }
        ours
    })
    .unwrap_or(false)
}

fn observe_write(event: WriteEvent) {
    with_watch(|state| {
        if event.store_site.is_some() && !state.deferring {
            return state.record_event(&event);
        }
        state.deferred.push(event);
        if !state.deferring {
            state.with_registered(WatchState::take_deferred);
        }
    });
}

/// Record changes that no notification covered, at a point where the caller
/// holds no borrow of RDRAM.
fn compare_registered(compare: Compare) {
    with_watch(|state| {
        if !state.deferring {
            state.with_registered(|state, live| {
                state.take_deferred(live);
                state.compare(live, &[], compare);
            });
        }
    });
}

// ---------------------------------------------------------------- storm

struct Entry {
    code: u32,
    epc: u32,
    vector: u32,
    nested: bool,
    gprs: [u64; 32],
    at: u64,
}

/// Counts consecutive entries of one exception that show no guest progress.
///
/// Two entries at the same site show none when both faulted with EXL set
/// within a millisecond of each other (the vector itself faults), or when the
/// general registers match apart from the kernel's `$k0`/`$k1` (the handler
/// keeps returning to the same instruction in the same state). System calls,
/// breaks, traps and coprocessor-unusable faults are deliberate outside a
/// handler, so there only the first rule applies to them. Interrupts are not
/// seen here and do not break a run.
struct StormDetector {
    limit: u64,
    last: Option<Entry>,
    consecutive: u64,
}

impl StormDetector {
    const NESTED_GAP_CYCLES: u64 = fn64_runtime::CPU_CLOCK_HZ / 1_000;

    const fn new(limit: u64) -> Self {
        Self {
            limit,
            last: None,
            consecutive: 0,
        }
    }

    /// The run length, once it exceeds the limit.
    fn enter(&mut self, entry: Entry, deliberate: bool) -> Option<u64> {
        let repeats = self.last.as_ref().is_some_and(|last| {
            let same_site =
                (last.code, last.epc, last.vector) == (entry.code, entry.epc, entry.vector);
            let vector_faults = last.nested
                && entry.nested
                && entry.at.saturating_sub(last.at) <= Self::NESTED_GAP_CYCLES;
            let same_state = !deliberate
                && (1..32)
                    .filter(|&index| index != K0 && index != K1)
                    .all(|index| last.gprs[index] == entry.gprs[index]);
            same_site && (vector_faults || same_state)
        });
        self.consecutive = if repeats { self.consecutive + 1 } else { 1 };
        self.last = Some(entry);
        (self.consecutive > self.limit).then_some(self.consecutive)
    }
}

fn check_storm(entry: Entry, exception: CpuException) {
    let (code, epc, vector, nested) = (entry.code, entry.epc, entry.vector, entry.nested);
    let deliberate = matches!(
        exception,
        CpuException::Syscall
            | CpuException::Breakpoint
            | CpuException::Trap
            | CpuException::CoprocessorUnusable
    );
    let tripped = STORM.with(|storm| {
        storm
            .borrow_mut()
            .as_mut()
            .and_then(|storm| storm.enter(entry, deliberate))
    });
    let Some(consecutive) = tripped else { return };
    if fn64_diag::exception::storm().is_none() {
        eprintln!(
            "[exception-forensics] {}: ExcCode={code} epc={epc:#010x} vector={vector:#010x} nested={nested} consecutive={consecutive}",
            ExceptionStorm::TAG
        );
        fn64_diag::exception::storm_tripped(ExceptionStorm {
            code,
            epc,
            vector,
            nested,
            thread: active_thread(),
            consecutive,
        });
    }
}

// ---------------------------------------------------------------- entry

/// Observe one architectural exception after `ctx` entered it. `status` is
/// CP0 Status as the faulting instruction saw it.
pub(super) fn observe_entry(
    fault: CpuFault,
    status: u32,
    vector: GuestPc,
    ctx: &RsContext,
    mem: &Rdram<'_>,
) {
    let CpuFaultKind::Exception {
        exception,
        epc,
        bad_vaddr,
        branch_delay,
        ..
    } = fault.kind
    else {
        return;
    };
    let code = exception.cause_code();
    if fn64_diag::armed() && !matches!(exception, CpuException::CoprocessorUnusable | CpuException::Syscall) {
        use fn64_diag::exception::{self, FirstFault, HandlerOutcome};
        match exception::first_fault() {
            None => {
                let mut before = ctx.clone();
                before.cop0_status = status;
                let after = ctx.read_fcr(31);
                exception::capture_first_fault(FirstFault {
                    pc: fault.at.pc.get(),
                    word: instruction_word(fault.at.pc, &before, mem),
                    epc: epc.get(),
                    bd: branch_delay,
                    code,
                    fcsr_before: if exception == CpuException::FloatingPoint {
                        ctx.fcsr_before_exception()
                    } else {
                        after
                    },
                    fcsr_after: after,
                });
                fn64_cpu_runtime::set_exception_return_observer(Some(machine_snapshot::exception_returned));
            }
            Some((_, HandlerOutcome::Entered)) => exception::finish_first_fault(HandlerOutcome::Reentered),
            Some(_) => {}
        }
    }
    let first_at_site = fn64_diag::guest_exception(code, epc.get(), bad_vaddr, active_thread);
    let sampled = first_at_site && exception != CpuException::CoprocessorUnusable;
    // Before the sample, which names last writers.
    with_watch(|state| {
        let live = RdramView::from_storage(mem.as_slice());
        if state.is_registered(live) {
            state.take_deferred(live);
            let compare = if sampled { Compare::Every } else { Compare::Small };
            state.compare(live, &[], compare);
        }
    });
    if sampled {
        fn64_diag::hit_with(fn64_diag::Kind::GuestException, "exc.sample", || {
            sample(
                Sampled {
                    exception,
                    pc: fault.at.pc,
                    epc,
                    branch_delay,
                    bad_vaddr,
                    status,
                },
                ctx,
                mem,
            )
        });
        let exception = machine_snapshot::ExceptionAt {
            mnemonic: mnemonic(exception),
            code,
            epc: epc.get(),
            pc: fault.at.pc.get(),
            bad_vaddr,
        };
        machine_snapshot::exception_sampled(&exception, RdramView::from_storage(mem.as_slice()));
    }
    if watching() {
        fn64_diag::exception::guest_exception_entered();
    }
    if ACTIVE.with(Cell::get) {
        check_storm(
            Entry {
                code,
                epc: epc.get(),
                vector: vector.get(),
                nested: status & STATUS_EXL != 0,
                gprs: ctx.gprs(),
                at: crate::sim_time(),
            },
            exception,
        );
    }
}

struct Sampled {
    exception: CpuException,
    /// The faulting instruction: `epc`, or `epc + 4` in a delay slot.
    pc: GuestPc,
    epc: GuestPc,
    branch_delay: bool,
    bad_vaddr: Option<u64>,
    status: u32,
}

const fn mnemonic(exception: CpuException) -> &'static str {
    match exception {
        CpuException::TlbModified => "Mod",
        CpuException::TlbRefillLoad
        | CpuException::XTlbRefillLoad
        | CpuException::TlbInvalidLoad => "TLBL",
        CpuException::TlbRefillStore
        | CpuException::XTlbRefillStore
        | CpuException::TlbInvalidStore => "TLBS",
        CpuException::AddressErrorLoad => "AdEL",
        CpuException::AddressErrorStore => "AdES",
        CpuException::Syscall => "Sys",
        CpuException::Breakpoint => "Bp",
        CpuException::ReservedInstruction => "RI",
        CpuException::CoprocessorUnusable => "CpU",
        CpuException::IntegerOverflow => "Ov",
        CpuException::Trap => "Tr",
        CpuException::FloatingPoint => "FPE",
    }
}

/// The RDRAM word at `pc`, through the TLB but with no MMIO hook, observer or
/// trap. `None` when the fetch does not translate or is not RDRAM.
fn instruction_word(pc: GuestPc, ctx: &RsContext, mem: &Rdram<'_>) -> Option<u32> {
    let physical = ctx.translate_load_address_diagnostic_v1(pc.sign_extended())?;
    mem.physical_rdram_word(physical)
}

fn sample(sampled: Sampled, ctx: &RsContext, mem: &Rdram<'_>) -> String {
    let status = sampled.status;
    // Addresses translate as they did for the faulting code: exception entry
    // sets EXL, which selects kernel mode and with it another address space.
    let ctx = &{
        let mut before = ctx.clone();
        before.cop0_status = status;
        before
    };
    let mut out = format!(
        "code={:08x} exc={} epc={:08x} bd={} exl={} cp0_epc={:08x} status={status:08x} fr={} fcsr={:08x}",
        sampled.exception.cause_code(),
        mnemonic(sampled.exception),
        sampled.epc.get(),
        u8::from(sampled.branch_delay),
        u8::from(status & STATUS_EXL != 0),
        ctx.cop0_epc as u32,
        u8::from(status & super::STATUS_FR != 0),
        ctx.read_fcr(31),
    );
    match sampled.bad_vaddr {
        Some(address) => {
            let _ = write!(out, " badvaddr={address:016x}");
        }
        None => out.push_str(" badvaddr=none"),
    }
    match instruction_word(sampled.pc, ctx, mem) {
        Some(word) => {
            let _ = write!(out, " word={word:08x}");
            push_operands(&mut out, word, &sampled, ctx, mem);
            let pc = sampled.pc.sign_extended();
            if let Some(physical) = ctx.translate_load_address_diagnostic_v1(pc) {
                let writer = fn64_diag::exception::last_write(physical);
                let _ = write!(out, " word.by={writer}");
            }
        }
        None => out.push_str(" word=unavailable"),
    }
    push_context(&mut out, &sampled, ctx, mem);
    out
}

fn push_operands(out: &mut String, word: u32, sampled: &Sampled, ctx: &RsContext, mem: &Rdram<'_>) {
    let fr = sampled.status & super::STATUS_FR != 0;
    let mut origins = String::new();
    for (name, register) in source_operands(word).into_iter().flatten() {
        match register {
            Register::Gpr(index) => {
                let _ = write!(out, " {name}=r{index}:{:016x}", ctx.r_u64(index));
            }
            Register::Fpr(FprUse { encoded, .. }) => {
                let _ = write!(out, " {name}=f{encoded}:");
                push_fpr(out, parts(register, fr), &ctx.fpr_slots());
            }
        }
        let define = |part| {
            let read = |pc| instruction_word(pc, ctx, mem);
            definition(sampled.pc, sampled.branch_delay, part, fr, read)
        };
        let mut push = |half: &str, definition: Option<Definition>| {
            if let Some(definition) = definition {
                push_definition(&mut origins, &format!("{name}{half}"), definition, ctx, mem);
            }
        };
        match parts(register, fr) {
            [low, None] => push("", low.and_then(define)),
            [low, high] => match (low.and_then(define), high.and_then(define)) {
                (Some(low), Some(high)) if low.pc == high.pc => push("", Some(low.joined(high))),
                (low, high) => {
                    push(".lo", low);
                    push(".hi", high);
                }
            },
        }
        if let Register::Gpr(index) = register {
            push_holders(&mut origins, name, ctx.r_u64(index) as u32);
        }
    }
    out.push_str(&origins);
}

/// `fgr=<n>.lo|hi:slot=<FGR>:s=<word>(<value>)` for a word, or
/// `fgr=<n>:d=<FGR>(<value>)` for a doubleword.
fn push_fpr(out: &mut String, parts: [Option<Part>; 2], slots: &[u64; 32]) {
    let _ = match parts {
        [Some(Part::Fgr { index, high }), None] => {
            let slot = slots[usize::from(index)];
            let (half, word) = if high { ("hi", (slot >> 32) as u32) } else { ("lo", slot as u32) };
            write!(out, "fgr={index}.{half}:slot={slot:016x}:s={word:08x}({:?})", f32::from_bits(word))
        }
        [Some(Part::Fgr { index, .. }), Some(_)] => {
            let slot = slots[usize::from(index)];
            write!(out, "fgr={index}:d={slot:016x}({:?})", f64::from_bits(slot))
        }
        _ => write!(out, "undefined"),
    };
}

/// `<name>.def=<pc>:<word>`, and for a load whose base register is unchanged
/// since, `<name>.mem=<physical>:<word now>:<last writer>` per word read.
fn push_definition(
    out: &mut String,
    name: &str,
    definition: Definition,
    ctx: &RsContext,
    mem: &Rdram<'_>,
) {
    let _ = write!(
        out,
        " {name}.def={:08x}:{:08x}",
        definition.pc.get(),
        definition.word
    );
    let Some(load) = definition.load else { return };
    let address = ctx
        .r_u64(load.base)
        .wrapping_add(i64::from(load.offset) as u64);
    let aligned = address & !u64::from(load.bytes - 1);
    let Some(physical) = ctx.translate_load_address_diagnostic_v1(aligned) else {
        return;
    };
    let first = physical & !3;
    let words = (first..physical + load.bytes).step_by(4);
    for at in words.filter(|at| load.supplies(at - first)) {
        let Some(now) = mem.physical_rdram_word(at) else {
            continue;
        };
        let _ = write!(
            out,
            " {name}.mem={at:08x}:{now:08x}:{}",
            fn64_diag::exception::last_write(at)
        );
    }
}

/// Smaller values, and sign extensions of them, are everywhere in memory.
const SMALLEST_SOUGHT: u32 = 0x1_0000;
const HOLDERS: usize = 4;

/// `<name>.at=<physical>:<last writer>,...[,+<more>]`: the watched words that
/// hold `value` now. A bad argument was usually loaded in some caller, out of
/// [`definition`]'s reach, and is often still where it was loaded from.
fn push_holders(out: &mut String, name: &str, value: u32) {
    if (value as i32).unsigned_abs() < SMALLEST_SOUGHT {
        return;
    }
    let holders: Vec<u32> = WATCH.with(|watch| {
        let watch = watch.borrow();
        let spans = watch.iter().flat_map(|state| &state.spans);
        spans
            .filter(|span| span.log == WatchLog::Ram)
            .flat_map(|span| (span.start..).step_by(4).zip(&span.known))
            .filter_map(|(at, &word)| (word == value).then_some(at))
            .collect()
    });
    for (index, &at) in holders.iter().take(HOLDERS).enumerate() {
        let writer = fn64_diag::exception::last_write(at);
        let _ = match index {
            0 => write!(out, " {name}.at={at:08x}:{writer}"),
            _ => write!(out, ",{at:08x}:{writer}"),
        };
    }
    if holders.len() > HOLDERS {
        let _ = write!(out, ",+{}", holders.len() - HOLDERS);
    }
}

/// Call context of every sample, whether or not the word was readable.
fn push_context(out: &mut String, sampled: &Sampled, ctx: &RsContext, mem: &Rdram<'_>) {
    let _ = write!(out, " field={}", current_field());
    for (name, index) in [("ra", 31), ("sp", 29), ("a0", 4), ("a1", 5), ("a2", 6), ("a3", 7)] {
        let _ = write!(out, " {name}={:016x}", ctx.r_u64(index));
    }
    out.push_str(" gpr=");
    for (index, value) in ctx.gprs().into_iter().enumerate() {
        let separator = if index > 0 { "," } else { "" };
        let _ = write!(out, "{separator}{:08x}", value as u32);
    }
    push_code(out, "code", sampled.pc, CODE_BEFORE, CODE_AFTER, ctx, mem);
    let caller = GuestPc::new(ctx.r_u64(31) as u32 & !3);
    push_code(out, "caller", caller, CALLER_BEFORE, CALLER_AFTER, ctx, mem);
    out.push_str(" xfer=");
    let transfers = ctx.recent_indirect_transfers();
    let skipped = transfers.len().saturating_sub(TRANSFERS);
    for (index, transfer) in transfers.skip(skipped).enumerate() {
        let separator = if index > 0 { "," } else { "" };
        let _ = write!(
            out,
            "{separator}{:08x}>{:08x}",
            transfer.source_pc, transfer.target_pc
        );
        if let Some(link) = transfer.link_pc {
            let _ = write!(out, "/{link:08x}");
        }
    }
}

const CODE_BEFORE: u32 = 16;
const CODE_AFTER: u32 = 8;
const CALLER_BEFORE: u32 = 16;
const CALLER_AFTER: u32 = 2;
const TRANSFERS: usize = 16;

/// `<name>=<first pc>:<word>,...`, `before` words up to `pc` and `after` from
/// it. A word that cannot be read prints as `--------`.
fn push_code(
    out: &mut String,
    name: &str,
    pc: GuestPc,
    before: u32,
    after: u32,
    ctx: &RsContext,
    mem: &Rdram<'_>,
) {
    let start = (pc.get() & !3).wrapping_sub(before * 4);
    let _ = write!(out, " {name}={start:08x}:");
    for index in 0..before + after {
        if index > 0 {
            out.push(',');
        }
        match instruction_word(GuestPc::new(start.wrapping_add(index * 4)), ctx, mem) {
            Some(word) => {
                let _ = write!(out, "{word:08x}");
            }
            None => out.push_str("--------"),
        }
    }
}

// ------------------------------------------------------------- operands

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Register {
    Gpr(u8),
    Fpr(FprUse),
}

/// A COP1 register field and what the instruction does with it, which decides
/// where the value is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FprUse {
    encoded: u8,
    access: FprAccess,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FprAccess {
    /// MFC1 MTC1 LWC1 SWC1.
    MoveSingle,
    /// DMFC1 DMTC1 LDC1 SDC1.
    MoveDouble,
    /// `fs` of single and W arithmetic, MOV.S, conversions and compares.
    SourceSingle,
    /// Their `ft`.
    PhysicalSingle,
    /// Any operand of D and L arithmetic.
    Double,
    /// `fd` of all of these. A word clears the high half, and MOV.S copies it.
    Result,
}

type Operands = [Option<(&'static str, Register)>; 2];

/// The registers `word` reads, by field (MIPS III opcode maps, VR4300 User's
/// Manual chapter 16). An encoding with no operation there reads none.
fn source_operands(word: u32) -> Operands {
    let field = |shift: u32| ((word >> shift) & 31) as u8;
    let rs = Some(("rs", Register::Gpr(field(21))));
    let rt = Some(("rt", Register::Gpr(field(16))));
    let fpr = |name, encoded, access| Some((name, Register::Fpr(FprUse { encoded, access })));
    let fs = |access| fpr("fs", field(11), access);
    let ft = |access| fpr("ft", field(16), access);
    let function = word & 0x3f;
    match word >> 26 {
        0x00 => match function {
            // SLL SRL SRA, DSLL DSRL DSRA and their +32 forms.
            0x00 | 0x02 | 0x03 | 0x38 | 0x3a | 0x3b | 0x3c | 0x3e | 0x3f => [rt, None],
            // JR JALR MTHI MTLO.
            0x08 | 0x09 | 0x11 | 0x13 => [rs, None],
            // Variable shifts, multiply/divide, three-register ALU, traps.
            0x04 | 0x06 | 0x07 | 0x14 | 0x16..=0x1f | 0x20..=0x27 | 0x2a..=0x34 | 0x36 => {
                [rs, rt]
            }
            _ => [None, None],
        },
        // REGIMM, BLEZ(L) BGTZ(L), immediate ALU except LUI, DADDI(U).
        0x01 | 0x06..=0x0e | 0x16..=0x19 => [rs, None],
        // BEQ(L) BNE(L).
        0x04 | 0x05 | 0x14 | 0x15 => [rs, rt],
        // MTC0 DMTC0.
        0x10 if matches!(field(21), 0x04 | 0x05) => [rt, None],
        0x11 if is_reserved_cop1(word) => [None, None],
        0x11 => match field(21) {
            // MFC1 DMFC1.
            0x00 => [fs(FprAccess::MoveSingle), None],
            0x01 => [fs(FprAccess::MoveDouble), None],
            // MTC1 DMTC1 CTC1.
            0x04..=0x06 => [rt, None],
            // S and D: ADD SUB MUL DIV and C.cond read both. W and L convert.
            0x10 if !(0x04..0x30).contains(&function) => {
                [fs(FprAccess::SourceSingle), ft(FprAccess::PhysicalSingle)]
            }
            0x11 if !(0x04..0x30).contains(&function) => {
                [fs(FprAccess::Double), ft(FprAccess::Double)]
            }
            0x10 | 0x14 => [fs(FprAccess::SourceSingle), None],
            0x11 | 0x15 => [fs(FprAccess::Double), None],
            _ => [None, None],
        },
        // LDL LDR LWL LWR merge into rt; integer stores, SC, SCD, SD.
        0x1a | 0x1b | 0x22 | 0x26 | 0x28..=0x2e | 0x38 | 0x3c | 0x3f => [rs, rt],
        // Loads, CACHE, LL, LWC1, LLD, LDC1, LD.
        0x20 | 0x21 | 0x23..=0x25 | 0x27 | 0x2f | 0x30 | 0x31 | 0x34 | 0x35 | 0x37 => {
            [rs, None]
        }
        // SWC1 SDC1.
        0x39 => [rs, ft(FprAccess::MoveSingle)],
        0x3d => [rs, ft(FprAccess::MoveDouble)],
        _ => [None, None],
    }
}

/// One independently written part of the register file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    Gpr(u8),
    /// The low or high 32 bits of a physical FGR.
    Fgr { index: u8, high: bool },
}

/// The parts `register` names, low half first. A word names one part, a
/// doubleword both halves of one FGR.
///
/// FR=1 reaches every FGR by its number. With FR=0 a move, load or store of a
/// word reaches the low half of an even FGR, or its high half by the odd
/// number after it, and one of a doubleword ignores the low bit. Arithmetic on
/// words reads `fs` without that bit and takes `ft` as it is, and a result of
/// either width fills the FGR that `fd` numbers.
/// This is `FprFile`'s rule in `fn64_cpu_runtime`, which cites the sources. An
/// odd doubleword operand of FR=0 arithmetic has no defined place.
fn parts(register: Register, fr: bool) -> [Option<Part>; 2] {
    let fgr = |index, high| Some(Part::Fgr { index, high });
    let FprUse { encoded, access } = match register {
        Register::Gpr(index) => return [Some(Part::Gpr(index)), None],
        Register::Fpr(used) => used,
    };
    let (even, odd) = (encoded & !1, encoded & 1 != 0);
    match access {
        FprAccess::MoveSingle if !fr => [fgr(even, odd), None],
        FprAccess::SourceSingle if !fr => [fgr(even, false), None],
        FprAccess::MoveSingle | FprAccess::SourceSingle | FprAccess::PhysicalSingle => {
            [fgr(encoded, false), None]
        }
        FprAccess::MoveDouble if !fr => [fgr(even, false), fgr(even, true)],
        FprAccess::Double if !fr && odd => [None, None],
        FprAccess::MoveDouble | FprAccess::Double | FprAccess::Result => [fgr(encoded, false), fgr(encoded, true)],
    }
}

/// The earlier instruction that produced a register's value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Definition {
    pc: GuestPc,
    word: u32,
    load: Option<Load>,
}

impl Definition {
    /// This and `other`, one instruction that wrote both halves.
    fn joined(self, other: Self) -> Self {
        let load = self.load.zip(other.load).map(|(low, high)| Load {
            upper: low.upper || high.upper,
            lower: low.lower || high.lower,
            ..low
        });
        Self { load, ..self }
    }
}

/// Where a load read, while its base register still holds the same value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Load {
    base: u8,
    offset: i16,
    /// A power of two; the access is within that many aligned bytes.
    bytes: u32,
    /// Which words of a doubleword the wanted part came from: the one at the
    /// lower address holds its upper half.
    upper: bool,
    lower: bool,
}

impl Load {
    /// Whether the word `offset` bytes into the access was wanted.
    const fn supplies(&self, offset: u32) -> bool {
        self.bytes < 8 || if offset == 0 { self.upper } else { self.lower }
    }
}

/// Find what produced `wanted` in the straight line that ends before `end`,
/// following plain moves. The search stops at a control transfer or its delay
/// slot, so nothing on the way can have run in another order, except by a
/// jump into the middle. It also stops at a reserved COP1 encoding that names
/// `wanted` as `fd`: what the guest's handler did for it is not in the words.
/// `in_delay_slot` says `end` itself is one: then the transfer before it ran
/// first, and writes at most its link register.
fn definition(
    end: GuestPc,
    in_delay_slot: bool,
    wanted: Part,
    fr: bool,
    read: impl Fn(GuestPc) -> Option<u32>,
) -> Option<Definition> {
    let mut wanted = wanted;
    let mut overwritten = 0u32;
    let mut line = 1..=CODE_BEFORE;
    if in_delay_slot {
        line.next();
        let pc = GuestPc::new(end.get().wrapping_sub(4));
        let word = read(pc)?;
        if let Some(link) = link_register(word) {
            if wanted == Part::Gpr(link) {
                return Some(Definition { pc, word, load: None });
            }
            overwritten |= 1 << link;
        }
    }
    for back in line {
        let pc = GuestPc::new(end.get().wrapping_sub(back * 4));
        let word = read(pc)?;
        let previous = read(GuestPc::new(pc.get().wrapping_sub(4)))?;
        if is_control_transfer(word) || is_control_transfer(previous) {
            return None;
        }
        let Some(register) = written_register(word) else {
            continue;
        };
        if let Register::Gpr(index) = register {
            overwritten |= 1 << index;
        }
        let written = parts(register, fr);
        // bounded-n: an instruction writes at most two halves
        let Some(half) = written.iter().position(|&part| part == Some(wanted)) else {
            continue;
        };
        if is_reserved_cop1(word) {
            return None;
        }
        if let Some(source) = move_source(word) {
            wanted = Part::Gpr(source);
            continue;
        }
        let whole = matches!(wanted, Part::Gpr(_));
        return Some(Definition {
            pc,
            word,
            load: loaded(word)
                .filter(|load| overwritten & (1 << load.base) == 0)
                .map(|load| Load {
                    upper: whole || half == 1,
                    lower: whole || half == 0,
                    ..load
                }),
        });
    }
    None
}

/// The register a control transfer writes its return address to.
const fn link_register(word: u32) -> Option<u8> {
    let register = match word >> 26 {
        // JALR.
        0x00 if word & 0x3f == 0x09 => ((word >> 11) & 31) as u8,
        // BLTZAL(L) BGEZAL(L), taken or not.
        0x01 if matches!((word >> 16) & 31, 0x10..=0x13) => 31,
        // JAL.
        0x03 => 31,
        _ => 0,
    };
    if register == 0 {
        None
    } else {
        Some(register)
    }
}

const fn is_control_transfer(word: u32) -> bool {
    const ERET: u32 = 0x4200_0018;
    match word >> 26 {
        0x00 => matches!(word & 0x3f, 0x08 | 0x09),
        // REGIMM branches; its other functions are traps.
        0x01 => !matches!((word >> 16) & 31, 0x08..=0x0e),
        0x02..=0x07 | 0x14..=0x17 => true,
        0x10 => word == ERET,
        // BC1.
        0x11 => (word >> 21) & 31 == 0x08,
        _ => false,
    }
}

/// The register an instruction that is no control transfer writes, by field
/// (same sources as [`source_operands`]). `$zero` is never written.
fn written_register(word: u32) -> Option<Register> {
    let field = |shift: u32| ((word >> shift) & 31) as u8;
    let (rt, rd) = (Register::Gpr(field(16)), Register::Gpr(field(11)));
    let fpr = |encoded, access| Register::Fpr(FprUse { encoded, access });
    let written = match word >> 26 {
        0x00 => match word & 0x3f {
            0x00 | 0x02..=0x04 | 0x06 | 0x07 | 0x10 | 0x12 | 0x14 | 0x16 | 0x17 => rd,
            0x20..=0x27 | 0x2a..=0x2f | 0x38 | 0x3a..=0x3c | 0x3e | 0x3f => rd,
            _ => return None,
        },
        // Immediate ALU, LUI, integer loads, SC and SCD.
        0x08..=0x0f | 0x18..=0x1b | 0x20..=0x27 | 0x30 | 0x34 | 0x37 | 0x38 | 0x3c => rt,
        0x10 if matches!(field(21), 0x00 | 0x01) => rt,
        0x11 => match field(21) {
            0x00..=0x02 => rt,
            // MTC1 DMTC1, then arithmetic and conversions.
            0x04 => fpr(field(11), FprAccess::MoveSingle),
            0x05 => fpr(field(11), FprAccess::MoveDouble),
            0x10 | 0x11 | 0x14 | 0x15 if word & 0x3f < 0x30 => fpr(field(6), FprAccess::Result),
            _ => return None,
        },
        0x31 => fpr(field(16), FprAccess::MoveSingle),
        0x35 => fpr(field(16), FprAccess::MoveDouble),
        _ => return None,
    };
    (written != Register::Gpr(0)).then_some(written)
}

fn is_reserved_cop1(word: u32) -> bool {
    matches!(fn64_cpu_runtime::decode(word), Instruction::ReservedCop1 { .. })
}

/// The source of `move rd, rs`: OR, ADDU or DADDU with `$zero`.
const fn move_source(word: u32) -> Option<u8> {
    if word >> 26 == 0 && matches!(word & 0x3f, 0x21 | 0x25 | 0x2d) && (word >> 16) & 31 == 0 {
        Some(((word >> 21) & 31) as u8)
    } else {
        None
    }
}

fn loaded(word: u32) -> Option<Load> {
    let bytes = match word >> 26 {
        0x20 | 0x24 => 1,
        0x21 | 0x25 => 2,
        // LW LWU LL LWC1, and LWL LWR, which stay inside one word.
        0x22 | 0x23 | 0x26 | 0x27 | 0x30 | 0x31 => 4,
        // LDL LDR LLD LDC1 LD.
        0x1a | 0x1b | 0x34 | 0x35 | 0x37 => 8,
        _ => return None,
    };
    Some(Load {
        base: ((word >> 21) & 31) as u8,
        offset: word as i16,
        bytes,
        upper: true,
        lower: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LW_T3_0_A2: u32 = 0x8ccb_0000;
    const LW_A2_0_A2: u32 = 0x8cc6_0000;
    const LUI_A2: u32 = 0x3c06_8034;
    const MOVE_T3_A1: u32 = 0x00a0_5825;
    const LW_A1_16_SP: u32 = 0x8fa5_0010;
    const JAL: u32 = 0x0c00_0000;
    const LWC1_F13_4_A0: u32 = 0xc48d_0004;
    const T3: Part = Part::Gpr(11);

    /// `definition` of `wanted` before the end of `words`, as (index, load).
    fn defined(
        words: &[u32],
        in_delay_slot: bool,
        wanted: Part,
        fr: bool,
    ) -> Option<(usize, Option<(u8, i16)>)> {
        const START: u32 = 0x8000_1000;
        let end = GuestPc::new(START + 4 * words.len() as u32);
        let read = |pc: GuestPc| {
            let index = pc.get().wrapping_sub(START) / 4;
            words.get(index as usize).copied()
        };
        definition(end, in_delay_slot, wanted, fr, read).map(|found| {
            assert_eq!(read(found.pc), Some(found.word));
            (
                (found.pc.get() - START) as usize / 4,
                found.load.map(|load| (load.base, load.offset)),
            )
        })
    }

    #[test]
    fn a_definition_is_the_last_write_in_the_same_straight_line() {
        let gpr = |words: &[u32], wanted| defined(words, false, wanted, false);
        assert_eq!(gpr(&[0, LW_T3_0_A2, 0], T3), Some((1, Some((6, 0)))));
        // Through a move, to the load behind it.
        assert_eq!(gpr(&[0, LW_A1_16_SP, MOVE_T3_A1], T3), Some((1, Some((29, 16)))));
        // The base has changed since, or the load replaced it.
        assert_eq!(gpr(&[0, LW_T3_0_A2, LUI_A2], T3), Some((1, None)));
        assert_eq!(gpr(&[0, LW_A2_0_A2], Part::Gpr(6)), Some((1, None)));
        // Not a load.
        assert_eq!(gpr(&[0, LUI_A2], Part::Gpr(6)), Some((1, None)));
        // A call may have written it, and its delay slot ran before the call.
        assert_eq!(gpr(&[0, LW_T3_0_A2, JAL, 0, 0], T3), None);
        assert_eq!(gpr(&[0, JAL, LW_T3_0_A2, 0], T3), None);
        // Never written in reach, and the unreadable word before the line.
        assert_eq!(gpr(&[0; 20], T3), None);
        assert_eq!(gpr(&[LW_T3_0_A2], T3), None);
    }

    #[test]
    fn a_delay_slot_operand_may_come_from_the_transfer_before_it() {
        const RA: Part = Part::Gpr(31);
        const LW_RA_16_SP: u32 = 0x8fbf_0010;
        const JALR_T3_A2: u32 = 0x00c0_5809;
        const JR_A2: u32 = 0x00c0_0008;
        const BGEZAL_A2: u32 = 0x04d1_0004;
        const BGEZ_A2: u32 = 0x04c1_0004;
        let slot = |words: &[u32], wanted| defined(words, true, wanted, false);
        for (transfer, link) in [(JAL, RA), (BGEZAL_A2, RA), (JALR_T3_A2, T3)] {
            assert_eq!(slot(&[0, LW_RA_16_SP, LW_T3_0_A2, transfer], link), Some((3, None)));
        }
        // These write no register, and a link leaves the others alone.
        for transfer in [JR_A2, BGEZ_A2] {
            assert_eq!(slot(&[0, LW_RA_16_SP, transfer], RA), Some((1, Some((29, 16)))));
        }
        assert_eq!(slot(&[0, LW_T3_0_A2, JAL], T3), Some((1, Some((6, 0)))));
        // The link replaced the load's base.
        const LW_T3_0_RA: u32 = 0x8feb_0000;
        assert_eq!(slot(&[0, LW_T3_0_RA, JAL], T3), Some((1, None)));
        assert_eq!(slot(&[0, LW_T3_0_RA, BGEZ_A2], T3), Some((1, Some((31, 0)))));
    }

    #[test]
    fn an_fpr_is_written_by_halves() {
        const LDC1_F12_8_A0: u32 = 0xd48c_0008;
        const MTC1_A0_F12: u32 = 0x4484_6000;
        const CVT_D_S_F12_F2: u32 = 0x4600_1321;
        const CVT_S_D_F12_F2: u32 = 0x4620_1320;
        const TRUNC_W_D_F12_F2: u32 = 0x4620_130d;
        const ADD_D_F12_F2_F4: u32 = 0x4624_1300;
        let low = |index| Part::Fgr { index, high: false };
        let high = |index| Part::Fgr { index, high: true };
        const LWC1_F12_0_A0: u32 = 0xc48c_0000;
        const LDC1_F13_8_A0: u32 = 0xd48d_0008;
        const MOV_S_F13_F2: u32 = 0x4600_1346;
        const ADD_D_F13_F2_F4: u32 = 0x4624_1340;
        // FR, the instruction, then the parts it writes among f12's and f13's.
        for (fr, word, written) in [
            (false, LWC1_F12_0_A0, &[low(12)][..]),
            (false, LWC1_F13_4_A0, &[high(12)]),
            (false, MTC1_A0_F12, &[low(12)]),
            (false, CVT_S_D_F12_F2, &[low(12), high(12)]),
            (false, TRUNC_W_D_F12_F2, &[low(12), high(12)]),
            (false, MOV_S_F13_F2, &[low(13), high(13)]),
            (false, LDC1_F12_8_A0, &[low(12), high(12)]),
            (false, LDC1_F13_8_A0, &[low(12), high(12)]),
            (false, CVT_D_S_F12_F2, &[low(12), high(12)]),
            (false, ADD_D_F12_F2_F4, &[low(12), high(12)]),
            (false, ADD_D_F13_F2_F4, &[low(13), high(13)]),
            (true, LWC1_F13_4_A0, &[low(13)]),
            (true, MOV_S_F13_F2, &[low(13), high(13)]),
            (true, LDC1_F12_8_A0, &[low(12), high(12)]),
            (true, LDC1_F13_8_A0, &[low(13), high(13)]),
            (true, CVT_D_S_F12_F2, &[low(12), high(12)]),
            (true, ADD_D_F13_F2_F4, &[low(13), high(13)]),
        ] {
            for part in [low(12), high(12), low(13), high(13)] {
                assert_eq!(
                    defined(&[0, word], false, part, fr).is_some(),
                    written.contains(&part),
                    "{word:08x} {part:?} fr={fr}"
                );
            }
        }
    }

    /// A guest's handler may emulate MOVF, MOVT, MOVZ and MOVN and step over
    /// them, which the words do not say.
    #[test]
    fn a_reserved_cop1_encoding_ends_the_search_for_what_it_may_have_written() {
        const LDC1_F12_8_A0: u32 = 0xd48c_0008;
        const LDC1_F2_8_A0: u32 = 0xd482_0008;
        let low = |index| Part::Fgr { index, high: false };
        let high = |index| Part::Fgr { index, high: true };
        // `<move>.<fmt> f12,f14` on condition 0 or `$zero`.
        for word in [0x4600_7311, 0x4601_7311, 0x4600_7312, 0x4600_7313] {
            for fr in [false, true] {
                for word in [word, word | 1 << 21] {
                    let words = [0, LDC1_F12_8_A0, LDC1_F2_8_A0, word];
                    for part in [low(12), high(12)] {
                        assert_eq!(defined(&words, false, part, fr), None, "{word:08x} {part:?} fr={fr}");
                    }
                    // What it cannot write is still found behind it.
                    assert_eq!(defined(&words, false, low(2), fr), Some((2, Some((4, 8)))));
                }
            }
        }
    }

    /// The FGR half or halves every COP1 source names, for f13 and f15.
    #[test]
    fn an_fpr_source_is_found_by_its_role_width_and_fr() {
        const MFC1_A0_F13: u32 = 0x4404_6800;
        const DMFC1_A0_F13: u32 = 0x4424_6800;
        const SWC1_F13_0_A0: u32 = 0xe48d_0000;
        const SDC1_F13_0_A0: u32 = 0xf48d_0000;
        const DIV_S_F2_F13_F15: u32 = 0x460f_6883;
        const DIV_D_F2_F13_F15: u32 = 0x462f_6883;
        const C_EQ_S_F13_F15: u32 = 0x460f_6832;
        const CVT_D_W_F2_F13: u32 = 0x4680_68a1;
        const CVT_S_L_F2_F13: u32 = 0x46a0_68a0;
        let low = |index| Part::Fgr { index, high: false };
        let high = |index| Part::Fgr { index, high: true };
        let one = |part| [Some(part), None];
        let both = |index| [Some(low(index)), Some(high(index))];
        let undefined = [None, None];
        for (word, half, full) in [
            (MFC1_A0_F13, &[one(high(12))][..], &[one(low(13))][..]),
            (SWC1_F13_0_A0, &[one(high(12))], &[one(low(13))]),
            (DMFC1_A0_F13, &[both(12)], &[both(13)]),
            (SDC1_F13_0_A0, &[both(12)], &[both(13)]),
            (DIV_S_F2_F13_F15, &[one(low(12)), one(low(15))], &[one(low(13)), one(low(15))]),
            (C_EQ_S_F13_F15, &[one(low(12)), one(low(15))], &[one(low(13)), one(low(15))]),
            (CVT_D_W_F2_F13, &[one(low(12))], &[one(low(13))]),
            (CVT_S_L_F2_F13, &[undefined], &[both(13)]),
            (DIV_D_F2_F13_F15, &[undefined, undefined], &[both(13), both(15)]),
        ] {
            for (fr, expected) in [(false, half), (true, full)] {
                let found: Vec<_> = source_operands(word)
                    .into_iter()
                    .flatten()
                    .filter(|(_, register)| matches!(register, Register::Fpr(_)))
                    .map(|(_, register)| parts(register, fr))
                    .collect();
                assert_eq!(found, expected, "{word:08x} fr={fr}");
            }
        }
    }

    #[test]
    fn ram_ranges_parse_or_panic() {
        let parse = |text: &str| parse_ranges("KNOB", Some(text.to_owned()), 0x1_0000);
        assert_eq!(parse_ranges("KNOB", None, 0x1_0000), []);
        assert_eq!(parse(""), []);
        assert_eq!(parse("0"), []);
        assert_eq!(parse("0x1000..0x1200"), [(0x1000, 0x1200)]);
        assert_eq!(
            parse(" 2000..2004, 0..1000,1000..1200"),
            [(0, 0x1000), (0x1000, 0x1200), (0x2000, 0x2004)]
        );
        assert_eq!(parse("0..10000"), [(0, 0x1_0000)]);
        for bad in [
            "1", "1000", "1000..", "1000..1000", "1200..1000", "1001..1200", "1000..1202",
            "0..10004", "0..200,100..300", "0..200,", "x..y",
        ] {
            assert!(std::panic::catch_unwind(|| parse(bad)).is_err(), "{bad:?}");
        }
    }
}

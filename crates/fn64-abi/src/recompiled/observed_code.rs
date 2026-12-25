//! Zero-timing-overhead runtime observer for Source 5 (`PlayObserved`).
//!
//! Records hot dynamic-fallback page executions off the guest clock path. Every
//! hook takes strictly read-only `&RsContext` and `&Rdram<'_>`, never touches
//! stall cycles, `Count`, `Random`, or the dynamic catalog, and uses a 32 KiB
//! L1-resident `ActivePageSlot[2048]` table keyed by `Rdram::code_page_stamp`.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};

use fn64_cpu_runtime::{
    CodePageStamp, DynamicMappedBlockViewV1, GuestPc, ObservedAddrSpace, ObservedCodeSnapshot,
    ObservedPageSnapshot, PhysicalWordAddr, Rdram, RecompContext as RsContext,
    MAX_OBSERVED_PAGES_IN_MEM, MAX_VERSIONS_PER_VA_PAGE, OBSERVED_PAGE0_BYTES,
    OBSERVED_PAGE0_OFFSET, OBSERVED_PAGE_BYTES, RDRAM_LEN,
};
use sha2::{Digest, Sha256};

const RDRAM_PAGES: usize = RDRAM_LEN / (OBSERVED_PAGE_BYTES as usize);
const EMPTY_SLOT_IDX: u32 = u32::MAX;

#[derive(Clone, Copy, Debug)]
struct ActivePageSlot {
    va_page: u32,
    entry_idx: u32,
    stamp: Option<CodePageStamp>,
}

impl ActivePageSlot {
    const EMPTY: Self = Self {
        va_page: 0,
        entry_idx: EMPTY_SLOT_IDX,
        stamp: None,
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ObservedPageKey {
    va_start: u32,
    pa_start: u32,
    byte_len: u32,
    page_sha256: [u8; 32],
}

struct ObservedPageEntry {
    va_start: u32,
    pa_start: u32,
    byte_len: u32,
    addr_space: ObservedAddrSpace,
    page_sha256: [u8; 32],
    bytes: Vec<u8>,
    executed_instructions: u64,
    executions: u64,
    admissions: u64,
    executed_word_bitmap: [u64; 16],
}

struct ObservedCodeRecorder {
    active_pages: Box<[ActivePageSlot; RDRAM_PAGES]>,
    entries: Vec<ObservedPageEntry>,
    by_key: HashMap<ObservedPageKey, u32>,
    versions_per_va: HashMap<u32, u8>,
    volatile_va_pages: BTreeSet<u32>,
    total_dynamic_instructions: u64,
    dropped_pages: u64,
}

impl ObservedCodeRecorder {
    fn new() -> Self {
        Self {
            active_pages: Box::new([ActivePageSlot::EMPTY; RDRAM_PAGES]),
            entries: Vec::new(),
            by_key: HashMap::new(),
            versions_per_va: HashMap::new(),
            volatile_va_pages: BTreeSet::new(),
            total_dynamic_instructions: 0,
            dropped_pages: 0,
        }
    }

    fn clear(&mut self) {
        self.invalidate_active_cache();
        self.entries.clear();
        self.by_key.clear();
        self.versions_per_va.clear();
        self.volatile_va_pages.clear();
        self.total_dynamic_instructions = 0;
        self.dropped_pages = 0;
    }

    fn invalidate_active_cache(&mut self) {
        for slot in self.active_pages.iter_mut() {
            slot.entry_idx = EMPTY_SLOT_IDX;
            slot.stamp = None;
        }
    }

    fn snapshot(&self) -> ObservedCodeSnapshot {
        let pages = self
            .entries
            .iter()
            .filter(|entry| {
                !self.volatile_va_pages.contains(&entry.va_start)
                    && !self.volatile_va_pages.contains(&(entry.va_start & !0xfff))
            })
            .map(|entry| ObservedPageSnapshot {
                va_start: entry.va_start,
                pa_start: entry.pa_start,
                byte_len: entry.byte_len,
                addr_space: entry.addr_space,
                page_sha256: entry.page_sha256,
                bytes: entry.bytes.clone(),
                executed_instructions: entry.executed_instructions,
                executions: entry.executions,
                admissions: entry.admissions,
                executed_word_bitmap: entry.executed_word_bitmap,
            })
            .collect();
        ObservedCodeSnapshot {
            pages,
            volatile_va_pages: self.volatile_va_pages.iter().copied().collect(),
            total_dynamic_instructions: self.total_dynamic_instructions,
            dropped_pages: self.dropped_pages,
        }
    }

    #[inline]
    fn record_page_hit(
        &mut self,
        va_pc: u32,
        pa_first: u32,
        retired: u32,
        newly_admitted: bool,
        word_pas: impl Iterator<Item = PhysicalWordAddr>,
        mem: &Rdram<'_>,
    ) {
        if retired == 0 {
            return;
        }
        let pa_page = pa_first & !0xfff;
        let page_idx = (pa_page >> 12) as usize;
        if page_idx >= RDRAM_PAGES {
            return;
        }
        // Page 0 reserves [0x000..0x400) for exception vectors & IPL3/OS globals.
        if pa_page == 0 && pa_first < OBSERVED_PAGE0_OFFSET {
            return;
        }
        let va_page = va_pc & !0xfff;
        let (va_start, pa_start, byte_len) = if pa_page == 0 {
            (
                va_page.wrapping_add(OBSERVED_PAGE0_OFFSET),
                OBSERVED_PAGE0_OFFSET,
                OBSERVED_PAGE0_BYTES,
            )
        } else {
            (va_page, pa_page, OBSERVED_PAGE_BYTES)
        };

        self.total_dynamic_instructions = self
            .total_dynamic_instructions
            .saturating_add(u64::from(retired));

        let stamp = mem.code_page_stamp(pa_page);
        let slot = &self.active_pages[page_idx];
        if slot.entry_idx != EMPTY_SLOT_IDX
            && slot.va_page == va_page
            && stamp.is_some()
            && slot.stamp == stamp
        {
            let entry = &mut self.entries[slot.entry_idx as usize];
            entry.executed_instructions = entry
                .executed_instructions
                .saturating_add(u64::from(retired));
            entry.executions = entry.executions.saturating_add(1);
            if newly_admitted {
                entry.admissions = entry.admissions.saturating_add(1);
            }
            // Fast path: once a block's entry word is marked for this unchanged
            // `CodePageStamp` (and it was not newly admitted), all of its words
            // were already recorded into `executed_word_bitmap`.
            let first_word = ((pa_first & 0xfff) >> 2) as usize;
            if newly_admitted
                || (entry.executed_word_bitmap[first_word >> 6] & (1u64 << (first_word & 63))) == 0
            {
                mark_page_words(&mut entry.executed_word_bitmap, pa_page, word_pas);
            }
            return;
        }

        self.record_page_slow(
            page_idx,
            va_page,
            va_start,
            pa_page,
            pa_start,
            byte_len,
            stamp,
            retired,
            newly_admitted,
            word_pas,
            mem,
        );
    }

    #[allow(clippy::too_many_arguments)]
    #[cold]
    fn record_page_slow(
        &mut self,
        page_idx: usize,
        va_page: u32,
        va_start: u32,
        pa_page: u32,
        pa_start: u32,
        byte_len: u32,
        stamp: Option<CodePageStamp>,
        retired: u32,
        newly_admitted: bool,
        word_pas: impl Iterator<Item = PhysicalWordAddr>,
        mem: &Rdram<'_>,
    ) {
        if self.volatile_va_pages.contains(&va_start) || self.volatile_va_pages.contains(&va_page) {
            self.active_pages[page_idx] = ActivePageSlot::EMPTY;
            return;
        }
        let Some(addr_space) = ObservedAddrSpace::classify(va_start, pa_start, byte_len) else {
            self.active_pages[page_idx] = ActivePageSlot::EMPTY;
            return;
        };
        let mut raw = [0u8; OBSERVED_PAGE_BYTES as usize];
        if !mem.copy_physical_page_into(pa_page, &mut raw) {
            self.active_pages[page_idx] = ActivePageSlot::EMPTY;
            return;
        }
        let slice = if pa_page == 0 {
            &raw[OBSERVED_PAGE0_OFFSET as usize..]
        } else {
            &raw[..]
        };
        let page_sha256: [u8; 32] = Sha256::digest(slice).into();
        let key = ObservedPageKey {
            va_start,
            pa_start,
            byte_len,
            page_sha256,
        };

        if let Some(&entry_idx) = self.by_key.get(&key) {
            let entry = &mut self.entries[entry_idx as usize];
            entry.executed_instructions = entry
                .executed_instructions
                .saturating_add(u64::from(retired));
            entry.executions = entry.executions.saturating_add(1);
            if newly_admitted {
                entry.admissions = entry.admissions.saturating_add(1);
            }
            mark_page_words(&mut entry.executed_word_bitmap, pa_page, word_pas);
            self.active_pages[page_idx] = ActivePageSlot {
                va_page,
                stamp,
                entry_idx,
            };
            return;
        }

        let versions = self.versions_per_va.entry(va_start).or_insert(0);
        if *versions >= MAX_VERSIONS_PER_VA_PAGE {
            self.volatile_va_pages.insert(va_start);
            self.active_pages[page_idx] = ActivePageSlot::EMPTY;
            return;
        }
        if self.entries.len() >= MAX_OBSERVED_PAGES_IN_MEM {
            self.dropped_pages = self.dropped_pages.saturating_add(1);
            self.active_pages[page_idx] = ActivePageSlot::EMPTY;
            return;
        }

        *versions += 1;
        let entry_idx = self.entries.len() as u32;
        let mut bitmap = [0u64; 16];
        mark_page_words(&mut bitmap, pa_page, word_pas);
        self.entries.push(ObservedPageEntry {
            va_start,
            pa_start,
            byte_len,
            addr_space,
            page_sha256,
            bytes: slice.to_vec(),
            executed_instructions: u64::from(retired),
            executions: 1,
            admissions: u64::from(newly_admitted).max(1),
            executed_word_bitmap: bitmap,
        });
        self.by_key.insert(key, entry_idx);
        self.active_pages[page_idx] = ActivePageSlot {
            va_page,
            stamp,
            entry_idx,
        };
    }
}

#[inline]
fn mark_page_words(
    bitmap: &mut [u64; 16],
    pa_page: u32,
    word_pas: impl Iterator<Item = PhysicalWordAddr>,
) {
    for pa in word_pas {
        let raw = pa.get();
        if (raw & !0xfff) == pa_page {
            let word_idx = ((raw & 0xfff) >> 2) as usize;
            bitmap[word_idx >> 6] |= 1u64 << (word_idx & 63);
        }
    }
}

struct RecorderSlot {
    /// Non-null iff recording is currently enabled on this thread; points into
    /// `owner` so hot dynamic hooks pay ONE TLS load and zero `RefCell` checks.
    active_ptr: Cell<*mut ObservedCodeRecorder>,
    owner: RefCell<Option<Box<ObservedCodeRecorder>>>,
}

impl RecorderSlot {
    const fn new() -> Self {
        Self {
            active_ptr: Cell::new(std::ptr::null_mut()),
            owner: RefCell::new(None),
        }
    }
}

impl Drop for RecorderSlot {
    fn drop(&mut self) {
        self.active_ptr.set(std::ptr::null_mut());
    }
}

thread_local! {
    static OBSERVED_CODE_SLOT: RecorderSlot = const { RecorderSlot::new() };
}

/// Enable or disable runtime dynamic-page observation on this thread.
/// Enabling lazily allocates the 32 KiB L1-resident page cache.
pub fn set_observed_code_recording_enabled(enabled: bool) {
    OBSERVED_CODE_SLOT.with(|slot| {
        if enabled {
            let mut owner = slot.owner.borrow_mut();
            let recorder = owner.get_or_insert_with(|| Box::new(ObservedCodeRecorder::new()));
            let ptr: *mut ObservedCodeRecorder = &mut **recorder;
            slot.active_ptr.set(ptr);
        } else {
            slot.active_ptr.set(std::ptr::null_mut());
        }
    });
}

pub fn is_observed_code_recording_enabled() -> bool {
    OBSERVED_CODE_SLOT.with(|slot| !slot.active_ptr.get().is_null())
}

/// Clear all recorded observed pages, volatile flags, and fast-path cache slots.
pub fn reset_observed_code_recorder() {
    OBSERVED_CODE_SLOT.with(|slot| {
        if let Some(recorder) = slot.owner.borrow_mut().as_mut() {
            recorder.clear();
        }
    });
}

/// Invalidate only the fast-path `CodePageStamp` cache (preserving recorded
/// entries). Called on save-state load / undo so restored memory re-verifies
/// cleanly without mixing pre-load and post-load timelines.
pub fn invalidate_observed_code_active_cache() {
    OBSERVED_CODE_SLOT.with(|slot| {
        if let Some(recorder) = slot.owner.borrow_mut().as_mut() {
            recorder.invalidate_active_cache();
        }
    });
}

/// Clone the current observed page snapshot without clearing the recorder.
pub fn snapshot_observed_code() -> ObservedCodeSnapshot {
    OBSERVED_CODE_SLOT.with(|slot| {
        slot.owner
            .borrow()
            .as_deref()
            .map_or_else(ObservedCodeSnapshot::default, ObservedCodeRecorder::snapshot)
    })
}

/// Return the current observed page snapshot and clear the recorder.
pub fn take_observed_code() -> ObservedCodeSnapshot {
    OBSERVED_CODE_SLOT.with(|slot| {
        let mut borrow = slot.owner.borrow_mut();
        match borrow.as_deref_mut() {
            Some(recorder) => {
                let snap = recorder.snapshot();
                recorder.clear();
                snap
            }
            None => ObservedCodeSnapshot::default(),
        }
    })
}

/// Hook 1: Dynamic block/span execution (`runners.rs`), called strictly after
/// `activate_and_run_*` finishes. Read-only borrows guarantee zero guest-state
/// or clock perturbation.
#[inline]
pub(super) fn record_dynamic_block(
    va_pc: GuestPc,
    dynamic: &DynamicMappedBlockViewV1<'_>,
    ctx: &RsContext,
    mem: &Rdram<'_>,
) {
    OBSERVED_CODE_SLOT.with(|slot| {
        let ptr = slot.active_ptr.get();
        if ptr.is_null() {
            return;
        }
        let retired = dynamic.run.instructions;
        if retired == 0 || ctx.reverse_endian_active() {
            return;
        }
        let va_raw = va_pc.get();
        if !ctx.in_kernel_mode() && va_raw >= 0x8000_0000 {
            return;
        }
        let pa_first = dynamic.first_pa().get();
        let newly_admitted = dynamic.disposition().is_newly_admitted();
        let last_pa = dynamic.last_pa();

        // SAFETY: `ptr` points to the heap-allocated `Box<ObservedCodeRecorder>`
        // owned by this thread's `OBSERVED_CODE_SLOT` and is never aliased:
        // `record_dynamic_block` is strictly non-reentrant and never invokes
        // callbacks or yields coroutines while holding `&mut ObservedCodeRecorder`.
        let recorder = unsafe { &mut *ptr };
        let cross_page_delay = last_pa.filter(|pa| ((pa.get() ^ pa_first) & !0xfff) != 0);
        if let Some(delay_pa) = cross_page_delay {
            let instr_count = dynamic.instruction_physical_addrs().len() as u32;
            if instr_count > 1 && retired >= instr_count {
                let primary_retired = retired - 1;
                recorder.record_page_hit(
                    va_raw,
                    pa_first,
                    primary_retired,
                    newly_admitted,
                    dynamic.instruction_physical_addrs(),
                    mem,
                );
                let delay_va = va_raw.wrapping_add((instr_count - 1) * 4);
                recorder.record_page_hit(
                    delay_va,
                    delay_pa.get(),
                    1,
                    newly_admitted,
                    std::iter::once(delay_pa),
                    mem,
                );
                return;
            }
        }
        recorder.record_page_hit(
            va_raw,
            pa_first,
            retired,
            newly_admitted,
            dynamic.instruction_physical_addrs(),
            mem,
        );
    });
}

/// Hook 2: Issue-clock single-word stepper (`runners/stepper.rs`), called
/// strictly after a dynamic `SteppedWord::execute` retires without faulting.
#[inline]
pub(super) fn record_dynamic_word(
    va_pc: GuestPc,
    pa: u32,
    ctx: &RsContext,
    mem: &Rdram<'_>,
) {
    OBSERVED_CODE_SLOT.with(|slot| {
        let ptr = slot.active_ptr.get();
        if ptr.is_null() {
            return;
        }
        if ctx.reverse_endian_active() {
            return;
        }
        let va_raw = va_pc.get();
        if !ctx.in_kernel_mode() && va_raw >= 0x8000_0000 {
            return;
        }
        let Some(pa_word) = PhysicalWordAddr::try_new(pa) else {
            return;
        };
        // SAFETY: same thread-local, non-reentrant invariant as `record_dynamic_block`.
        let recorder = unsafe { &mut *ptr };
        recorder.record_page_hit(va_raw, pa, 1, false, std::iter::once(pa_word), mem);
    });
}

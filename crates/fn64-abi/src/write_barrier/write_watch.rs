//! The Windows half of the write barrier: kernel write tracking.
//!
//! Source: Microsoft's public Win32 reference for `VirtualAlloc`
//! (`MEM_WRITE_WATCH`), `GetWriteWatch` and `ResetWriteWatch`.
//!
//! A `MEM_WRITE_WATCH` allocation has the kernel record every page written
//! since the last reset. That is the dirty-bit escape the parent module names,
//! so nothing is ever protected and no fault handler runs. The answer has the
//! same shape as the fault-driven barrier's: a superset, in whole pages, of the
//! bytes that changed since the window opened.
//!
//! Reading and resetting are ONE call (`WRITE_WATCH_FLAG_RESET`). The reference
//! warns that a separate `ResetWriteWatch` loses any page another thread writes
//! between the two, and a lost page is a mutation the guard never sees.

use super::{coalesce_page_indices, intersect_sorted_spans, MAX_DIRTY_PAGES};

/// A host facility that remembers which pages were written.
pub(super) trait WriteWatch {
    /// Store the address of every page of `[start, start + len)` written since
    /// its last reset into `out`, resetting exactly those pages in the same
    /// operation. Returns how many were stored, at most `out.len()`, or `None`
    /// if the host refused.
    fn take_written(&self, start: usize, len: usize, out: &mut [usize]) -> Option<usize>;

    /// Forget every recorded write in `[start, start + len)`.
    fn reset(&self, start: usize, len: usize) -> bool;
}

/// What one capture learned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Capture {
    /// The watched parts of every written page were appended.
    Complete,
    /// More pages were written than the barrier tracks. Some records are
    /// already reset, so the window is lost and the caller must scan.
    Overflowed,
    /// The host would not answer, so nothing it says later can be trusted.
    Refused,
}

/// The region one barrier tracks.
pub(super) struct Region<'a> {
    /// Host address of the allocation; page indices count from here.
    pub base: usize,
    pub page: usize,
    /// Page-aligned host-address spans, ascending and disjoint.
    pub spans: &'a [(usize, usize)],
    /// Exact watched physical ranges, ascending and disjoint.
    pub watched: &'a [(u32, u32)],
}

/// Buffers reused across boundaries, so a boundary allocates nothing.
#[derive(Default)]
pub(super) struct Scratch {
    addresses: Vec<usize>,
    pages: Vec<u64>,
    page_spans: Vec<(u32, u32)>,
}

/// Close the current window: append the watched sub-ranges of every page
/// written in it to `out`, and open the next.
///
/// `out` is untouched unless the capture is [`Capture::Complete`].
pub(super) fn capture(
    watch: &impl WriteWatch,
    region: &Region<'_>,
    scratch: &mut Scratch,
    out: &mut Vec<(u32, u32)>,
) -> Capture {
    let Scratch {
        addresses,
        pages,
        page_spans,
    } = scratch;
    addresses.resize(MAX_DIRTY_PAGES, 0);
    pages.clear();
    // bounded-n: at most MAX_PROTECTED_SPANS (16) disjoint spans.
    for &(start, end) in region.spans {
        let free = &mut addresses[pages.len()..];
        let Some(written) = watch.take_written(start, end - start, free) else {
            return Capture::Refused;
        };
        // A full buffer cannot be told from a truncated one.
        if written >= free.len() {
            return Capture::Overflowed;
        }
        pages.extend(
            free[..written]
                .iter()
                .map(|&address| ((address - region.base) / region.page) as u64),
        );
    }
    if pages.is_empty() {
        return Capture::Complete;
    }
    pages.sort_unstable();
    page_spans.clear();
    coalesce_page_indices(pages, region.page, page_spans);
    intersect_sorted_spans(page_spans, region.watched, out);
    Capture::Complete
}

/// Forget every write to `spans`. `false` means the memory is not watched.
pub(super) fn reset_all(watch: &impl WriteWatch, spans: &[(usize, usize)]) -> bool {
    spans
        .iter()
        .all(|&(start, end)| watch.reset(start, end - start))
}

/// The process's own memory, as the Windows kernel tracks it.
pub(super) struct HostWatch;

#[cfg(windows)]
mod win32 {
    use super::{HostWatch, WriteWatch};
    use crate::write_barrier::page_size;
    use std::ffi::c_void;

    const MEM_COMMIT: u32 = 0x0000_1000;
    const MEM_RESERVE: u32 = 0x0000_2000;
    const MEM_RELEASE: u32 = 0x0000_8000;
    const MEM_WRITE_WATCH: u32 = 0x0020_0000;
    const PAGE_READWRITE: u32 = 0x04;
    const WRITE_WATCH_FLAG_RESET: u32 = 0x01;

    // Declared rather than pulled in as a dependency, like the parent module's
    // Darwin surface.
    #[link(name = "kernel32")]
    extern "system" {
        fn VirtualAlloc(
            address: *mut c_void,
            size: usize,
            allocation_type: u32,
            protect: u32,
        ) -> *mut c_void;
        fn VirtualFree(address: *mut c_void, size: usize, free_type: u32) -> i32;
        fn GetWriteWatch(
            flags: u32,
            base: *mut c_void,
            size: usize,
            addresses: *mut *mut c_void,
            count: *mut usize,
            granularity: *mut u32,
        ) -> u32;
        fn ResetWriteWatch(base: *mut c_void, size: usize) -> u32;
    }

    /// Zeroed, page-aligned, write-watched memory, or null.
    pub(in crate::write_barrier) fn allocate(len: usize) -> *mut u8 {
        // SAFETY: a fresh private allocation at an address the system picks.
        unsafe {
            VirtualAlloc(
                std::ptr::null_mut(),
                len,
                MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
                PAGE_READWRITE,
            )
        }
        .cast()
    }

    /// Release memory from [`allocate`].
    ///
    /// # Safety
    ///
    /// `base` came from [`allocate`], and nothing uses the memory afterwards.
    pub(in crate::write_barrier) unsafe fn free(base: *mut u8) {
        // SAFETY: the caller's obligation; MEM_RELEASE takes size 0.
        unsafe { VirtualFree(base.cast(), 0, MEM_RELEASE) };
    }

    fn written(flags: u32, start: usize, len: usize, out: &mut [usize]) -> Option<usize> {
        let mut count = out.len();
        let mut granularity = 0u32;
        // SAFETY: `out` holds `count` pointer-sized slots. The kernel checks
        // the range itself and fails on memory it does not watch.
        let status = unsafe {
            GetWriteWatch(
                flags,
                start as *mut c_void,
                len,
                out.as_mut_ptr().cast(),
                &mut count,
                &mut granularity,
            )
        };
        (status == 0 && granularity as usize == page_size()).then_some(count)
    }

    impl WriteWatch for HostWatch {
        fn take_written(&self, start: usize, len: usize, out: &mut [usize]) -> Option<usize> {
            written(WRITE_WATCH_FLAG_RESET, start, len, out)
        }

        fn reset(&self, start: usize, len: usize) -> bool {
            // SAFETY: the kernel checks the range and fails on memory it does
            // not watch; no memory contents change.
            unsafe { ResetWriteWatch(start as *mut c_void, len) == 0 }
        }
    }

    /// Pages of `[start, start + len)` recorded as written, left recorded.
    #[cfg(test)]
    pub(in crate::write_barrier) fn peek_written(start: usize, len: usize) -> usize {
        let mut out = vec![0usize; len.div_ceil(page_size())];
        written(0, start, len, &mut out).expect("the armed region must be write-watched")
    }
}

#[cfg(windows)]
pub(super) use win32::{allocate, free};
#[cfg(all(windows, test))]
pub(super) use win32::peek_written;

/// Never reached: only a Windows barrier asks. Refuses, so a path that did
/// reach it would poison and scan.
#[cfg(not(windows))]
impl WriteWatch for HostWatch {
    fn take_written(&self, _start: usize, _len: usize, _out: &mut [usize]) -> Option<usize> {
        None
    }

    fn reset(&self, _start: usize, _len: usize) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeSet;

    const PAGE: usize = 4096;

    /// The documented contract of the kernel's tracking, over imaginary memory.
    #[derive(Default)]
    struct FakeWatch {
        written: RefCell<BTreeSet<usize>>,
        refuse_from: Option<usize>,
    }

    impl FakeWatch {
        fn write(&self, address: usize) {
            self.written.borrow_mut().insert(address & !(PAGE - 1));
        }
    }

    impl WriteWatch for FakeWatch {
        fn take_written(&self, start: usize, len: usize, out: &mut [usize]) -> Option<usize> {
            if self.refuse_from.is_some_and(|from| start >= from) {
                return None;
            }
            let mut written = self.written.borrow_mut();
            let found: Vec<usize> = written
                .range(start..start + len)
                .copied()
                .take(out.len())
                .collect();
            for (slot, page) in out.iter_mut().zip(&found) {
                *slot = *page;
                written.remove(page);
            }
            Some(found.len())
        }

        fn reset(&self, start: usize, len: usize) -> bool {
            let end = start + len;
            self.written
                .borrow_mut()
                .retain(|page| !(start..end).contains(page));
            true
        }
    }

    fn take(watch: &impl WriteWatch, region: &Region<'_>) -> (Capture, Vec<(u32, u32)>) {
        let mut out = Vec::new();
        let outcome = capture(watch, region, &mut Scratch::default(), &mut out);
        (outcome, out)
    }

    fn pages(range: std::ops::Range<usize>) -> (u32, u32) {
        ((range.start * PAGE) as u32, (range.end * PAGE) as u32)
    }

    /// The barrier contract, against any implementation of the tracking.
    /// Watches pages 0-1 and 3-7 of an eight-page allocation at `base`.
    fn assert_contract(watch: &impl WriteWatch, base: usize, write: impl Fn(usize)) {
        let spans = [(base, base + 2 * PAGE), (base + 3 * PAGE, base + 8 * PAGE)];
        let watched = [pages(0..2), pages(3..8)];
        let region = Region {
            base,
            page: PAGE,
            spans: &spans,
            watched: &watched,
        };
        write(PAGE);
        assert!(reset_all(watch, &spans));
        assert_eq!(
            take(watch, &region),
            (Capture::Complete, vec![]),
            "a write before the window opened is not part of it"
        );

        write(5 * PAGE);
        write(PAGE + 9);
        write(6 * PAGE + 1);
        assert_eq!(
            take(watch, &region),
            (Capture::Complete, vec![pages(1..2), pages(5..7)])
        );
        assert_eq!(
            take(watch, &region),
            (Capture::Complete, vec![]),
            "a window's pages must not carry into the next"
        );

        write(5 * PAGE + 7);
        assert_eq!(
            take(watch, &region),
            (Capture::Complete, vec![pages(5..6)]),
            "a page reported once must be recorded again"
        );

        write(2 * PAGE + 5);
        assert_eq!(
            take(watch, &region),
            (Capture::Complete, vec![]),
            "the gap between watched spans is not the barrier's"
        );

        write(3 * PAGE + 0x20);
        let clipped = Region {
            watched: &[(3 * PAGE as u32 + 0x180, 3 * PAGE as u32 + 0x190)],
            ..region
        };
        assert_eq!(
            take(watch, &clipped).1,
            clipped.watched,
            "a written page reports only its watched bytes"
        );
    }

    #[test]
    fn the_contract_holds_over_the_model() {
        let watch = FakeWatch::default();
        let base = 0x10_0000;
        assert_contract(&watch, base, |offset| watch.write(base + offset));
    }

    /// Touches no process-wide barrier state, so unlike the parent module's
    /// live tests it needs no opt-in.
    #[cfg(windows)]
    #[test]
    fn the_contract_holds_over_the_kernel() {
        let rdram = crate::write_barrier::PageAlignedRdram::new(8 * PAGE).expect("VirtualAlloc");
        let base = rdram.as_ptr();
        assert_contract(&HostWatch, base as usize, |offset| {
            // SAFETY: `offset` is inside the eight pages `rdram` owns.
            unsafe { base.add(offset).write_volatile(0xa5) }
        });
    }

    #[cfg(windows)]
    #[test]
    fn memory_the_kernel_does_not_watch_is_refused() {
        let heap = vec![0u8; 3 * PAGE];
        let start = (heap.as_ptr() as usize).next_multiple_of(PAGE);
        assert!(!HostWatch.reset(start, PAGE));
        assert_eq!(HostWatch.take_written(start, PAGE, &mut [0; 4]), None);
    }

    #[test]
    fn a_full_buffer_overflows_even_across_spans() {
        let watch = FakeWatch::default();
        let half = MAX_DIRTY_PAGES / 2;
        let spans = [(0, half * PAGE), (half * PAGE, 2 * MAX_DIRTY_PAGES * PAGE)];
        let region = Region {
            base: 0,
            page: PAGE,
            spans: &spans,
            watched: &[pages(0..2 * MAX_DIRTY_PAGES)],
        };
        for page in 0..MAX_DIRTY_PAGES - 1 {
            watch.write(page * PAGE);
        }
        assert_eq!(
            take(&watch, &region),
            (Capture::Complete, vec![pages(0..MAX_DIRTY_PAGES - 1)])
        );
        for page in 0..MAX_DIRTY_PAGES {
            watch.write(page * PAGE);
        }
        assert_eq!(take(&watch, &region), (Capture::Overflowed, vec![]));
    }

    #[test]
    fn a_refusal_in_a_later_span_reports_nothing() {
        let watch = FakeWatch {
            refuse_from: Some(4 * PAGE),
            ..FakeWatch::default()
        };
        watch.write(PAGE);
        let region = Region {
            base: 0,
            page: PAGE,
            spans: &[(0, 2 * PAGE), (4 * PAGE, 6 * PAGE)],
            watched: &[pages(0..2), pages(4..6)],
        };
        assert_eq!(take(&watch, &region), (Capture::Refused, vec![]));
    }
}

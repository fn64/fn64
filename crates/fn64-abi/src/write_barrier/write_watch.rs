//! Windows x64. Microsoft Learn, VirtualAlloc (MEM_WRITE_WATCH), GetWriteWatch
//! (WRITE_WATCH_FLAG_RESET) and ResetWriteWatch. Only page selection changes.
//! The mutation guard still compares live bytes to the same sealed baseline.

use super::intersect_sorted_spans;
use std::ffi::c_void;

const PAGE: usize = 4096;

#[derive(Default)]
struct Pages(Vec<(u32, u32)>);

impl Pages {
    fn append(
        &mut self,
        base: usize,
        len: usize,
        granularity: u32,
        addresses: &[*mut c_void],
        watched: &[(u32, u32)],
        out: &mut Vec<(u32, u32)>,
    ) -> Option<()> {
        if granularity as usize != PAGE || addresses.len() > len.div_ceil(PAGE) {
            return None;
        }
        self.0.clear();
        for &address in addresses {
            let offset = (address as usize).checked_sub(base)?;
            if offset >= len || offset % PAGE != 0 {
                return None;
            }
            self.0.push((
                u32::try_from(offset).ok()?,
                u32::try_from(len.min(offset.checked_add(PAGE)?)).ok()?,
            ));
        }
        self.0.sort_unstable();
        if self.0.windows(2).any(|pair| pair[0] == pair[1]) {
            return None;
        }
        intersect_sorted_spans(&self.0, watched, out);
        Some(())
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
pub(super) use native::{Mapping, Watch};

#[cfg(all(windows, target_arch = "x86_64"))]
mod native {
    use super::{c_void, Pages, PAGE};
    use crate::write_barrier::DirtyOutcome;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex, Weak};
    use windows_sys::Win32::System::{
        Memory::{VirtualAlloc, VirtualFree, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE},
        SystemServices::{MEM_WRITE_WATCH, WRITE_WATCH_FLAG_RESET},
    };

    #[cfg(test)]
    use tests::{get_write_watch as GetWriteWatch, reset_write_watch as ResetWriteWatch};
    #[cfg(not(test))]
    use windows_sys::Win32::System::Memory::{GetWriteWatch, ResetWriteWatch};

    // bind receives raw addresses, including ordinary heap buffers. Only a
    // registered allocation can grant a lease, and only one reader may reset
    // its dirty bits. A lease pins the mapping against address reuse.
    static MAPPINGS: Mutex<BTreeMap<usize, Weak<Mapping>>> = Mutex::new(BTreeMap::new());

    pub(in crate::write_barrier) struct Mapping {
        pub(in crate::write_barrier) base: usize,
        len: usize,
    }

    impl Mapping {
        pub(in crate::write_barrier) fn new(len: usize) -> Option<Arc<Self>> {
            if len > u32::MAX as usize {
                return None;
            }
            // SAFETY: fresh private, zero-filled pages, no fixed address.
            let base = unsafe {
                VirtualAlloc(
                    std::ptr::null(),
                    len,
                    MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
                    PAGE_READWRITE,
                )
            };
            if base.is_null() {
                return None;
            }
            let mapping = Arc::new(Self {
                base: base as usize,
                len,
            });
            MAPPINGS
                .lock()
                .unwrap()
                .insert(mapping.base, Arc::downgrade(&mapping));
            Some(mapping)
        }

        pub(in crate::write_barrier) fn unregister(&self) {
            MAPPINGS.lock().unwrap().remove(&self.base);
        }
    }

    impl Drop for Mapping {
        fn drop(&mut self) {
            // SAFETY: last owner of the entire VirtualAlloc reservation.
            let freed = unsafe { VirtualFree(self.base as *mut _, 0, MEM_RELEASE) };
            if !std::thread::panicking() {
                assert_ne!(freed, 0, "VirtualFree failed for watched RDRAM");
            }
        }
    }

    #[derive(PartialEq)]
    enum State {
        Disarmed,
        Armed,
        Failed,
    }

    pub(in crate::write_barrier) struct Watch {
        mapping: Arc<Mapping>,
        len: usize,
        addresses: Vec<*mut c_void>,
        pages: Pages,
        state: State,
    }

    impl Watch {
        pub(in crate::write_barrier) fn bind(base: usize, len: usize) -> Option<Self> {
            let mapping = {
                let mappings = MAPPINGS.lock().unwrap();
                let entry = mappings.get(&base)?;
                if entry.strong_count() != 1 {
                    return None;
                }
                entry.upgrade()?
            };
            if len > mapping.len || len == 0 {
                return None;
            }
            // Capacity for every page, including unwatched data and a partial
            // last page. A full buffer can therefore never hide another write.
            let mut addresses = Vec::new();
            addresses.try_reserve_exact(len.div_ceil(PAGE)).ok()?;
            addresses.resize(len.div_ceil(PAGE), std::ptr::null_mut());
            Some(Self {
                mapping,
                len,
                addresses,
                pages: Pages::default(),
                state: State::Disarmed,
            })
        }

        pub(in crate::write_barrier) fn failed(&self) -> bool {
            self.state == State::Failed
        }

        pub(in crate::write_barrier) fn arm(&mut self) {
            if self.state == State::Disarmed {
                // SAFETY: pinned watched allocation. Only the boundary that
                // proved baseline equality may discard a disarmed interval.
                let result = unsafe { ResetWriteWatch(self.mapping.base as *const _, self.len) };
                self.state = if result == 0 {
                    State::Armed
                } else {
                    State::Failed
                };
            }
        }

        pub(in crate::write_barrier) fn disarm(&mut self) {
            if self.state == State::Armed {
                self.state = State::Disarmed;
            }
        }

        pub(in crate::write_barrier) fn capture(
            &mut self,
            watched: &[(u32, u32)],
            out: &mut Vec<(u32, u32)>,
        ) -> DirtyOutcome {
            if self.state != State::Armed {
                return DirtyOutcome::Unknown;
            }
            let mut count = self.addresses.len();
            let mut granularity = 0;
            // SAFETY: the lease pins the input and addresses has count slots.
            // A separate reset could erase a write between query and reset.
            let result = unsafe {
                GetWriteWatch(
                    WRITE_WATCH_FLAG_RESET,
                    self.mapping.base as *const _,
                    self.len,
                    self.addresses.as_mut_ptr(),
                    &mut count,
                    &mut granularity,
                )
            };
            if result != 0
                || self
                    .addresses
                    .get(..count)
                    .and_then(|addresses| {
                        self.pages.append(
                            self.mapping.base,
                            self.len,
                            granularity,
                            addresses,
                            watched,
                            out,
                        )
                    })
                    .is_none()
            {
                self.state = State::Failed;
                return DirtyOutcome::Unknown;
            }
            DirtyOutcome::Captured
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::write_barrier::PageAlignedRdram;
        use std::cell::Cell;
        use windows_sys::Win32::System::Memory;

        enum Probe {
            FailReset,
            FailQuery,
            AfterQuery(Box<dyn FnOnce()>),
        }

        thread_local! {
            static NEXT: Cell<Option<Probe>> = const { Cell::new(None) };
        }

        pub(super) unsafe fn reset_write_watch(base: *const c_void, len: usize) -> u32 {
            if let Some(probe) = NEXT.take() {
                assert!(matches!(probe, Probe::FailReset));
                return 1;
            }
            unsafe { Memory::ResetWriteWatch(base, len) }
        }

        pub(super) unsafe fn get_write_watch(
            flags: u32,
            base: *const c_void,
            len: usize,
            addresses: *mut *mut c_void,
            count: *mut usize,
            size: *mut u32,
        ) -> u32 {
            let probe = NEXT.take();
            if matches!(probe, Some(Probe::FailQuery)) {
                return 1;
            }
            let result = unsafe { Memory::GetWriteWatch(flags, base, len, addresses, count, size) };
            if let Some(Probe::AfterQuery(write)) = probe {
                write();
            }
            result
        }

        const RANGE: &[(u32, u32)] = &[(0, PAGE as u32)];

        fn binding() -> (PageAlignedRdram, Watch) {
            let ram = PageAlignedRdram::new(PAGE).expect("MEM_WRITE_WATCH");
            let watch = Watch::bind(ram.as_ptr() as usize, PAGE).expect("exclusive binding");
            (ram, watch)
        }

        #[test]
        fn failed_reset_requires_full_scan_until_rebind() {
            let (_ram, mut watch) = binding();
            NEXT.set(Some(Probe::FailReset));
            watch.arm();
            watch.arm();
            assert!(watch.failed());
            assert!(matches!(
                watch.capture(RANGE, &mut vec![]),
                DirtyOutcome::Unknown
            ));
        }

        #[test]
        fn failed_query_never_proves_a_clean_page() {
            let (mut ram, mut watch) = binding();
            watch.arm();
            assert!(!watch.failed());
            ram[0] = 1;
            NEXT.set(Some(Probe::FailQuery));
            assert!(matches!(
                watch.capture(RANGE, &mut vec![]),
                DirtyOutcome::Unknown
            ));
            watch.arm();
            assert!(watch.failed());
        }

        #[test]
        fn writer_immediately_after_query_belongs_to_the_next_capture() {
            let (mut ram, mut watch) = binding();
            watch.arm();
            assert!(!watch.failed());
            let (request, ready) = std::sync::mpsc::sync_channel(0);
            let (done, written) = std::sync::mpsc::sync_channel(0);
            std::thread::scope(|scope| {
                let byte = &mut ram[0];
                scope.spawn(move || {
                    // A regression that skips the query must fail, not hang the suite.
                    ready
                        .recv_timeout(std::time::Duration::from_secs(10))
                        .unwrap();
                    *byte = 1;
                    done.send(()).unwrap();
                });
                // A second ResetWriteWatch after GetWriteWatch would erase this write.
                NEXT.set(Some(Probe::AfterQuery(Box::new(move || {
                    request.send(()).unwrap();
                    written.recv().unwrap();
                }))));
                let mut spans = vec![];
                assert!(matches!(
                    watch.capture(RANGE, &mut spans),
                    DirtyOutcome::Captured
                ));
                assert!(spans.is_empty());
                assert!(matches!(
                    watch.capture(RANGE, &mut spans),
                    DirtyOutcome::Captured
                ));
                assert_eq!(spans, RANGE);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_page_subset_matches_the_full_byte_scan() {
        let len = 4 * PAGE + 17;
        let base = 0x10000;
        let watched = [(1, 11), (13, 4098), (12289, 16398)];
        let mut pages = Pages::default();
        for mask in 0..32 {
            let mut data = vec![0u8; len];
            let mut addresses = vec![];
            for i in (0..5).rev().filter(|i| mask & (1 << i) != 0) {
                let offset = i * PAGE;
                addresses.push((base + offset) as *mut c_void);
                // Include unchanged bytes and writes in an unwatched gap.
                for byte in data[offset..len.min(offset + PAGE)].iter_mut().step_by(3) {
                    *byte = 1;
                }
            }
            let mut spans = vec![];
            pages
                .append(base, len, PAGE as u32, &addresses, &watched, &mut spans)
                .unwrap();
            let changed = |ranges: &[(u32, u32)]| {
                ranges
                    .iter()
                    .flat_map(|&(lo, hi)| lo..hi)
                    .filter(|&i| data[i as usize] != 0)
                    .collect::<Vec<_>>()
            };
            assert_eq!(changed(&spans), changed(&watched), "page mask {mask}");
        }
    }

    #[test]
    fn malformed_reports_cannot_publish_a_partial_set() {
        let mut pages = Pages::default();
        let mut pending = vec![(5, 6)];
        for (granularity, offsets) in [
            (0, vec![]),
            (8192, vec![4096]),
            (4096, vec![4096, 0]),
            (4096, vec![4096, 4096]),
            (4096, vec![4096, 8193]),
            (4096, vec![4096, 12288]),
            (4096, vec![4096, 8192, 12288]),
        ] {
            let addresses: Vec<_> = offsets.into_iter().map(|i| i as *mut c_void).collect();
            assert!(pages
                .append(
                    4096,
                    8192,
                    granularity,
                    &addresses,
                    &[(0, 8192)],
                    &mut pending
                )
                .is_none());
            assert_eq!(pending, [(5, 6)]);
        }
    }
}

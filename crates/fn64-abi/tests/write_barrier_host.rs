//! The barrier's per-host defaults, observed from a non-`cfg(test)` build of
//! the library -- the unit-test binary defaults to the scan on every host.

#![cfg(feature = "recomp-rs")]

use fn64_abi::write_barrier::{default_barrier_mode, BarrierMode, ProcessRdram};

#[cfg(target_os = "macos")]
#[test]
fn macos_play_mode_defaults_to_the_mprotect_barrier() {
    assert_eq!(default_barrier_mode(), BarrierMode::Mprotect);
    if std::env::var_os("FN64_HEAP_RDRAM").is_none() {
        assert!(ProcessRdram::new(0x10000).is_page_aligned());
    }
}

#[cfg(target_os = "macos")]
#[test]
fn macos_play_mode_parallel_barriers_keep_isolated_dirty_sets() {
    use fn64_abi::write_barrier::{page_size, requested, Barrier, Dirty, PageAlignedRdram};

    if !requested() {
        return;
    }
    let page = page_size();
    let armed = std::sync::Arc::new(std::sync::Barrier::new(3));
    let torn_down = std::sync::Arc::new(std::sync::Barrier::new(3));
    std::thread::scope(|scope| {
        for worker in 0..3usize {
            let armed = std::sync::Arc::clone(&armed);
            let torn_down = std::sync::Arc::clone(&torn_down);
            scope.spawn(move || {
                let mut rdram = PageAlignedRdram::new(page * 5).expect("mmap");
                let barrier = Barrier::new(rdram.as_ptr(), rdram.len(), 0, rdram.len() as u32);
                assert!(barrier.usable());
                barrier.arm();
                armed.wait();

                let target = worker + 1;
                let expected = vec![((page * target) as u32, (page * (target + 1)) as u32)];
                rdram[page * target + 5] = (worker as u8) + 1;
                assert!(matches!(barrier.take_dirty(), Dirty::Pages(ref p) if *p == expected));

                if worker == 0 {
                    drop(barrier);
                    rdram[page * target + 6] = 0x99;
                    torn_down.wait();
                } else {
                    torn_down.wait();
                    rdram[page * target + 7] = 0x42;
                    assert!(matches!(barrier.take_dirty(), Dirty::Pages(ref p) if *p == expected));
                    barrier.force_disarm();
                }
            });
        }
    });
}

#[cfg(not(any(target_os = "macos", all(windows, target_arch = "x86_64"))))]
#[test]
fn a_host_without_an_mmu_barrier_runs_the_memcmp_scan_over_heap_rdram() {
    use fn64_abi::write_barrier::{
        active_write_tracker, Barrier, DirtyCheckOutcome, MprotectTracker, PageAlignedRdram,
        WriteTracker,
    };

    assert_eq!(default_barrier_mode(), BarrierMode::MemcmpScan);
    assert_eq!(active_write_tracker().mode(), BarrierMode::MemcmpScan);
    assert!(PageAlignedRdram::new(0x10000).is_none());

    let mut rdram = ProcessRdram::new(0x10000);
    assert!(!rdram.is_page_aligned());
    assert!(!Barrier::new(rdram.as_mut_ptr(), rdram.len(), 0, 0x10000).usable());
    assert!(
        MprotectTracker.with_dirty_spans(|outcome| outcome == DirtyCheckOutcome::FullScanRequired)
    );
}

#[cfg(all(windows, target_arch = "x86_64"))]
#[test]
fn windows_write_watch_consumes_unions_invalidates_and_rebinds() {
    use fn64_abi::write_barrier::{active_write_tracker, guard, Barrier, WriteTracker};

    assert_eq!(default_barrier_mode(), BarrierMode::WriteWatch);
    assert_eq!(active_write_tracker().mode(), BarrierMode::WriteWatch);
    let mut ram = ProcessRdram::new(0x4001);
    assert!(ram.is_page_aligned());
    assert!(ram.iter().all(|&b| b == 0));
    let ranges = [(3, 9), (12, 24), (0x3001, 0x4001)];
    guard::bind(ram.as_mut_ptr(), ram.len(), &ranges);
    assert!(guard::active());
    assert!(!Barrier::new_ranges(ram.as_mut_ptr(), ram.len(), &ranges).usable());
    guard::arm_after_proven_clean();
    assert_eq!(guard::dirty_spans(), Some(vec![]));
    ram[0x4000] = 1;
    guard::disarm_and_capture();
    ram[4] = 1;
    ram[0x2000] = 1;
    assert_eq!(
        guard::dirty_spans(),
        Some(vec![(3, 9), (12, 24), (0x4000, 0x4001)])
    );
    assert_eq!(guard::dirty_spans(), Some(vec![]));
    ram[4] = 2;
    assert_eq!(guard::dirty_spans(), Some(vec![(3, 9), (12, 24)]));
    guard::invalidate();
    ram[5] = 1;
    assert_eq!(guard::dirty_spans(), None);
    guard::arm_after_proven_clean();
    assert_eq!(guard::dirty_spans(), Some(vec![]));
    guard::bind(ram.as_mut_ptr(), ram.len(), &[(4, 6)]);
    guard::arm_after_proven_clean();
    ram[5] = 2;
    assert_eq!(guard::dirty_spans(), Some(vec![(4, 6)]));
    let mut heap = ProcessRdram::from_boxed(vec![0; 0x4001].into_boxed_slice());
    guard::bind(heap.as_mut_ptr(), heap.len(), &ranges);
    guard::arm_after_proven_clean();
    assert!(!guard::active());
    assert_eq!(guard::dirty_spans(), None);
    guard::teardown();
}

#[cfg(all(windows, target_arch = "x86_64"))]
mod native {
    use super::*;
    use fn64_abi::write_barrier::{active_write_tracker, guard, WriteTracker};

    fn armed(len: usize, ranges: &[(u32, u32)]) -> ProcessRdram {
        let mut ram = ProcessRdram::new(len);
        assert_eq!(active_write_tracker().mode(), BarrierMode::WriteWatch);
        guard::bind(ram.as_mut_ptr(), len, ranges);
        guard::arm_after_proven_clean();
        assert!(guard::active());
        assert_eq!(guard::dirty_spans(), Some(vec![]));
        ram
    }

    fn diff(live: &[u8], base: &[u8], ranges: &[(u32, u32)]) -> Vec<u32> {
        ranges
            .iter()
            .flat_map(|&(lo, hi)| lo..hi)
            .filter(|&i| live[i as usize] != base[i as usize])
            .collect()
    }

    #[test]
    fn random_writes_match_the_full_scan() {
        let mut seed = 0x9e3779b97f4a7c15u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for case in 0..60 {
            let len = 8 * 4096 + (next() % 4096) as usize;
            let ranges = [
                (5, 4090),
                (4096, 4100),
                (9000, 20481),
                (len as u32 - 200, len as u32),
            ];
            let mut ram = armed(len, &ranges);
            let mut baseline = ram.to_vec();
            for step in 0..120 {
                for _ in 0..next() % 4 {
                    ram[next() as usize % len] = next() as u8;
                }
                let action = next() % 6;
                match action {
                    0 => guard::disarm_and_capture(),
                    1 => guard::invalidate(),
                    _ => {}
                }
                for _ in 0..next() % 3 {
                    ram[next() as usize % len] = next() as u8;
                }
                let spans = guard::dirty_spans();
                if action == 1 {
                    assert_eq!(spans, None);
                } else {
                    let spans = spans.expect("unexpected scan fallback");
                    assert_eq!(
                        diff(&ram, &baseline, &spans),
                        diff(&ram, &baseline, &ranges),
                        "case {case}, step {step}"
                    );
                }
                baseline.copy_from_slice(&ram);
                guard::arm_after_proven_clean();
                assert!(guard::active());
            }
            guard::teardown();
        }
    }

    #[test]
    fn every_page_dirty_including_one_byte_tail() {
        let len = 4 * 4096 + 1;
        let mut ram = armed(len, &[(0, len as u32)]);
        ram.fill(7);
        assert_eq!(guard::dirty_spans(), Some(vec![(0, len as u32)]));
        guard::teardown();
    }

    #[test]
    fn second_thread_writes_survive_repeated_arms() {
        let mut ram = armed(8192, &[(0, 8192)]);
        std::thread::scope(|scope| {
            let (request, requests) = std::sync::mpsc::sync_channel(0);
            let (ack, replies) = std::sync::mpsc::sync_channel(0);
            scope.spawn(move || {
                for value in requests {
                    ram[4096] = value;
                    ack.send(()).unwrap();
                }
            });
            for value in 1..=128 {
                assert_eq!(guard::dirty_spans(), Some(vec![]));
                request.send(value).unwrap();
                replies.recv().unwrap();
                guard::arm_after_proven_clean();
                assert_eq!(guard::dirty_spans(), Some(vec![(4096, 8192)]));
            }
        });
        guard::teardown();
    }
}

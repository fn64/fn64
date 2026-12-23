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

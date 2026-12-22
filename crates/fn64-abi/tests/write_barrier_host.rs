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

#[cfg(not(target_os = "macos"))]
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

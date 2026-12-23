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

/// A write reaches the guard through the kernel's own tracking, at the
/// defaults a player runs with.
#[cfg(windows)]
#[test]
fn windows_play_mode_defaults_to_the_write_watch_barrier() {
    use fn64_abi::write_barrier::{
        active_write_tracker, guard, page_size, DirtyCheckOutcome, WriteTracker,
    };

    assert_eq!(default_barrier_mode(), BarrierMode::WriteWatch);
    if std::env::var_os("FN64_HEAP_RDRAM").is_some()
        || std::env::var_os("FN64_MPROTECT_BARRIER").is_some()
    {
        return;
    }
    let page = page_size();
    let mut rdram = ProcessRdram::new(8 * page);
    assert!(rdram.is_page_aligned());
    guard::bind(rdram.as_mut_ptr(), rdram.len(), &[(0, 8 * page as u32)]);
    guard::arm_after_proven_clean();
    let dirty = || {
        active_write_tracker().with_dirty_spans(|outcome| match outcome {
            DirtyCheckOutcome::DirtySpans(spans) => Some(spans.as_tuples().to_vec()),
            DirtyCheckOutcome::FullScanRequired => None,
        })
    };
    assert_eq!(dirty(), Some(vec![]));
    rdram[3 * page + 1] = 0xa5;
    assert_eq!(dirty(), Some(vec![(3 * page as u32, 4 * page as u32)]));
    assert_eq!(dirty(), Some(vec![]));
    guard::teardown();
}

#[cfg(not(any(target_os = "macos", windows)))]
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

//! Build with field-costs and enable the raw-DPC execution census. Counts
//! are cumulative across callers. Schedule gates count runs, SwitchZ counts
//! segment boundaries, and other refusals count draws. Band times are summed
//! wall intervals inside the raster closure, excluding preparation and waits.

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum StripEvent {
    TooFewPixels,
    TooFewRows,
    InlinePixels,
    ParallelDraws,
    ParallelPixels,
    PriorDraws,
    FinalDraws,
    FinalCpuDraws,
    SparseDraws,
    Fill,
    PartialColorRow,
    SwitchZ,
    EmptyZRect,
    MissingZ,
    InvalidZ,
    Unseeded,
    Singleton,
    Disabled,
    ExactStepping,
    CombinerCensus,
    DrawCensus,
    TexrectCensus,
    ComputeProbe,
    BorrowedInput,
    ClonedAccumulator,
}

impl StripEvent {
    #[inline]
    pub(super) fn record(self, _count: u64) {
        #[cfg(feature = "field-costs")]
        enabled::record(self, _count);
    }
}

pub(super) struct BandTiming {
    #[cfg(feature = "field-costs")]
    caller: Option<std::thread::ThreadId>,
}

impl BandTiming {
    #[inline]
    pub(super) fn start() -> Self {
        Self {
            #[cfg(feature = "field-costs")]
            caller: super::raw_dpc_execute_census::enabled().then(|| std::thread::current().id()),
        }
    }

    #[inline]
    pub(super) fn measure<T>(&self, run: impl FnOnce() -> T) -> T {
        #[cfg(feature = "field-costs")]
        if let Some(caller) = self.caller {
            return enabled::band(caller, run);
        }
        run()
    }
}

#[cfg(feature = "field-costs")]
mod enabled {
    use super::StripEvent;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use std::sync::Mutex;
    use std::thread::ThreadId;
    use std::time::Instant;

    static CALLER_NS: AtomicU64 = AtomicU64::new(0);
    static HELPER_NS: AtomicU64 = AtomicU64::new(0);

    pub(super) fn record(event: StripEvent, count: u64) {
        if !super::super::raw_dpc_execute_census::enabled() {
            return;
        }
        static TOTALS: Mutex<BTreeMap<StripEvent, u64>> = Mutex::new(BTreeMap::new());
        let mut totals = TOTALS.lock().expect("strip census lock");
        let total = totals.entry(event).or_default();
        let previous = *total;
        *total += count;
        if event == StripEvent::FinalDraws && *total / 10_000 != previous / 10_000 {
            eprintln!(
                "[strip-census] {totals:?} caller_ns={} helper_ns={}",
                CALLER_NS.load(Relaxed),
                HELPER_NS.load(Relaxed)
            );
        }
    }

    pub(super) fn band<T>(caller: ThreadId, run: impl FnOnce() -> T) -> T {
        let total = if caller == std::thread::current().id() {
            &CALLER_NS
        } else {
            &HELPER_NS
        };
        let start = Instant::now();
        let result = run();
        total.fetch_add(start.elapsed().as_nanos() as u64, Relaxed);
        result
    }
}

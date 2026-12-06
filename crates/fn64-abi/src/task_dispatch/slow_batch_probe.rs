//! Optional correlation of raw renderer work with an external macOS sampler.
//! With phase timing enabled, FN64_RAW_DPC_SLOW_BATCH_US selects intervals
//! meeting a positive threshold in microseconds on this worker thread.

pub(super) const LIMIT: usize = 128;

pub(super) struct Probe {
    thread_id: u64,
    threshold_ns: u64,
    not_before_ns: u64,
}

impl Probe {
    pub(super) fn configured() -> Option<Self> {
        let raw = crate::diag_env::diag_env("FN64_RAW_DPC_SLOW_BATCH_US")?;
        let threshold_ns = parse_threshold(&raw)
            .expect("FN64_RAW_DPC_SLOW_BATCH_US must be a positive microsecond count fitting u64 nanoseconds");
        let thread_id = current_thread_id();
        let skip_ms = if crate::diag_env::diag_env_present("FN64_RAW_DPC_SLOW_BATCH_SKIP_MS") {
            Some(
                crate::diag_env::diag_env("FN64_RAW_DPC_SLOW_BATCH_SKIP_MS")
                    .expect("FN64_RAW_DPC_SLOW_BATCH_SKIP_MS must be valid Unicode"),
            )
        } else {
            None
        };
        let not_before_ns = not_before(raw_ns(), skip_ms.as_deref())
            .expect("FN64_RAW_DPC_SLOW_BATCH_SKIP_MS must be a nonnegative integer in milliseconds fitting the raw clock");
        eprintln!(
            "[raw-dpc-slow-batch-armed] pid={} thread_id={thread_id} clock=CLOCK_MONOTONIC_RAW threshold_us={} limit={LIMIT} not_before_ns={not_before_ns}",
            std::process::id(), threshold_ns / 1000
        );
        Some(Self {
            thread_id,
            threshold_ns,
            not_before_ns,
        })
    }

    pub(super) fn wall_ns_if_slow(&self, start_ns: u64, finish_ns: u64) -> Option<u64> {
        let wall_ns = finish_ns
            .checked_sub(start_ns)
            .expect("raw renderer clock went backward");
        (start_ns >= self.not_before_ns && wall_ns >= self.threshold_ns).then_some(wall_ns)
    }

    pub(super) fn report(
        &self,
        ordinal: u64,
        members: usize,
        start_ns: u64,
        finish_ns: u64,
        wall_ns: u64,
        cpu: Option<std::time::Duration>,
    ) {
        let cpu_ns = cpu.map_or_else(|| "unavailable".to_owned(), |v| v.as_nanos().to_string());
        eprintln!(
            "[raw-dpc-slow-batch] ordinal={ordinal} thread_id={} clock=CLOCK_MONOTONIC_RAW start_ns={start_ns} finish_ns={finish_ns} wall_ns={wall_ns} cpu_ns={cpu_ns} members={members}",
            self.thread_id
        );
    }
}

fn not_before(armed_ns: u64, skip_ms: Option<&str>) -> Option<u64> {
    let millis = skip_ms.unwrap_or("0").parse::<u64>().ok()?;
    armed_ns.checked_add(millis.checked_mul(1_000_000)?)
}

fn parse_threshold(raw: &str) -> Option<u64> {
    raw.parse::<u64>()
        .ok()
        .filter(|&v| v > 0)?
        .checked_mul(1000)
}

#[cfg(target_os = "macos")]
fn current_thread_id() -> u64 {
    let mut thread_id = 0;
    // A null pthread_t selects the calling thread, and the output lives across the call.
    let rc = unsafe { libc::pthread_threadid_np(0, &mut thread_id) };
    assert_eq!(rc, 0, "pthread_threadid_np failed for the raw renderer");
    assert_ne!(
        thread_id, 0,
        "pthread_threadid_np returned a zero thread ID"
    );
    thread_id
}

#[cfg(target_os = "macos")]
pub(super) fn raw_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // The caller owns writable timespec storage and the kernel retains no pointer.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, &mut ts) };
    assert_eq!(
        rc,
        0,
        "raw renderer CLOCK_MONOTONIC_RAW failed: {}",
        std::io::Error::last_os_error()
    );
    assert!(
        (0..1_000_000_000).contains(&ts.tv_nsec),
        "invalid raw clock nanoseconds"
    );
    u64::try_from(ts.tv_sec)
        .ok()
        .and_then(|s| s.checked_mul(1_000_000_000))
        .and_then(|s| s.checked_add(ts.tv_nsec as u64))
        .expect("raw clock timestamp outside u64 nanoseconds")
}

#[cfg(not(target_os = "macos"))]
fn current_thread_id() -> u64 {
    panic!("FN64_RAW_DPC_SLOW_BATCH_US requires the macOS raw clock and thread ID")
}

#[cfg(not(target_os = "macos"))]
pub(super) fn raw_ns() -> u64 {
    unreachable!("raw batch probe only arms on macOS")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_batch_clock_threshold_is_positive_checked_and_inclusive() {
        assert_eq!(parse_threshold("0"), None);
        assert_eq!(parse_threshold("12000"), Some(12_000_000));
        assert_eq!(parse_threshold("nan"), None);
        assert_eq!(parse_threshold(&u64::MAX.to_string()), None);
        let p = Probe {
            thread_id: 7,
            threshold_ns: 12_000,
            not_before_ns: 0,
        };
        assert_eq!(p.wall_ns_if_slow(20, 12_019), None);
        assert_eq!(p.wall_ns_if_slow(20, 12_020), Some(12_000));
    }

    #[test]
    fn raw_batch_clock_skip_accepts_zero_and_checks_both_overflows() {
        assert_eq!(not_before(123, None), Some(123));
        assert_eq!(not_before(123, Some("0")), Some(123));
        assert_eq!(not_before(123, Some("42")), Some(42_000_123));
        for invalid in ["", "-1", "1.5", "abc", "18446744073710"] {
            assert_eq!(not_before(0, Some(invalid)), None);
        }
        assert_eq!(not_before(u64::MAX - 999_999, Some("1")), None);
        assert_eq!(not_before(u64::MAX - 1_000_000, Some("1")), Some(u64::MAX));
    }

    #[test]
    fn raw_batch_clock_skip_admits_by_start_even_when_a_batch_straddles_the_boundary() {
        let p = Probe {
            thread_id: 7,
            threshold_ns: 10,
            not_before_ns: 100,
        };
        assert_eq!(p.wall_ns_if_slow(10, 99), None);
        assert_eq!(p.wall_ns_if_slow(99, 200), None);
        assert_eq!(p.wall_ns_if_slow(100, 109), None);
        assert_eq!(p.wall_ns_if_slow(100, 110), Some(10));
        assert_eq!(p.wall_ns_if_slow(101, 112), Some(11));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn raw_batch_clock_reads_system_monotonic_time_and_current_thread() {
        let a = raw_ns();
        let own_id = current_thread_id();
        let (b, other) = std::thread::spawn(|| (raw_ns(), current_thread_id()))
            .join()
            .unwrap();
        assert!(a <= b && b <= raw_ns());
        assert_ne!(own_id, other);
    }
}

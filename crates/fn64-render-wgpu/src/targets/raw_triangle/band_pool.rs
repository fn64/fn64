//! The dedicated worker pool that rasterizes one giant triangle's scanline
//! bands in parallel.
//!
//! Rayon's global pool was the earlier parallel lane. Its workers run at the
//! default QoS, and under a full-machine build Darwin demoted them to
//! efficiency cores, so one triangle's join stalled for 73-763 ms and the
//! lane was disabled. This pool is private to the rasterizer, fixed at
//! [`BAND_THREADS`] workers named `fn64-rdp-band-N`, and each worker asks for
//! `QOS_CLASS_USER_INITIATED` -- the class the calling `fn64-rdp` worker
//! already runs at -- before it takes any job.
//!
//! The calling thread drains bands itself and the workers only help. Once the
//! calling thread finishes draining, it retires the job slot immediately and
//! waits *only* for helpers that have already claimed the job (`in_flight > 0`)
//! -- never for sleeping or busy helpers that have not woken up yet. If a
//! second caller enters while another draw owns the helpers, it drains inline
//! on its own thread with zero wait.

use std::any::Any;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};

pub(crate) const BAND_THREADS: usize = 4;
// Brief spin before kernel-parking workers on `worker_cv` so back-to-back
// giant draws within one RDP frame stay warm without excessive idle spin.
const WORKER_SPIN_ITERS: u32 = 128;

/// Runs `work` over every band, claiming them in order on the calling thread
/// and on up to [`BAND_THREADS`] helpers. Returns once every claimed band has
/// finished; after a failure is seen no thread claims another band, and one
/// of the failures is returned.
pub(crate) fn drain<I, E>(bands: I, work: impl Fn(I::Item) -> Result<(), E> + Sync) -> Result<(), E>
where
    I: Iterator,
    I::Item: Send,
    E: Send,
{
    drain_on(pool(), bands, work)
}

fn drain_on<I, E>(
    pool: &BandPool,
    bands: I,
    work: impl Fn(I::Item) -> Result<(), E> + Sync,
) -> Result<(), E>
where
    I: Iterator,
    I::Item: Send,
    E: Send,
{
    // One uncontended lock per band; the shared claim is a single atomic.
    let slots: Vec<Mutex<Option<I::Item>>> = bands.map(|band| Mutex::new(Some(band))).collect();
    let helpers = slots.len().saturating_sub(1).min(BAND_THREADS);
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let failure = Mutex::new(None);
    let run = || {
        while !failed.load(Ordering::Relaxed) {
            let Some(slot) = slots.get(next.fetch_add(1, Ordering::Relaxed)) else {
                return;
            };
            let band = slot
                .lock()
                .expect("a band panicked while claiming")
                .take()
                .expect("each band index is claimed once");
            if let Err(error) = work(band) {
                failed.store(true, Ordering::Relaxed);
                failure
                    .lock()
                    .expect("a band panicked while reporting")
                    .get_or_insert(error);
                return;
            }
        }
    };

    if helpers == 0 {
        run();
    } else {
        pool.run_with_helpers(&run, helpers);
    }

    failure
        .into_inner()
        .expect("a band panicked while reporting")
        .map_or(Ok(()), Err)
}

#[derive(Clone, Copy)]
struct ActiveJob {
    generation: u64,
    remaining_helpers: usize,
    // Erased pointer to the caller's stack-pinned `&(dyn Fn() + Sync)`.
    // Only dereferenced by a helper that incremented `in_flight` while this
    // `ActiveJob` was still installed; `RetireGuard::drop` clears `active`
    // and blocks until `in_flight == 0` before the caller's stack frame can
    // exit or unwind.
    run: *const (dyn Fn() + Sync + 'static),
}

// SAFETY: The closure is Sync and every helper pins its lifetime via in_flight.
#[allow(unsafe_code)]
unsafe impl Send for ActiveJob {}

struct QueueState {
    generation: u64,
    // Held `true` from job installation until the owning caller's
    // `RetireGuard::drop` has observed `in_flight == 0` and collected any
    // helper panic. Prevents a second caller from installing a new job
    // between `in_flight -> 0` and the first caller's `done_cv` wakeup
    // (which would otherwise let two callers contend on `done_cv` and miss a
    // `notify_one()`).
    owner_busy: bool,
    active: Option<ActiveJob>,
    in_flight: usize,
    parked_workers: usize,
    helper_panic: Option<PanicPayload>,
}

struct BandPool {
    // Mirrors `state.generation` while `state.active.is_some()` (0 when idle)
    // so spinning workers avoid locking the mutex between triangles.
    published_gen: AtomicU64,
    state: Mutex<QueueState>,
    worker_cv: Condvar,
    done_cv: Condvar,
}

type PanicPayload = Box<dyn Any + Send + 'static>;

fn discard_panic(payload: PanicPayload) {
    // A payload destructor can panic even during owner unwind. The new panic
    // payload may itself panic on drop, so never recursively destroy it.
    if let Err(nested) = catch_unwind(AssertUnwindSafe(|| drop(payload))) {
        std::mem::forget(nested);
    }
}

struct HelperCompletion<'a> {
    pool: &'a BandPool,
    panic: Option<PanicPayload>,
}

impl Drop for HelperCompletion<'_> {
    fn drop(&mut self) {
        // A second helper can panic while the owner waits for in_flight.
        // Dropping its payload under the lock can re-enter the pool or unwind
        // before the final decrement and strand the owner on done_cv.
        let last = {
            let mut state = self.pool.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.helper_panic.is_none() {
                state.helper_panic = self.panic.take();
            }
            state.in_flight -= 1;
            state.in_flight == 0
        };
        if last {
            self.pool.done_cv.notify_one();
        }
        if let Some(excess) = self.panic.take() {
            discard_panic(excess);
        }
    }
}

impl BandPool {
    fn new_leaked() -> &'static Self {
        let pool: &'static BandPool = Box::leak(Box::new(BandPool {
            published_gen: AtomicU64::new(0),
            state: Mutex::new(QueueState {
                generation: 0,
                owner_busy: false,
                active: None,
                in_flight: 0,
                parked_workers: 0,
                helper_panic: None,
            }),
            worker_cv: Condvar::new(),
            done_cv: Condvar::new(),
        }));
        let startup = std::sync::Arc::new((
            Mutex::new(Vec::<(usize, i32)>::with_capacity(BAND_THREADS)),
            Condvar::new(),
        ));
        for index in 0..BAND_THREADS {
            let startup = std::sync::Arc::clone(&startup);
            std::thread::Builder::new()
                .name(format!("fn64-rdp-band-{index}"))
                .spawn(move || {
                    let qos_status = set_band_worker_qos();
                    {
                        let (lock, cv) = &*startup;
                        let mut ready = lock.lock().expect("band pool startup lock poisoned");
                        ready.push((index, qos_status));
                        if ready.len() == BAND_THREADS {
                            cv.notify_one();
                        }
                    }
                    if qos_status != 0 {
                        return;
                    }
                    pool.worker_loop();
                })
                .expect("the raw-triangle band pool must start its workers");
        }
        // Wait for every worker to report its QoS setup status so any
        // failure surfaces on the initiating thread instead of aborting
        // inside a worker start hook.
        let (lock, cv) = &*startup;
        let mut ready = lock.lock().expect("band pool startup lock poisoned");
        while ready.len() < BAND_THREADS {
            ready = cv.wait(ready).expect("band pool startup wait poisoned");
        }
        for &(index, status) in ready.iter() {
            assert_eq!(
                status, 0,
                "pthread_set_qos_class_self_np(QOS_CLASS_USER_INITIATED) failed for fn64-rdp-band-{index} (status={status})"
            );
        }
        pool
    }

    fn start() -> &'static Self {
        static POOL: OnceLock<&'static BandPool> = OnceLock::new();
        *POOL.get_or_init(Self::new_leaked)
    }

    fn worker_loop(&self) {
        let mut last_generation = 0u64;
        loop {
            // Brief lock-free spin for back-to-back draws in the same frame;
            // newly started workers park immediately instead of spinning cold.
            if last_generation != 0 {
                for _ in 0..WORKER_SPIN_ITERS {
                    let gen = self.published_gen.load(Ordering::Acquire);
                    if gen != 0 && gen != last_generation {
                        break;
                    }
                    std::hint::spin_loop();
                }
            }

            let job = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some(active) = state.active.as_mut() {
                        if active.generation != last_generation && active.remaining_helpers > 0 {
                            active.remaining_helpers -= 1;
                            last_generation = active.generation;
                            let job = *active;
                            state.in_flight += 1;
                            break job;
                        }
                    }
                    state.parked_workers += 1;
                    state = self
                        .worker_cv
                        .wait(state)
                        .unwrap_or_else(|e| e.into_inner());
                    state.parked_workers -= 1;
                }
            };

            let mut completion = HelperCompletion {
                pool: self,
                panic: None,
            };
            // SAFETY: Claiming the active job incremented in_flight. RetireGuard
            // keeps the Sync closure live until completion drops after this call.
            #[allow(unsafe_code)]
            let panicked = catch_unwind(AssertUnwindSafe(|| unsafe { (*job.run)() })).err();
            completion.panic = panicked;
        }
    }

    fn run_with_helpers(&self, run: &(dyn Fn() + Sync), helpers: usize) {
        #[allow(unsafe_code)]
        let erased: *const (dyn Fn() + Sync + 'static) =
            // SAFETY: Only claimed helpers dereference this pointer. RetireGuard
            // unpublishes the job and waits for every claim before run expires.
            unsafe { std::mem::transmute::<*const (dyn Fn() + Sync), _>(run as *const _) };

        let (installed, wake_count) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.owner_busy {
                // Another draw currently owns the helper pool: drain inline on
                // this thread without blocking on the other draw's helpers.
                (false, 0)
            } else {
                state.owner_busy = true;
                state.generation = state.generation.wrapping_add(1).max(1);
                state.active = Some(ActiveJob {
                    generation: state.generation,
                    remaining_helpers: helpers,
                    run: erased,
                });
                self.published_gen.store(state.generation, Ordering::Release);
                // `parked_workers` and `active` are both serialized under `state`,
                // so any worker not yet counted in `parked_workers` will acquire
                // `state` after we unlock and see `active` before calling `wait`.
                // Drop `state` before signaling `worker_cv` so waking helpers
                // never immediately block on the mutex we are still holding.
                let wake_count = state.parked_workers.min(helpers);
                (true, wake_count)
            }
        };

        if !installed {
            run();
            return;
        }
        if wake_count == 1 {
            self.worker_cv.notify_one();
        } else if wake_count > 1 {
            self.worker_cv.notify_all();
        }

        struct RetireGuard<'a>(&'a BandPool);
        impl Drop for RetireGuard<'_> {
            fn drop(&mut self) {
                self.0.published_gen.store(0, Ordering::Release);
                let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
                // Retire unclaimed helper requests immediately so sleeping
                // helpers never block a completed draw.
                state.active = None;
                while state.in_flight > 0 {
                    state = self.0.done_cv.wait(state).unwrap_or_else(|e| e.into_inner());
                }
                let helper_panic = state.helper_panic.take();
                // Release pool ownership only after `in_flight == 0` has been
                // observed by this caller so no concurrent caller can start a
                // second job before our `done_cv` wait returns.
                state.owner_busy = false;
                drop(state);
                if let Some(payload) = helper_panic {
                    if !std::thread::panicking() {
                        resume_unwind(payload);
                    }
                    discard_panic(payload);
                }
            }
        }

        let _guard = RetireGuard(self);
        run();
    }
}

/// The band pool, built on first use. A pool that cannot be built is a
/// configuration fault, not a reason to fall back silently.
fn pool() -> &'static BandPool {
    BandPool::start()
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn set_band_worker_qos() -> i32 {
    // SAFETY: affects only the calling thread's scheduling class and retains
    // no pointer.
    unsafe { libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INITIATED, 0) }
}

#[cfg(not(target_os = "macos"))]
fn set_band_worker_qos() -> i32 {
    0
}

#[cfg(test)]
mod tests {
    use super::{drain, BAND_THREADS};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Barrier};

    #[test]
    fn drain_runs_every_band_exactly_once() {
        let mut seen = vec![0u8; 1_000];
        let runs = AtomicU64::new(0);
        let result: Result<(), ()> = drain(seen.iter_mut(), |slot| {
            *slot += 1;
            runs.fetch_add(1, Ordering::Relaxed);
            Ok(())
        });
        assert_eq!(result, Ok(()));
        assert_eq!(runs.into_inner(), 1_000);
        assert!(seen.iter().all(|&count| count == 1));
    }

    #[test]
    fn drain_reports_a_failure_and_stops_claiming() {
        // Controlled interleaving: band 0 fails immediately and signals the
        // other active participants, which wait on a flag before trying to
        // claim further bands. Every band beyond the active participant count
        // must remain unclaimed.
        let runs = AtomicU64::new(0);
        let fail_published = AtomicBool::new(false);
        let result = drain(0..256u32, |band| {
            runs.fetch_add(1, Ordering::Relaxed);
            if band == 0 {
                fail_published.store(true, Ordering::Release);
                return Err(band);
            }
            while !fail_published.load(Ordering::Acquire) {
                std::hint::spin_loop();
            }
            // Give band 0's thread a brief moment to store `failed = true`
            // before this thread loops to check `!failed`.
            std::thread::yield_now();
            Ok(())
        });
        assert_eq!(result, Err(0));
        let runs = runs.into_inner();
        assert!(runs >= 1 && runs < 256, "unexpected band runs: {runs}");
    }

    #[test]
    fn drain_does_not_wait_for_occupied_helpers() {
        // Use a dedicated pool so parallel in-process tests cannot transiently
        // hold the global active slot before call A installs its barrier.
        let private_pool = super::BandPool::new_leaked();
        let entered = Arc::new(Barrier::new(BAND_THREADS + 2));
        let release = Arc::new(Barrier::new(BAND_THREADS + 2));

        let entered_a = Arc::clone(&entered);
        let release_a = Arc::clone(&release);
        let handle_a = std::thread::spawn(move || {
            let result: Result<(), ()> = super::drain_on(private_pool, 0..(BAND_THREADS + 1), |_| {
                entered_a.wait();
                release_a.wait();
                Ok(())
            });
            assert_eq!(result, Ok(()));
        });

        // Wait until all 4 helpers and call A's caller are parked inside call A.
        entered.wait();

        // Call B must finish completely without blocking on call A's helpers.
        let mut seen = vec![0u8; 64];
        let result_b: Result<(), ()> = super::drain_on(private_pool, seen.iter_mut(), |slot| {
            *slot += 1;
            Ok(())
        });
        assert_eq!(result_b, Ok(()));
        assert!(seen.iter().all(|&count| count == 1));

        // Now release call A cleanly.
        release.wait();
        handle_a.join().expect("call A must complete cleanly");
    }

    #[test]
    fn two_helper_panics_retire_before_payload_drop_during_owner_unwind() {
        use std::panic::{catch_unwind, panic_any};
        use std::sync::mpsc::{channel, Sender};
        use std::time::Duration;

        struct PanicOnDrop(&'static super::BandPool, Sender<usize>);
        impl Drop for PanicOnDrop {
            fn drop(&mut self) {
                // Re-entering the pool lock must work even for the excess panic.
                let in_flight = self.0.state.lock().unwrap().in_flight;
                self.1.send(in_flight).unwrap();
                panic!("helper payload destructor");
            }
        }

        struct ReleaseOnUnwind<'a>(&'a Barrier);
        impl Drop for ReleaseOnUnwind<'_> {
            fn drop(&mut self) {
                self.0.wait();
            }
        }

        let pool = super::BandPool::new_leaked();
        let (dropped, drops) = channel();
        let (done, completion) = channel();
        let owner = std::thread::spawn(move || {
            let owner = std::thread::current().id();
            let barrier = Barrier::new(3);
            let result = catch_unwind(|| {
                pool.run_with_helpers(
                    &|| {
                        if std::thread::current().id() == owner {
                            let _release = ReleaseOnUnwind(&barrier);
                            panic!("owner");
                        }
                        barrier.wait();
                        panic_any(PanicOnDrop(pool, dropped.clone()));
                    },
                    2,
                );
            });
            assert_eq!(result.unwrap_err().downcast_ref::<&str>(), Some(&"owner"));
            for _ in 0..2 {
                assert_eq!(drops.recv().unwrap(), 0);
            }
            let all = Barrier::new(BAND_THREADS + 1);
            pool.run_with_helpers(
                &|| {
                    all.wait();
                },
                BAND_THREADS,
            );
            done.send(()).unwrap();
        });
        let timeout = Duration::from_secs(5);
        completion.recv_timeout(timeout).unwrap();
        owner.join().unwrap();
        let state = pool.state.lock().unwrap();
        assert!(!state.owner_busy && state.active.is_none() && state.helper_panic.is_none());
        assert_eq!(state.in_flight, 0);
    }

    #[test]
    fn concurrent_callers_hammer_one_pool_without_deadlock() {
        let private_pool = super::BandPool::new_leaked();
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..200 {
                        let mut seen = [0u8; 32];
                        let res: Result<(), ()> =
                            super::drain_on(private_pool, seen.iter_mut(), |slot| {
                                *slot += 1;
                                Ok(())
                            });
                        assert_eq!(res, Ok(()));
                        assert!(seen.iter().all(|&c| c == 1));
                    }
                });
            }
        });
    }

    #[test]
    fn parked_workers_wake_for_single_and_multi_helper_jobs() {
        let private_pool = super::BandPool::new_leaked();
        let wait_all_parked = || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let parked = private_pool
                    .state
                    .lock()
                    .expect("pool lock")
                    .parked_workers;
                if parked == BAND_THREADS {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "workers did not park cleanly: parked={parked}"
                );
                std::thread::yield_now();
            }
        };

        // Single-helper wake (`notify_one` path): a 2-thread barrier proves one
        // parked helper actually woke and joined the caller.
        wait_all_parked();
        let single_barrier = Arc::new(Barrier::new(2));
        let mut two = [0u8; 2];
        let res: Result<(), ()> = super::drain_on(private_pool, two.iter_mut(), |slot| {
            single_barrier.wait();
            *slot += 1;
            Ok(())
        });
        assert_eq!(res, Ok(()));
        assert_eq!(two, [1, 1]);

        // Multi-helper wake (`notify_all` path): a `BAND_THREADS + 1` barrier
        // proves every parked helper woke and joined the caller.
        wait_all_parked();
        let multi_barrier = Arc::new(Barrier::new(BAND_THREADS + 1));
        let mut many = vec![0u8; BAND_THREADS + 1];
        let res: Result<(), ()> = super::drain_on(private_pool, many.iter_mut(), |slot| {
            multi_barrier.wait();
            *slot += 1;
            Ok(())
        });
        assert_eq!(res, Ok(()));
        assert!(many.iter().all(|&c| c == 1));
    }
}

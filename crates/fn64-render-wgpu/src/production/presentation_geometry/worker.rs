//! One active raster, one replaceable pending field, and four finished fields.

use super::trace::{self, Kind, NONE};
use super::{PresentationFallbackDiagnostic, PublishedGeometry, Refusal};
use crate::device::callback::CallbackError;
use fn64_render::PresentedPostViField;
use std::collections::VecDeque;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Condvar, Mutex, OnceLock,
};
use std::{
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Epoch {
    pub scale: u64,
    pub scene: u64,
}

pub(super) struct Job {
    pub epoch: Epoch,
    pub native: PresentedPostViField,
    pub geometry: PublishedGeometry,
    /// Optional 1-bit-per-guest-pixel dirty mask when a bounded CPU/RDRAM
    /// overlay (e.g. HUD/text) modified part of the published framebuffer.
    pub cpu_overlay_dirty: Option<Arc<Vec<u32>>>,
}

const READY_CAPACITY: usize = 4;

#[derive(Default)]
struct Slots {
    pending: Option<Job>,
    running: Option<(Epoch, PresentedPostViField)>,
    ready: VecDeque<(Epoch, PresentedPostViField)>,
}

#[derive(Default)]
pub(super) struct Shared {
    pub stamp: AtomicU64,
    scene: AtomicU64,
    pub(super) finished_images: AtomicU64,
    pub(super) ready_overwrites: AtomicU64,
    closed: AtomicBool,
    slots: Mutex<Slots>,
    changed: Condvar,
    thread: OnceLock<thread::Thread>,
    pub raster_reuse_disabled: AtomicBool,
    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub replayed_ops: AtomicU64,
    pub vi_edge_blanking: AtomicBool,
    pub shared_device: Mutex<super::DeviceSlot>,
    pub last_fallback: Mutex<Option<PresentationFallbackDiagnostic>>,
    pub texture_pack: crate::texture_pack::TexturePackControl,
    pub interpolation: crate::interpolation::PresentationInterpolationControl,
}

impl Shared {
    pub(super) fn record_fallback(&self, diagnostic: PresentationFallbackDiagnostic) {
        let mut slot = self
            .last_fallback
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = Some(diagnostic);
    }

    pub(super) fn last_fallback(&self) -> Option<PresentationFallbackDiagnostic> {
        *self
            .last_fallback
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn epoch(&self) -> Epoch {
        Epoch {
            scale: self.stamp.load(Ordering::Acquire),
            scene: self.scene.load(Ordering::Acquire),
        }
    }

    pub(super) fn invalidate_scene(&self) {
        self.scene.fetch_add(1, Ordering::AcqRel);
        self.changed.notify_all();
    }

    pub(super) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        if let Some(worker) = self.thread.get() {
            worker.unpark()
        }
        self.changed.notify_all();
    }

    pub(super) fn submit(&self, job: Job) -> Result<(), Refusal> {
        let tick = tick(&job.native);
        if self.closed.load(Ordering::Acquire) {
            trace::record(Kind::SubmitRefused, tick, 2, NONE);
            self.record_fallback(PresentationFallbackDiagnostic::WorkerUnavailable);
            return Err(Refusal::WorkerUnavailable);
        }
        // `slots` is never held across GPU work or I/O (O(1) pointer swaps only);
        // blocking lock avoids sporadic `WouldBlock -> Superseded` drops when
        // producer, worker, and presenter briefly overlap.
        let mut slots = self.slots.lock().map_err(|_| {
            trace::record(Kind::SubmitRefused, tick, 1, NONE);
            self.record_fallback(PresentationFallbackDiagnostic::WorkerUnavailable);
            Refusal::WorkerUnavailable
        })?;
        let replaced = slots.pending.replace(job);
        drop(slots);
        trace::record(
            Kind::Submit,
            tick,
            replaced
                .as_ref()
                .map_or(NONE, |old| self::tick(&old.native)),
            NONE,
        );
        drop(replaced);
        if let Some(worker) = self.thread.get() {
            worker.unpark()
        }
        self.changed.notify_all();
        Ok(())
    }

    pub(super) fn take(&self, due: Option<&PresentedPostViField>) -> Option<PresentedPostViField> {
        self.take_within(due, Duration::ZERO)
    }

    /// Take the completed result for `due`, waiting up to `max_wait` ONLY when
    /// `due` is actively running or pending on the worker. Returns immediately
    /// when `due` is already ready or not in flight.
    pub(super) fn take_within(
        &self,
        due: Option<&PresentedPostViField>,
        max_wait: Duration,
    ) -> Option<PresentedPostViField> {
        let Ok(mut slots) = self.slots.lock() else {
            trace::record(Kind::Take, NONE, 1, NONE);
            return None;
        };
        let deadline = (!max_wait.is_zero()).then(|| Instant::now() + max_wait);
        let mut expired = [const { None }; READY_CAPACITY];
        let mut expired_len = 0usize;
        let ready = loop {
            // A late job can be queued ahead of the one due now. Retire it in
            // this same take or every subsequent field will miss its deadline.
            let epoch = self.epoch();
            while expired_len < READY_CAPACITY {
                let Some((stamp, field)) = slots.ready.front() else {
                    break;
                };
                if *stamp == epoch && due.is_none_or(|want| tick(field) >= tick(want)) {
                    break;
                }
                expired[expired_len] = slots.ready.pop_front();
                expired_len += 1;
            }
            if let Some(item) = slots
                .ready
                .pop_front_if(|(_, field)| due.is_none_or(|want| field.same_native_field(want)))
            {
                break Some(item);
            }
            let Some(want) = due else {
                break None;
            };
            let Some(deadline) = deadline else {
                break None;
            };
            if self.closed.load(Ordering::Acquire) {
                break None;
            }
            let in_flight = slots
                .running
                .as_ref()
                .is_some_and(|(e, f)| *e == epoch && f.same_native_field(want))
                || slots
                    .pending
                    .as_ref()
                    .is_some_and(|j| j.epoch == epoch && j.native.same_native_field(want));
            if !in_flight {
                break None;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break None;
            };
            let Ok((next, timed)) = self.changed.wait_timeout(slots, remaining) else {
                return None;
            };
            slots = next;
            if timed.timed_out() {
                // Check one final time in case the worker published right at expiry.
                let final_epoch = self.epoch();
                while expired_len < READY_CAPACITY {
                    let Some((stamp, field)) = slots.ready.front() else {
                        break;
                    };
                    if *stamp == final_epoch && tick(field) >= tick(want) {
                        break;
                    }
                    expired[expired_len] = slots.ready.pop_front();
                    expired_len += 1;
                }
                break slots
                    .ready
                    .pop_front_if(|(_, field)| field.same_native_field(want));
            }
        };
        drop(slots);
        for (_, old) in expired.into_iter().flatten() {
            trace::record(Kind::Take, tick(&old), 3, NONE);
        }
        let Some((epoch, field)) = ready else {
            trace::record(Kind::Take, NONE, 0, NONE);
            return None;
        };
        let fresh = self.epoch() == epoch && !self.closed.load(Ordering::Acquire);
        trace::record(Kind::Take, tick(&field), if fresh { 2 } else { 3 }, NONE);
        fresh.then_some(field)
    }

    pub(super) fn wait_for(
        &self,
        field: &PresentedPostViField,
        timeout: Duration,
    ) -> Result<PresentedPostViField, Refusal> {
        if let Err(reason) = field.presentation_geometry() {
            if reason != Refusal::Pending {
                return Err(reason);
            }
        }
        let start = Instant::now();
        let mut slots = self.slots.lock().map_err(|_| Refusal::WorkerUnavailable)?;
        loop {
            if self.closed.load(Ordering::Acquire) {
                return Err(Refusal::WorkerUnavailable);
            }
            let epoch = self.epoch();
            if let Some(i) = slots
                .ready
                .iter()
                .position(|(_, ready)| ready.same_native_field(field))
            {
                if slots.ready[i].0 != epoch {
                    return Err(Refusal::SettingChanged);
                }
                return Ok(slots.ready.remove(i).unwrap().1);
            }
            let still_pending = slots
                .pending
                .as_ref()
                .is_some_and(|j| j.epoch == epoch && j.native.same_native_field(field));
            let still_running = slots
                .running
                .as_ref()
                .is_some_and(|(e, f)| *e == epoch && f.same_native_field(field));
            if !still_pending && !still_running {
                return Err(Refusal::Superseded);
            }
            let left = timeout
                .checked_sub(start.elapsed())
                .ok_or(Refusal::TimedOut)?;
            let (next, timed) = self
                .changed
                .wait_timeout(slots, left)
                .map_err(|_| Refusal::WorkerUnavailable)?;
            slots = next;
            if timed.timed_out() {
                return Err(Refusal::TimedOut);
            }
        }
    }

    // Parking keeps a wake token sent after the empty check but before park. Shutdown
    // can therefore release an idle worker without taking its lock or joining a GPU wait.
    pub(super) fn start_fenced<T>(
        self: &Arc<Self>,
        work: impl FnMut(Job) -> (PresentedPostViField, Option<T>) + Send + 'static,
        retire: impl FnMut(T) -> Result<(), CallbackError> + Send + 'static,
    ) -> Result<(), Refusal> {
        let state = Arc::clone(self);
        thread::Builder::new()
            .name("fn64-presentation-geometry".into())
            .spawn(move || state.run(work, retire))
            .map_err(|_| Refusal::WorkerUnavailable)?;
        Ok(())
    }

    #[cfg(test)]
    fn start(
        self: &Arc<Self>,
        mut work: impl FnMut(Job) -> PresentedPostViField + Send + 'static,
    ) -> Result<(), Refusal> {
        self.start_fenced(move |job| (work(job), Some(())), |()| Ok(()))
    }

    fn run<T>(
        self: Arc<Self>,
        mut work: impl FnMut(Job) -> (PresentedPostViField, Option<T>),
        mut retire: impl FnMut(T) -> Result<(), CallbackError>,
    ) {
        struct Closed<'a>(&'a Shared);
        impl Drop for Closed<'_> {
            fn drop(&mut self) {
                self.0.close();
            }
        }
        let _on_exit = Closed(&self);
        let _ = self.thread.set(thread::current());
        while !self.closed.load(Ordering::Acquire) {
            let job = {
                let mut slots = self.slots.lock().unwrap();
                let next = slots.pending.take();
                if let Some(job) = &next {
                    slots.running = Some((job.epoch, job.native.share_native_field()));
                }
                next
            };
            let Some(job) = job else {
                thread::park();
                continue;
            };
            let epoch = job.epoch;
            let job_tick = tick(&job.native);
            let started = trace::armed().then(Instant::now);
            let current = epoch == self.epoch();
            trace::record(Kind::JobStart, job_tick, u64::from(!current), NONE);
            let (result, submission) = current.then(|| work(job)).unzip();
            let refused_image = result
                .as_ref()
                .is_some_and(|field| field.presentation_geometry().is_err());
            let mut slots = self.slots.lock().unwrap();
            slots.running.take();
            let result =
                result.filter(|_| self.epoch() == epoch && !self.closed.load(Ordering::Acquire));
            let published = result.is_some();
            let mut old = None;
            if let Some(field) = result {
                // N+1 can reuse a raster and finish after N but before the
                // window takes N. Keep both. A stalled window cannot block
                // the worker or make its backlog unbounded.
                if slots.ready.len() == READY_CAPACITY {
                    old = slots.ready.pop_front();
                    if old.as_ref().is_some_and(|(stamp, image)| {
                        *stamp == epoch && image.presentation_geometry().is_ok()
                    }) {
                        self.ready_overwrites.fetch_add(1, Ordering::Relaxed);
                    }
                }
                if !refused_image {
                    self.finished_images.fetch_add(1, Ordering::Relaxed);
                }
                slots.ready.push_back((epoch, field));
            }
            drop(slots);
            if let Some(started) = started {
                let outcome = match (published, refused_image) {
                    (true, false) => 0,
                    (false, _) => 1,
                    (true, true) => 2,
                };
                trace::record(
                    Kind::JobEnd,
                    job_tick,
                    started.elapsed().as_nanos() as u64,
                    outcome,
                );
                if let Some((_, dropped)) = &old {
                    trace::record(Kind::ReadyReplaced, job_tick, tick(dropped), NONE);
                }
            }
            drop(old);
            self.changed.notify_all();
            // A fast producer can replace a ready image while its commands
            // still occupy the drawable queue. Publish immediately for ordered
            // sampling, then retire even invalidated work before taking the
            // latest pending field. Never hold slots across the device wait.
            if let Some(submission) = submission.flatten() {
                let waiting = trace::armed().then(Instant::now);
                if let Err(error) = retire(submission) {
                    // A timeout leaves GPU work outstanding. This control
                    // stays closed so a replacement cannot submit over it.
                    self.record_fallback(PresentationFallbackDiagnostic::GpuRenderFailed);
                    eprintln!("[fn64-render-wgpu] presentation submission failed: {error}");
                    break;
                }
                if let Some(started) = waiting {
                    trace::record(
                        Kind::Retired,
                        job_tick,
                        started.elapsed().as_nanos() as u64,
                        NONE,
                    );
                }
            }
        }
        let remaining = std::mem::take(&mut *self.slots.lock().unwrap());
        drop(remaining);
    }
}

fn tick(field: &PresentedPostViField) -> u64 {
    field.presentation().noise_seed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::production::presentation_geometry::{
        PresentationGeometryControl, PresentationGeometryScale,
    };
    use std::sync::mpsc;

    fn native() -> PresentedPostViField {
        native_at(0)
    }

    fn native_at(tick: u64) -> PresentedPostViField {
        let mut regs = [0; 14];
        regs[0] = 2;
        regs[1] = 0x100;
        regs[2] = 2;
        regs[9] = 2;
        regs[10] = 2;
        let mut field = PresentedPostViField::rgba8888(
            fn64_render::ViPresentation {
                noise_seed: tick,
                scanout: fn64_render::ViScanoutState::Registers(
                    fn64_render::ViScanoutRegisters::from_words(regs),
                ),
                ..Default::default()
            },
            2,
            1,
            vec![0; 8],
        )
        .unwrap();
        field.set_presentation_geometry(Err(Refusal::Pending));
        field
    }

    fn job(shared: &Shared, native: &PresentedPostViField) -> Job {
        Job {
            epoch: shared.epoch(),
            native: native.share_native_field(),
            geometry: PublishedGeometry {
                key: crate::ColorTargetKey::try_new(
                    fn64_render_ir::PhysicalMemoryLayout::try_new(0x1000)
                        .unwrap()
                        .address(0x100)
                        .unwrap(),
                    crate::ColorTargetExtent::try_new(2, 1).unwrap(),
                    crate::ColorTargetFormat::Rgba16,
                )
                .unwrap(),
                generation: 1,
                scale: PresentationGeometryScale::X2,
                mode: super::super::PresentationComposeMode::Direct,
                seed: Default::default(),
                draws: Default::default(),
                lineage: Default::default(),
            },
            cpu_overlay_dirty: None,
        }
    }

    #[test]
    fn retirement_timeout_closes_worker_before_another_submission() {
        let control = PresentationGeometryControl::default();
        let state = &control.0;
        state.submit(job(state, &native_at(1))).unwrap();
        let (_send, done) = mpsc::sync_channel::<()>(1);
        let mut pending = Some(done);
        Arc::clone(state).run(
            |work| {
                assert_eq!(tick(&work.native), 1);
                state.submit(job(state, &native_at(2))).unwrap();
                (work.native, pending.take())
            },
            |done| {
                crate::device::callback::poll_until(done, Duration::ZERO, |mode| {
                    assert!(matches!(mode, wgpu::PollType::Poll));
                    Ok(wgpu::PollStatus::Poll)
                })
            },
        );
        assert_eq!(
            state.last_fallback(),
            Some(PresentationFallbackDiagnostic::GpuRenderFailed)
        );
        assert_eq!(
            state.submit(job(state, &native_at(3))),
            Err(Refusal::WorkerUnavailable)
        );
    }

    #[test]
    fn submitted_field_is_available_while_gpu_wait_coalesces_pending_work() {
        let control = PresentationGeometryControl::default();
        control.set_scale(Some(PresentationGeometryScale::X4));
        let state = &control.0;
        let (submitted, observed) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let first = native_at(1);
        state.submit(job(state, &first)).unwrap();
        state
            .start_fenced(
                move |job| {
                    let tick = tick(&job.native);
                    submitted.send(tick).unwrap();
                    (job.native, Some(tick))
                },
                move |tick| {
                    if tick == 1 {
                        wait.recv_timeout(Duration::from_secs(3)).unwrap();
                    }
                    Ok(())
                },
            )
            .unwrap();
        let timeout = Duration::from_secs(3);
        assert_eq!(observed.recv_timeout(timeout).unwrap(), 1);
        assert!(state
            .take_within(Some(&first), timeout)
            .unwrap()
            .same_native_field(&first));
        let second = native_at(2);
        state.submit(job(state, &second)).unwrap();
        assert!(state
            .take_within(Some(&second), Duration::from_millis(20))
            .is_none());
        state.submit(job(state, &native_at(3))).unwrap();
        release.send(()).unwrap();
        assert_eq!(observed.recv_timeout(timeout).unwrap(), 3);
        state.close();
    }

    #[test]
    fn slow_worker_coalesces_pending_fields_and_returns_the_exact_native_identity() {
        let control = PresentationGeometryControl::default();
        control.set_scale(Some(PresentationGeometryScale::X2));
        let state = &control.0;
        let (entered, started) = mpsc::channel();
        let (resume, proceed) = mpsc::channel();
        let first = native();
        let second = native();
        let last = native();
        let mut block_first = true;
        state.submit(job(state, &first)).unwrap();
        state
            .start(move |mut work| {
                if block_first {
                    block_first = false;
                    entered.send(()).unwrap();
                    proceed.recv().unwrap();
                }
                work.native.set_presentation_geometry(Ok(
                    fn64_render::PresentationGeometry::rgba8888(0x100, 2, 4, 2, vec![8; 32])
                        .unwrap(),
                ));
                work.native
            })
            .unwrap();
        started.recv_timeout(Duration::from_secs(3)).unwrap();
        state.submit(job(state, &second)).unwrap();
        state.submit(job(state, &last)).unwrap();
        assert!(control.take_completed().is_none());
        assert_eq!(
            control.wait_for_field(&second, Duration::ZERO),
            Err(Refusal::Superseded)
        );
        assert_eq!(
            control.wait_for_field(&first, Duration::ZERO),
            Err(Refusal::TimedOut)
        );
        resume.send(()).unwrap();
        let complete = control
            .wait_for_field(&last, Duration::from_secs(3))
            .unwrap();
        assert!(complete.same_native_field(&last));
        assert!(!complete.same_native_field(&first));
        assert_eq!(complete.presentation_geometry().unwrap().scale(), 2);
        state.close();
    }

    #[test]
    fn setting_toggle_or_shutdown_during_a_gpu_wait_cannot_publish_the_old_image() {
        for close in [false, true] {
            let control = PresentationGeometryControl::default();
            control.set_scale(Some(PresentationGeometryScale::X2));
            let state = &control.0;
            let (entered, started) = mpsc::channel();
            let (resume, proceed) = mpsc::channel();
            let (retired, completed) = mpsc::channel();
            let first = native();
            state.submit(job(state, &first)).unwrap();
            state
                .start(move |work| {
                    entered.send(()).unwrap();
                    proceed.recv().unwrap();
                    retired.send(()).unwrap();
                    work.native
                })
                .unwrap();
            started.recv_timeout(Duration::from_secs(3)).unwrap();
            if close {
                state.close()
            } else {
                control.set_scale(None);
                control.set_scale(Some(PresentationGeometryScale::X2));
            }
            assert!(control.take_completed().is_none());
            assert!(control.wait_for_field(&first, Duration::ZERO).is_err());
            let next = native();
            if !close {
                state.submit(job(state, &next)).unwrap();
            }
            resume.send(()).unwrap();
            completed.recv_timeout(Duration::from_secs(3)).unwrap();
            // Entering the second job proves the old publisher already made its decision.
            if !close {
                started.recv_timeout(Duration::from_secs(3)).unwrap();
                assert!(control.take_completed().is_none());
                resume.send(()).unwrap();
                assert!(control
                    .wait_for_field(&next, Duration::from_secs(3))
                    .unwrap()
                    .same_native_field(&next));
                state.close()
            }
        }
    }
    // The worker cannot enter the sentinel until all earlier publications have
    // finished. Block there so the window sees exactly the burst under test.
    fn with_burst(
        count: usize,
        inspect: impl FnOnce(&PresentationGeometryControl, &[PresentedPostViField]),
    ) {
        run_burst(count, None, inspect);
    }

    fn run_burst(
        count: usize,
        invalidate_after: Option<usize>,
        inspect: impl FnOnce(&PresentationGeometryControl, &[PresentedPostViField]),
    ) {
        let control = PresentationGeometryControl::default();
        control.set_scale(Some(PresentationGeometryScale::X2));
        let state = &control.0;
        let frames: Vec<_> = (0..=count).map(|i| native_at(i as u64)).collect();
        let (entered, started) = mpsc::channel();
        let (resume, proceed) = mpsc::channel();
        state.submit(job(state, &frames[0])).unwrap();
        state
            .start(move |mut work| {
                entered.send(()).unwrap();
                if proceed.recv_timeout(Duration::from_secs(5)).is_err() {
                    return work.native;
                }
                work.native.set_presentation_geometry(Ok(
                    fn64_render::PresentationGeometry::rgba8888(0x100, 2, 4, 2, vec![8; 32])
                        .unwrap(),
                ));
                work.native
            })
            .unwrap();
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        for (finished, frame) in frames[1..].iter().enumerate() {
            if Some(finished) == invalidate_after {
                state.invalidate_scene();
            }
            state.submit(job(state, frame)).unwrap();
            resume.send(()).unwrap();
            started.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        inspect(&control, &frames[..count]);
        state.close();
        resume.send(()).unwrap();
    }

    #[test]
    fn two_results_finished_between_takes_are_delivered_in_order() {
        with_burst(2, |control, frames| {
            for frame in frames {
                let ready = control.take_completed().unwrap();
                assert!(ready.same_native_field(frame));
                assert_eq!(ready.presentation_geometry().unwrap().scale(), 2);
            }
            assert!(control.take_completed().is_none());
        });
    }

    #[test]
    fn an_exact_capture_of_the_second_result_leaves_the_first_for_playback() {
        with_burst(2, |control, frames| {
            let captured = control.wait_for_field(&frames[1], Duration::ZERO).unwrap();
            assert!(captured.same_native_field(&frames[1]));
            assert!(control
                .take_completed()
                .unwrap()
                .same_native_field(&frames[0]));
            assert!(control.take_completed().is_none());
        });
    }
    #[test]
    fn overflow_retains_the_last_two_and_counts_only_the_eviction() {
        let burst = READY_CAPACITY + 1;
        with_burst(burst, |control, frames| {
            assert_eq!(control.finished_images(), burst as u64);
            assert_eq!(control.ready_overwrites(), 1);
            assert_eq!(
                control.wait_for_field(&frames[0], Duration::ZERO),
                Err(Refusal::Superseded)
            );
            assert!(control.take_completed_for(&frames[0]).is_none());
            for frame in &frames[1..] {
                assert!(control
                    .take_completed_for(frame)
                    .unwrap()
                    .same_native_field(frame));
            }
        });
    }

    #[test]
    fn evicting_already_invalidated_results_is_not_queue_loss() {
        // Full ready queue plus one running job become stale together.
        run_burst(READY_CAPACITY + 2, Some(READY_CAPACITY), |control, frames| {
            assert_eq!(control.finished_images(), (READY_CAPACITY + 1) as u64);
            assert_eq!(control.ready_overwrites(), 0);
            assert!(control
                .take_completed()
                .unwrap()
                .same_native_field(&frames[READY_CAPACITY + 1]));
            assert!(control.take_completed().is_none());
        });
    }

    #[test]
    fn late_results_cannot_block_a_due_result_or_escape_epoch_invalidation() {
        with_burst(2, |control, frames| {
            assert!(control
                .take_completed_for(&frames[1])
                .unwrap()
                .same_native_field(&frames[1]));
            assert!(control.take_completed().is_none());
            assert_eq!(control.ready_overwrites(), 0);
        });
        with_burst(2, |control, frames| {
            control.0.invalidate_scene();
            assert_eq!(
                control.wait_for_field(&frames[1], Duration::ZERO),
                Err(Refusal::SettingChanged)
            );
            assert!(control.take_completed_for(&frames[0]).is_none());
            assert!(control.take_completed().is_none());
        });
    }

    #[test]
    fn take_completed_for_within_catches_in_flight_job_and_skips_wait_when_absent() {
        let control = PresentationGeometryControl::default();
        control.set_scale(Some(PresentationGeometryScale::X2));
        let state = &control.0;
        let in_flight = native_at(10);
        let unrelated = native_at(99);
        let (entered, started) = mpsc::channel();
        let (resume, proceed) = mpsc::channel();
        state.submit(job(state, &in_flight)).unwrap();
        state
            .start(move |mut work| {
                entered.send(()).unwrap();
                proceed.recv().unwrap();
                work.native.set_presentation_geometry(Ok(
                    fn64_render::PresentationGeometry::rgba8888(0x100, 2, 4, 2, vec![8; 32])
                        .unwrap(),
                ));
                work.native
            })
            .unwrap();
        started.recv_timeout(Duration::from_secs(3)).unwrap();
        // Unrelated field returns immediately without waiting the full budget.
        let t0 = Instant::now();
        assert!(control
            .take_completed_for_within(&unrelated, Duration::from_millis(200))
            .is_none());
        assert!(t0.elapsed() < Duration::from_millis(50));
        // Releasing the worker lets `take_completed_for_within` catch the running job.
        let releaser = thread::spawn(move || {
            thread::sleep(Duration::from_millis(5));
            resume.send(()).unwrap();
        });
        let got = control
            .take_completed_for_within(&in_flight, Duration::from_secs(2))
            .expect("bounded wait catches in-flight job");
        assert!(got.same_native_field(&in_flight));
        releaser.join().unwrap();
        state.close();
    }
}

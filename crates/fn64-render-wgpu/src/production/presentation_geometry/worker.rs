//! One active raster, one replaceable pending field, and four finished fields.

use super::gpu_compose::GpuComposedImage;
use super::motion::{MotionRenderRefusal, MotionSlotKey};
use super::trace::{self, Kind, NONE};
use super::{
    PresentationFallbackDiagnostic, PresentationGeometryScale, PresentationMsaa,
    PublishedGeometry, Refusal,
};
use crate::device::callback::CallbackError;
use crate::hle::provenance::HleViewSample;
use crate::interpolation::cadence::RationalAlpha;
use crate::interpolation::matching::PlannedPair;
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

/// Disambiguates HLE-published endpoint generations from raw-DPC bank
/// generations inside the worker's 2× Direct motion endpoint cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MotionEndpointKey {
    Hle(u64),
    Bank(u64),
}

/// Resident GPU endpoint images required to render a production motion slot.
pub enum MotionEndpoints {
    Resident {
        prev: Arc<GpuComposedImage>,
        curr: Arc<GpuComposedImage>,
    },
    /// Look up the unmodified ordinary 2× Direct endpoints retained on the
    /// geometry worker by their typed [`MotionEndpointKey`] for this epoch.
    WorkerCached {
        prev_key: MotionEndpointKey,
        curr_key: MotionEndpointKey,
    },
    #[cfg(test)]
    SyntheticForWorkerScheduling,
}

/// One replaceable optional 120 Hz motion scratch slot job queued behind
/// ordinary presentation jobs. Checked by `(epoch, slot_key)` on enqueue,
/// start, completion, and take.
#[allow(dead_code)]
pub(crate) struct MotionJob {
    pub(super) epoch: Epoch,
    pub slot_key: MotionSlotKey,
    pub pair: Arc<PlannedPair>,
    pub prev_sample: Arc<HleViewSample>,
    pub curr_sample: Arc<HleViewSample>,
    pub endpoints: MotionEndpoints,
    pub native: PresentedPostViField,
    pub alpha: RationalAlpha,
    pub scale: PresentationGeometryScale,
    pub msaa: PresentationMsaa,
    pub force_full_reconstruct: bool,
}

pub(super) enum WorkerTask {
    Ordinary(Job),
    Motion(MotionJob),
}

pub(super) enum WorkerOutput {
    Ordinary(PresentedPostViField),
    Motion {
        slot_key: MotionSlotKey,
        result: Result<Arc<GpuComposedImage>, MotionRenderRefusal>,
    },
}

const READY_CAPACITY: usize = 4;

#[derive(Default)]
struct Slots {
    pending: Option<Job>,
    pending_motion: Option<MotionJob>,
    running: Option<(Epoch, PresentedPostViField)>,
    running_motion: Option<(Epoch, MotionSlotKey)>,
    // Publication clears running before the GPU fence returns. An idle waiter
    // waking on publication must still see the outstanding submission.
    retiring: bool,
    ready: VecDeque<(Epoch, PresentedPostViField)>,
    ready_motion: Option<(Epoch, MotionSlotKey, Result<Arc<GpuComposedImage>, MotionRenderRefusal>)>,
    latest_motion_samples: Vec<Arc<HleViewSample>>,
}

#[derive(Default)]
pub(super) struct Shared {
    pub stamp: AtomicU64,
    /// Ordinary HD scene epoch (advanced ONLY on real scale/device/scene resets,
    /// NEVER by motion toggle, suspend, or `PairRejected`).
    scene: AtomicU64,
    /// Dedicated motion epoch (advanced on motion toggle/suspend AND on full
    /// ordinary-HD `invalidate_scene`). Cancelling motion work never drops
    /// ordinary HD jobs or committed HLE passes.
    motion_epoch: AtomicU64,
    pub(super) finished_images: AtomicU64,
    pub(super) ready_overwrites: AtomicU64,
    pub(super) unretired_reuses: AtomicU64,
    closed: AtomicBool,
    worker_started: AtomicBool,
    slots: Mutex<Slots>,
    changed: Condvar,
    thread: OnceLock<thread::Thread>,
    pub raster_reuse_disabled: AtomicBool,
    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub replayed_ops: AtomicU64,
    pub vi_edge_blanking: AtomicBool,
    pub hle_widescreen_nonempty: AtomicBool,
    pub motion_capture_enabled: AtomicBool,
    pub motion_capture_generation: AtomicU64,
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

    pub(super) fn ordinary_scene_epoch(&self) -> u64 {
        self.scene.load(Ordering::Acquire)
    }

    pub(super) fn scene_epoch(&self) -> crate::interpolation::scene::SceneEpoch {
        crate::interpolation::scene::SceneEpoch::new(self.motion_epoch.load(Ordering::Acquire))
    }

    /// Full scene invalidation (scale/device/ordinary-HD reset): advances BOTH
    /// the ordinary-HD `scene` epoch and the dedicated `motion_epoch`.
    pub(super) fn invalidate_scene(&self) -> crate::interpolation::scene::SceneEpoch {
        let _ = self.scene.fetch_add(1, Ordering::AcqRel);
        let next = self
            .motion_epoch
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        if let Ok(mut slots) = self.slots.lock() {
            slots.pending_motion = None;
            slots.ready_motion = None;
            slots.latest_motion_samples.clear();
        }
        self.changed.notify_all();
        crate::interpolation::scene::SceneEpoch::new(next)
    }

    /// Motion-only invalidation (toggle off/on, suspend, pause/drawer/netplay/
    /// pressure): advances `motion_epoch` and discards queued/ready motion
    /// slots & view samples WITHOUT touching ordinary-HD `scene` epoch or
    /// discarding ordinary HD jobs!
    pub(super) fn invalidate_motion(&self) -> crate::interpolation::scene::SceneEpoch {
        let next = self
            .motion_epoch
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        if let Ok(mut slots) = self.slots.lock() {
            slots.pending_motion = None;
            slots.ready_motion = None;
            slots.latest_motion_samples.clear();
        }
        self.changed.notify_all();
        crate::interpolation::scene::SceneEpoch::new(next)
    }

    pub(super) fn publish_motion_samples(&self, samples: &[Arc<HleViewSample>]) {
        if !self.motion_capture_enabled.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut slots) = self.slots.lock() else {
            return;
        };
        let current_scene = self.scene_epoch();
        slots.latest_motion_samples.clear();
        for sample in samples {
            if sample.snapshot.epoch == current_scene {
                slots.latest_motion_samples.push(Arc::clone(sample));
            }
        }
    }

    pub(super) fn latest_motion_samples(&self) -> Vec<Arc<HleViewSample>> {
        if !self.motion_capture_enabled.load(Ordering::Acquire) {
            return Vec::new();
        }
        let Ok(slots) = self.slots.lock() else {
            return Vec::new();
        };
        let current_scene = self.scene_epoch();
        slots
            .latest_motion_samples
            .iter()
            .filter(|s| s.snapshot.epoch == current_scene)
            .cloned()
            .collect()
    }

    pub(super) fn ensure_worker_started<T>(
        self: &Arc<Self>,
        work: impl FnOnce() -> (
            Box<dyn FnMut(WorkerTask) -> (WorkerOutput, Option<T>) + Send>,
            Box<dyn FnMut(T) -> Result<(), CallbackError> + Send>,
        ),
    ) -> Result<(), Refusal>
    where
        T: 'static,
    {
        if self.closed.load(Ordering::Acquire) {
            return Err(Refusal::WorkerUnavailable);
        }
        if self
            .worker_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(());
        }
        let (mut work_fn, mut retire_fn) = work();
        if let Err(reason) = self.start_fenced_tasks(
            move |task| work_fn(task),
            move |sub| retire_fn(sub),
        ) {
            self.worker_started.store(false, Ordering::Release);
            return Err(reason);
        }
        Ok(())
    }

    /// Submit one replaceable 120 Hz motion scratch slot request. Ordinary
    /// delivery always runs ahead of motion slots; epoch mismatches (either
    /// worker `Epoch` or `slot_key.epoch`) are rejected immediately on enqueue.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn submit_motion(&self, job: MotionJob) -> Result<(), MotionRenderRefusal> {
        if self.closed.load(Ordering::Acquire) {
            return Err(MotionRenderRefusal::GpuRenderFailed("worker closed".into()));
        }
        let Ok(mut slots) = self.slots.lock() else {
            return Err(MotionRenderRefusal::GpuRenderFailed("slots poisoned".into()));
        };
        let current_epoch = self.epoch();
        let current_motion_epoch = self.scene_epoch();
        if job.epoch != current_epoch || job.slot_key.epoch != current_motion_epoch {
            return Err(MotionRenderRefusal::StaleEpoch);
        }
        let replaced = slots.pending_motion.replace(job);
        drop(slots);
        drop(replaced);
        if let Some(worker) = self.thread.get() {
            worker.unpark();
        }
        self.changed.notify_all();
        Ok(())
    }

    /// Non-blocking take of a completed motion slot matching `slot_key` and
    /// the current epoch. Stale results are discarded immediately.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn take_motion_slot(
        &self,
        slot_key: MotionSlotKey,
    ) -> Option<Result<Arc<GpuComposedImage>, MotionRenderRefusal>> {
        let Ok(mut slots) = self.slots.lock() else {
            return None;
        };
        let current_epoch = self.epoch();
        let current_motion_epoch = self.scene_epoch();
        let matches = slots.ready_motion.as_ref().is_some_and(|(ep, key, _)| {
            *ep == current_epoch && key.epoch == current_motion_epoch && *key == slot_key
        });
        if matches {
            return slots.ready_motion.take().map(|(_, _, res)| res);
        }
        if slots
            .ready_motion
            .as_ref()
            .is_some_and(|(ep, key, _)| *ep != current_epoch || key.epoch != current_motion_epoch)
        {
            slots.ready_motion = None;
        }
        None
    }

    /// Bounded non-consuming wait until all queued and in-flight ordinary HD
    /// and motion jobs have finished (used by qualification harnesses so real
    /// GPU worker completions are observed without polling loops).
    pub(crate) fn wait_until_worker_idle(&self, timeout: Duration) -> bool {
        let Ok(slots) = self.slots.lock() else {
            return false;
        };
        let Ok((_slots, timed)) = self.changed.wait_timeout_while(slots, timeout, |slots| {
            !self.closed.load(Ordering::Acquire)
                && (slots.pending.is_some()
                    || slots.running.is_some()
                    || slots.pending_motion.is_some()
                    || slots.running_motion.is_some()
                    || slots.retiring)
        }) else {
            return false;
        };
        !timed.timed_out() && !self.closed.load(Ordering::Acquire)
    }

    /// Bounded diagnostic wait for one exact motion slot (tests & diagnostics).
    #[cfg(test)]
    pub(crate) fn wait_motion_slot(
        &self,
        slot_key: MotionSlotKey,
        timeout: Duration,
    ) -> Result<Arc<GpuComposedImage>, MotionRenderRefusal> {
        let start = Instant::now();
        let mut slots = self
            .slots
            .lock()
            .map_err(|_| MotionRenderRefusal::GpuRenderFailed("slots poisoned".into()))?;
        loop {
            if self.closed.load(Ordering::Acquire) {
                return Err(MotionRenderRefusal::GpuRenderFailed("worker closed".into()));
            }
            let epoch = self.epoch();
            let motion_epoch = self.scene_epoch();
            if let Some((ep, key, _)) = slots.ready_motion.as_ref() {
                if *ep != epoch || key.epoch != motion_epoch {
                    slots.ready_motion = None;
                    return Err(MotionRenderRefusal::StaleEpoch);
                }
                if *key == slot_key {
                    return slots.ready_motion.take().unwrap().2;
                }
            }
            let in_flight = slots.running_motion.as_ref().is_some_and(|(ep, key)| {
                *ep == epoch && key.epoch == motion_epoch && *key == slot_key
            }) || slots.pending_motion.as_ref().is_some_and(|j| {
                j.epoch == epoch && j.slot_key.epoch == motion_epoch && j.slot_key == slot_key
            });
            if !in_flight {
                return Err(MotionRenderRefusal::StaleEpoch);
            }
            let Some(left) = timeout.checked_sub(start.elapsed()) else {
                return Err(MotionRenderRefusal::GpuRenderFailed("motion slot timed out".into()));
            };
            let (next, timed) = self
                .changed
                .wait_timeout(slots, left)
                .map_err(|_| MotionRenderRefusal::GpuRenderFailed("condvar poisoned".into()))?;
            slots = next;
            if timed.timed_out() {
                return Err(MotionRenderRefusal::GpuRenderFailed("motion slot timed out".into()));
            }
        }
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
    #[cfg(test)]
    pub(super) fn start_fenced<T>(
        self: &Arc<Self>,
        mut work: impl FnMut(Job) -> (PresentedPostViField, Option<T>) + Send + 'static,
        retire: impl FnMut(T) -> Result<(), CallbackError> + Send + 'static,
    ) -> Result<(), Refusal> {
        self.start_fenced_tasks(
            move |task| match task {
                WorkerTask::Ordinary(job) => {
                    let (field, sub) = work(job);
                    (WorkerOutput::Ordinary(field), sub)
                }
                WorkerTask::Motion(job) => (
                    WorkerOutput::Motion {
                        slot_key: job.slot_key,
                        result: Err(MotionRenderRefusal::GpuRenderFailed(
                            "motion renderer not installed".into(),
                        )),
                    },
                    None,
                ),
            },
            retire,
        )
    }

    pub(super) fn start_fenced_tasks<T>(
        self: &Arc<Self>,
        work: impl FnMut(WorkerTask) -> (WorkerOutput, Option<T>) + Send + 'static,
        retire: impl FnMut(T) -> Result<(), CallbackError> + Send + 'static,
    ) -> Result<(), Refusal> {
        let state = Arc::clone(self);
        thread::Builder::new()
            .name("fn64-presentation-geometry".into())
            .spawn(move || state.run_tasks(work, retire))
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

    #[cfg(test)]
    fn run<T>(
        self: Arc<Self>,
        mut work: impl FnMut(Job) -> (PresentedPostViField, Option<T>),
        retire: impl FnMut(T) -> Result<(), CallbackError>,
    ) {
        self.run_tasks(
            move |task| match task {
                WorkerTask::Ordinary(job) => {
                    let (field, sub) = work(job);
                    (WorkerOutput::Ordinary(field), sub)
                }
                WorkerTask::Motion(job) => (
                    WorkerOutput::Motion {
                        slot_key: job.slot_key,
                        result: Err(MotionRenderRefusal::GpuRenderFailed(
                            "motion renderer not installed".into(),
                        )),
                    },
                    None,
                ),
            },
            retire,
        );
    }

    fn run_tasks<T>(
        self: Arc<Self>,
        mut work: impl FnMut(WorkerTask) -> (WorkerOutput, Option<T>),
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
            // Ordinary delivery ALWAYS takes priority over optional motion slots.
            let next_task = {
                let mut slots = self.slots.lock().unwrap();
                if slots.retiring && (slots.pending.is_some() || slots.pending_motion.is_some()) {
                    self.unretired_reuses.fetch_add(1, Ordering::Relaxed);
                }
                if let Some(job) = slots.pending.take() {
                    slots.running = Some((job.epoch, job.native.share_native_field()));
                    Some(WorkerTask::Ordinary(job))
                } else if let Some(mjob) = slots.pending_motion.take() {
                    slots.running_motion = Some((mjob.epoch, mjob.slot_key));
                    Some(WorkerTask::Motion(mjob))
                } else {
                    None
                }
            };
            let Some(task) = next_task else {
                thread::park();
                continue;
            };
            let (job_tick, submission) = match task {
                WorkerTask::Ordinary(job) => {
                    let epoch = job.epoch;
                    let job_tick = tick(&job.native);
                    let started = trace::armed().then(Instant::now);
                    let current = epoch == self.epoch();
                    trace::record(Kind::JobStart, job_tick, u64::from(!current), NONE);
                    let (output, submission) = current
                        .then(|| work(WorkerTask::Ordinary(job)))
                        .unzip();
                    let result = output.and_then(|out| match out {
                        WorkerOutput::Ordinary(f) => Some(f),
                        WorkerOutput::Motion { .. } => None,
                    });
                    let refused_image = result
                        .as_ref()
                        .is_some_and(|field| field.presentation_geometry().is_err());
                    let mut slots = self.slots.lock().unwrap();
                    slots.running.take();
                    slots.retiring = submission.as_ref().is_some_and(Option::is_some);
                    let result = result.filter(|_| {
                        self.epoch() == epoch && !self.closed.load(Ordering::Acquire)
                    });
                    let published = result.is_some();
                    let mut old = None;
                    if let Some(field) = result {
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
                    (job_tick, submission.flatten())
                }
                WorkerTask::Motion(mjob) => {
                    let epoch = mjob.epoch;
                    let slot_key = mjob.slot_key;
                    let job_tick = slot_key.deadline_index;
                    let started = trace::armed().then(Instant::now);
                    let current =
                        epoch == self.epoch() && slot_key.epoch == self.scene_epoch();
                    trace::record(
                        Kind::MotionJobStart,
                        job_tick,
                        slot_key.deadline_index,
                        u64::from(!current),
                    );
                    let (output, submission) = current
                        .then(|| work(WorkerTask::Motion(mjob)))
                        .unzip();
                    let mut slots = self.slots.lock().unwrap();
                    slots.running_motion.take();
                    slots.retiring = submission.as_ref().is_some_and(Option::is_some);
                    let fresh = self.epoch() == epoch
                        && self.scene_epoch() == slot_key.epoch
                        && !self.closed.load(Ordering::Acquire);
                    let mut published = false;
                    let mut refused = false;
                    if fresh {
                        if let Some(WorkerOutput::Motion { slot_key, result }) = output {
                            refused = result.is_err();
                            if refused {
                                trace::record(Kind::MotionRefused, job_tick, 1, NONE);
                            }
                            slots.ready_motion = Some((epoch, slot_key, result));
                            published = true;
                        }
                    }
                    drop(slots);
                    if let Some(started) = started {
                        let outcome = match (published, refused) {
                            (true, false) => 0,
                            (false, _) => 1,
                            (true, true) => 2,
                        };
                        trace::record(
                            Kind::MotionJobEnd,
                            job_tick,
                            started.elapsed().as_nanos() as u64,
                            outcome,
                        );
                    }
                    (job_tick, submission.flatten())
                }
            };
            self.changed.notify_all();
            // A fast producer can replace a ready image while its commands
            // still occupy the drawable queue. Publish immediately for ordered
            // sampling, then retire even invalidated work before taking the
            // latest pending field. Never hold slots across the device wait.
            if let Some(submission) = submission {
                let waiting = trace::armed().then(Instant::now);
                if let Err(error) = retire(submission) {
                    // A timeout leaves GPU work outstanding. This control
                    // stays closed so a replacement cannot submit over it.
                    self.close();
                    self.record_fallback(PresentationFallbackDiagnostic::GpuRenderFailed);
                    eprintln!("[fn64-render-wgpu] presentation submission failed: {error}");
                    break;
                }
                self.slots.lock().unwrap().retiring = false;
                self.changed.notify_all();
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
                endpoint_key: MotionEndpointKey::Bank(1),
                scale: PresentationGeometryScale::X2,
                mode: super::super::PresentationComposeMode::Direct,
                seed: Default::default(),
                cleared_by_rdp: false,
                draws: Default::default(),
                lineage: Default::default(),
                widescreen: None,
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
    fn unretired_reuse_counter_detects_dispatch_with_an_outstanding_fence() {
        let control = PresentationGeometryControl::default();
        let state = &control.0;
        state.submit(job(state, &native())).unwrap();
        // Inject the invalid ordering without touching GPU resources.
        state.slots.lock().unwrap().retiring = true;
        Arc::clone(state).run(
            |work| {
                state.close();
                (work.native, None::<()>)
            },
            |()| unreachable!(),
        );
        assert_eq!(control.unretired_reuses(), 1);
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
        assert!(!control.wait_until_worker_idle(Duration::ZERO));
        let second = native_at(2);
        state.submit(job(state, &second)).unwrap();
        assert!(state
            .take_within(Some(&second), Duration::from_millis(20))
            .is_none());
        state.submit(job(state, &native_at(3))).unwrap();
        release.send(()).unwrap();
        assert_eq!(observed.recv_timeout(timeout).unwrap(), 3);
        assert!(control.wait_until_worker_idle(timeout));
        assert_eq!(control.unretired_reuses(), 0);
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

    /// Construct a real `MotionJob` for worker scheduling, preemption,
    /// epoch-rejection, and post-submit retirement tests.
    fn synthetic_motion_job(
        state: &Shared,
        slot_key: MotionSlotKey,
        epoch_override: Option<Epoch>,
    ) -> MotionJob {
        use crate::hle::provenance::{HleReplayPass, HleViewSample};
        use crate::interpolation::matching::{plan_frame_pair, PlannerScratch};
        use crate::interpolation::scene::{
            FrameSnapshot, InterpTelemetryCounters, MotionGuardPolicy,
        };
        use crate::interpolation::tests::scenes::scene_discriminating_translation_midpoint;
        use crate::targets::{ColorTargetFormat, ColorTargetKey};

        let script = scene_discriminating_translation_midpoint(0);
        let (prev_snap, curr_snap) = script.build_snapshot_pair(1, 2, 16_666_667, 33_333_334, true);
        let pair = plan_frame_pair(
            Arc::clone(&prev_snap),
            Arc::clone(&curr_snap),
            &MotionGuardPolicy::v1(),
            &mut PlannerScratch::new(),
            &mut InterpTelemetryCounters::new(),
        )
        .expect("synthetic scene plans cleanly");
        let target_key = ColorTargetKey::try_new(
            fn64_render_ir::PhysicalAddress::try_new(0x0010_0000).unwrap(),
            crate::targets::ColorTargetExtent::try_new(320, 240).unwrap(),
            ColorTargetFormat::Rgba16,
        )
        .unwrap();
        let make_sample = |snap: Arc<FrameSnapshot>, gen: u64| {
            Arc::new(HleViewSample {
                snapshot: snap,
                replay_pass: Arc::new(HleReplayPass {
                    target_key,
                    z_key: None,
                    clear_rgba: Some([0, 0, 0, 255]),
                    ops: Vec::new(),
                    hud_suffix_start: None,
                    hud_suffix_signature: 1,
                    estimated_bytes: 0,
                }),
                committed_target_bytes: Arc::new(Vec::new()),
                target_key,
                write_generation: gen,
                hud_suffix_signature: 1,
                estimated_bytes: 256,
            })
        };
        MotionJob {
            epoch: epoch_override.unwrap_or_else(|| state.epoch()),
            slot_key,
            pair: Arc::new(pair),
            prev_sample: make_sample(prev_snap, 1),
            curr_sample: make_sample(curr_snap, 2),
            endpoints: MotionEndpoints::SyntheticForWorkerScheduling,
            native: native_at(slot_key.deadline_index),
            alpha: RationalAlpha::try_new(1, 2).unwrap(),
            scale: PresentationGeometryScale::X2,
            msaa: PresentationMsaa::Off,
            force_full_reconstruct: false,
        }
    }

    /// Interleaving closed:
    /// 1. A real `MotionJob` (submitted via `submit_motion`) and an ordinary
    ///    `Job` are both pending while an earlier job is executing -> ordinary
    ///    delivery MUST preempt the pending motion slot, AND each job's GPU
    ///    submission MUST retire strictly BEFORE the next job starts.
    /// 2. A `MotionJob` with stale `slot_key.epoch` or stale `job.epoch` MUST
    ///    be rejected on enqueue (`Err(MotionRenderRefusal::StaleEpoch)`).
    /// 3. A `MotionJob` that returns `Err(StatusRingBusy)` AFTER submitting 3D
    ///    GPU work (`Some(sub)`) MUST still retire `sub` strictly before the
    ///    next job starts (B6).
    /// 4. Scene invalidation while a `MotionJob` is executing MUST discard its
    ///    result from `take_motion_slot` / `wait_motion_slot` while STILL
    ///    retiring its GPU submission before exit.
    #[test]
    fn ordinary_job_preempts_pending_motion_slot_and_epoch_invalidation_discards_stale_motion() {
        let control = PresentationGeometryControl::default();
        control.set_scale(Some(PresentationGeometryScale::X2));
        let state = &control.0;

        let (events_tx, events_rx) = mpsc::channel::<String>();
        let (resume, proceed) = mpsc::channel::<()>();

        let first = native_at(1);
        state.submit(job(state, &first)).unwrap();
        let events_work = events_tx.clone();
        let events_retire = events_tx;
        state
            .start_fenced_tasks(
                move |task| match task {
                    WorkerTask::Ordinary(job) => {
                        let t = tick(&job.native);
                        events_work.send(format!("start:ordinary:{t}")).unwrap();
                        proceed.recv().unwrap();
                        (WorkerOutput::Ordinary(job.native), Some(t))
                    }
                    WorkerTask::Motion(mjob) => {
                        let id = mjob.slot_key.deadline_index;
                        events_work.send(format!("start:motion:{id}")).unwrap();
                        proceed.recv().unwrap();
                        // Simulate a post-submit mid-slot refusal (B6): returns
                        // `Err(StatusRingBusy)` WITH `Some(id)` GPU submission!
                        (
                            WorkerOutput::Motion {
                                slot_key: mjob.slot_key,
                                result: Err(MotionRenderRefusal::StatusRingBusy),
                            },
                            Some(id),
                        )
                    }
                },
                move |id| {
                    events_retire.send(format!("retire:{id}")).unwrap();
                    Ok(())
                },
            )
            .unwrap();

        let timeout = Duration::from_secs(3);
        assert_eq!(events_rx.recv_timeout(timeout).unwrap(), "start:ordinary:1");

        let cur_epoch = state.epoch();
        // (b1) Stale `slot_key.epoch` MUST be rejected immediately on enqueue!
        let stale_slot_key = MotionSlotKey {
            epoch: crate::interpolation::scene::SceneEpoch::new(cur_epoch.scene + 99),
            prev_seq: crate::interpolation::scene::TaskSeq::new(1),
            curr_seq: crate::interpolation::scene::TaskSeq::new(2),
            overlay_rev: crate::interpolation::scene::OverlayRevision::new(1),
            deadline_index: 999,
        };
        assert_eq!(
            state.submit_motion(synthetic_motion_job(state, stale_slot_key, None)),
            Err(MotionRenderRefusal::StaleEpoch)
        );
        // (b2) Stale `job.epoch` MUST also be rejected immediately on enqueue!
        let valid_key_100 = MotionSlotKey {
            epoch: crate::interpolation::scene::SceneEpoch::new(cur_epoch.scene),
            prev_seq: crate::interpolation::scene::TaskSeq::new(1),
            curr_seq: crate::interpolation::scene::TaskSeq::new(2),
            overlay_rev: crate::interpolation::scene::OverlayRevision::new(1),
            deadline_index: 100,
        };
        let wrong_job_epoch = Epoch {
            scale: cur_epoch.scale + 1,
            scene: cur_epoch.scene,
        };
        assert_eq!(
            state.submit_motion(synthetic_motion_job(
                state,
                valid_key_100,
                Some(wrong_job_epoch),
            )),
            Err(MotionRenderRefusal::StaleEpoch)
        );

        // (a) Enqueue a valid MotionJob FIRST, THEN an ordinary job #2 while
        // ordinary job #1 is still in flight. Ordinary job #2 MUST preempt the
        // pending MotionJob, and job #1 MUST retire strictly before job #2 starts!
        state
            .submit_motion(synthetic_motion_job(state, valid_key_100, None))
            .expect("valid motion job enqueues");
        let second = native_at(2);
        state.submit(job(state, &second)).unwrap();

        // Release ordinary job #1 -> MUST retire:1 THEN start:ordinary:2 (NOT motion:100!).
        resume.send(()).unwrap();
        assert_eq!(events_rx.recv_timeout(timeout).unwrap(), "retire:1");
        assert_eq!(events_rx.recv_timeout(timeout).unwrap(), "start:ordinary:2");

        // Release ordinary job #2 -> MUST retire:2 THEN start:motion:100.
        resume.send(()).unwrap();
        assert_eq!(events_rx.recv_timeout(timeout).unwrap(), "retire:2");
        assert_eq!(events_rx.recv_timeout(timeout).unwrap(), "start:motion:100");

        // (c) Enqueue ordinary job #3 while motion:100 is executing. Release
        // motion:100 (which returns Err(StatusRingBusy) WITH Some(100)!) ->
        // MUST retire:100 BEFORE start:ordinary:3!
        let third = native_at(3);
        state.submit(job(state, &third)).unwrap();
        resume.send(()).unwrap();
        assert_eq!(events_rx.recv_timeout(timeout).unwrap(), "retire:100");
        assert_eq!(events_rx.recv_timeout(timeout).unwrap(), "start:ordinary:3");
        // Verify motion:100 refusal is observable for the matching current epoch.
        assert!(matches!(
            state.take_motion_slot(valid_key_100),
            Some(Err(MotionRenderRefusal::StatusRingBusy))
        ));
        resume.send(()).unwrap();
        assert_eq!(events_rx.recv_timeout(timeout).unwrap(), "retire:3");

        // (b3) Enqueue motion:200, wait until it is executing, then invalidate
        // the scene mid-flight -> submission 200 MUST STILL retire, and the
        // stale result MUST be discarded (not visible via take/wait).
        let valid_key_200 = MotionSlotKey {
            epoch: crate::interpolation::scene::SceneEpoch::new(cur_epoch.scene),
            prev_seq: crate::interpolation::scene::TaskSeq::new(2),
            curr_seq: crate::interpolation::scene::TaskSeq::new(3),
            overlay_rev: crate::interpolation::scene::OverlayRevision::new(1),
            deadline_index: 200,
        };
        state
            .submit_motion(synthetic_motion_job(state, valid_key_200, None))
            .expect("second motion job enqueues");
        assert_eq!(events_rx.recv_timeout(timeout).unwrap(), "start:motion:200");
        state.invalidate_scene();
        resume.send(()).unwrap();
        assert_eq!(events_rx.recv_timeout(timeout).unwrap(), "retire:200");
        assert!(state.take_motion_slot(valid_key_200).is_none());
        assert!(matches!(
            state.wait_motion_slot(valid_key_200, Duration::ZERO),
            Err(MotionRenderRefusal::StaleEpoch)
        ));
        state.close();
    }

    /// Forced-interleaving test: calling `invalidate_motion()` while an
    /// ordinary HD job is in-flight MUST cancel pending motion slots WITHOUT
    /// discarding the in-flight ordinary HD job or bumping `Epoch::scene`.
    #[test]
    fn invalidate_motion_preserves_in_flight_ordinary_hd_job() {
        let control = PresentationGeometryControl::default();
        let state = &control.0;
        let (started_tx, started_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let timeout = Duration::from_secs(2);

        state
            .start_fenced_tasks(
                move |task| match task {
                    WorkerTask::Ordinary(job) => {
                        let _ = started_tx.send(());
                        resume_rx.recv().unwrap();
                        (WorkerOutput::Ordinary(job.native), Some(()))
                    }
                    WorkerTask::Motion(mjob) => (
                        WorkerOutput::Motion {
                            slot_key: mjob.slot_key,
                            result: Err(MotionRenderRefusal::StatusRingBusy),
                        },
                        Some(()),
                    ),
                },
                |()| Ok(()),
            )
            .unwrap();

        let ordinary = native_at(42);
        state.submit(job(state, &ordinary)).unwrap();
        started_rx.recv_timeout(timeout).unwrap();

        // Queue a motion slot behind the in-flight ordinary HD job, then call
        // `invalidate_motion()` (as happens on pause/drawer/suspend/toggle).
        let motion_key = MotionSlotKey {
            epoch: state.scene_epoch(),
            prev_seq: crate::interpolation::scene::TaskSeq::new(1),
            curr_seq: crate::interpolation::scene::TaskSeq::new(2),
            overlay_rev: crate::interpolation::scene::OverlayRevision::new(1),
            deadline_index: 7,
        };
        state
            .submit_motion(synthetic_motion_job(state, motion_key, None))
            .expect("motion job enqueues");
        let hd_epoch_before = state.ordinary_scene_epoch();
        let next_motion_epoch = state.invalidate_motion();
        assert_eq!(state.ordinary_scene_epoch(), hd_epoch_before);
        assert_ne!(next_motion_epoch, motion_key.epoch);

        // Release the in-flight ordinary HD job -> MUST still publish and be
        // returned cleanly by `wait_for`, proving ordinary HD is never starved!
        resume_tx.send(()).unwrap();
        let delivered = state
            .wait_for(&ordinary, timeout)
            .expect("ordinary HD job MUST survive invalidate_motion()");
        assert!(delivered.same_native_field(&ordinary));
        assert!(state.take_motion_slot(motion_key).is_none());
        state.close();
    }
}

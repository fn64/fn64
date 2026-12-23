//! One active raster, one replaceable pending field, and one complete paired result.

use super::trace::{self, Kind, NONE};
use super::{PublishedGeometry, Refusal};
use fn64_render::PresentedPostViField;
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
}

#[derive(Default)]
struct Slots {
    pending: Option<Job>,
    running: Option<(Epoch, PresentedPostViField)>,
    ready: Option<(Epoch, PresentedPostViField)>,
}

#[derive(Default)]
pub(super) struct Shared {
    pub stamp: AtomicU64,
    scene: AtomicU64,
    closed: AtomicBool,
    slots: Mutex<Slots>,
    changed: Condvar,
    thread: OnceLock<thread::Thread>,
    pub raster_reuse_disabled: AtomicBool,
    pub vi_edge_blanking: AtomicBool,
    pub shared_device: Mutex<super::DeviceSlot>,
    pub texture_pack: crate::texture_pack::TexturePackControl,
    pub interpolation: crate::interpolation::PresentationInterpolationControl,
}

impl Shared {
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
            return Err(Refusal::WorkerUnavailable);
        }
        let mut slots = self.slots.try_lock().map_err(|error| {
            trace::record(Kind::SubmitRefused, tick, 1, NONE);
            match error {
                std::sync::TryLockError::WouldBlock => Refusal::Superseded,
                std::sync::TryLockError::Poisoned(_) => Refusal::WorkerUnavailable,
            }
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

    pub(super) fn take(&self) -> Option<PresentedPostViField> {
        let Ok(mut slots) = self.slots.try_lock() else {
            trace::record(Kind::Take, NONE, 1, NONE);
            return None;
        };
        let Some((epoch, field)) = slots.ready.take() else {
            drop(slots);
            trace::record(Kind::Take, NONE, 0, NONE);
            return None;
        };
        drop(slots);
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
            if let Some((stamp, ready)) = &slots.ready {
                if ready.same_native_field(field) {
                    if *stamp != epoch {
                        return Err(Refusal::SettingChanged);
                    }
                    return Ok(slots.ready.take().unwrap().1);
                }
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
    pub(super) fn start(
        self: &Arc<Self>,
        work: impl FnMut(Job) -> PresentedPostViField + Send + 'static,
    ) -> Result<(), Refusal> {
        let state = Arc::clone(self);
        thread::Builder::new()
            .name("fn64-presentation-geometry".into())
            .spawn(move || state.run(work))
            .map_err(|_| Refusal::WorkerUnavailable)?;
        Ok(())
    }

    fn run(self: Arc<Self>, mut work: impl FnMut(Job) -> PresentedPostViField) {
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
            let result = current.then(|| work(job));
            let refused_image = result
                .as_ref()
                .is_some_and(|field| field.presentation_geometry().is_err());
            let mut slots = self.slots.lock().unwrap();
            slots.running.take();
            let old = if let Some(field) =
                result.filter(|_| self.epoch() == epoch && !self.closed.load(Ordering::Acquire))
            {
                slots.ready.replace((epoch, field))
            } else {
                None
            };
            let published = slots
                .ready
                .as_ref()
                .is_some_and(|(_, field)| tick(field) == job_tick);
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
        let mut regs = [0; 14];
        regs[0] = 2;
        regs[1] = 0x100;
        regs[2] = 2;
        regs[9] = 2;
        regs[10] = 2;
        let mut field = PresentedPostViField::rgba8888(
            fn64_render::ViPresentation {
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
            },
        }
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
}

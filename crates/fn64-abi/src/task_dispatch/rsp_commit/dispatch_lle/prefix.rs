//! The interpreter keeps the only issue history and all DMA before-images.
//! Give the worker one contiguous FIFO prefix without draining either. The
//! normal assembler and the temporal guest-read arena still seal the task.

use super::*;
use fn64_audio::rsp::runtime::RspMachine;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

#[derive(Default)]
pub(super) struct Stream {
    offered: bool,
    census: Option<(Arc<AtomicBool>, usize)>,
}

impl Stream {
    pub(super) fn offer(&mut self, machine: &mut RspMachine<'_>) {
        if self.offered || machine.pending_dp_submissions().is_empty() {
            return;
        }
        // One private job per task. Allow a useful amount of raster work
        // to accumulate while leaving time for its decode and execution.
        if !RENDER_BACKEND.with_borrow(|slot| {
            matches!(slot, Some(RegisteredRenderBackend::Threaded(worker))
                if machine.ctx.steps >= worker.prefix_after_steps)
        }) {
            return;
        }
        let submissions = machine.pending_dp_submissions();
        let first = &submissions[0];
        if first.is_xbus() {
            return;
        }
        let start = first.start;
        let mut end = start;
        let mut count = 0;
        for submission in submissions {
            if submission.start != end || submission.is_xbus() {
                break;
            }
            end = submission.end;
            count += 1;
        }
        if end - start < 12 * 1024 && count == submissions.len() {
            return;
        }
        if machine.read_cp0(11)
            & (fn64_runtime::DPC_STATUS_XBUS_DMEM_DMA
                | fn64_runtime::DPC_STATUS_FREEZE
                | fn64_runtime::DPC_STATUS_FLUSH)
            != 0
            || !raw_dpc_task_batch_enabled()
            || !RAW_DPC_SESSION.with_borrow(Option::is_some)
            || async_lle_render_pending()
            || has_gpu_resident_ranges()
            || with_host(|host| {
                host.device_fabric.pending_dpc_submission().is_some()
                    || host.device_fabric.stalled_dpc().is_some()
            })
        {
            return;
        }
        let mut words = Vec::with_capacity((end - start) as usize / 4);
        for submission in &machine.pending_dp_submissions()[..count] {
            let RspDpCommandSource::RdramWords(payload) = submission.source() else {
                return;
            };
            words.extend_from_slice(payload);
        }
        let Ok(scan) = fn64_render::inspect_raw_rdp_structural_workload(&words) else {
            return;
        };
        let Some(work) = scan.complete() else {
            return;
        };
        if work.sync_sites().full() != 0
            || work.triangles().total() + work.rectangles().total() == 0
        {
            return;
        }
        let Some(storage) = machine.rdram.get(..fn64_runtime::rdram::DEFAULT_RDRAM_SIZE) else {
            return;
        };
        let Ok(submission) =
            fn64_render::OwnedRawDpcSubmission::from_rdram_words(start, end, words)
        else {
            return;
        };
        let Ok(layout) = fn64_render::ir::PhysicalMemoryLayout::try_new(storage.len() as u32)
        else {
            return;
        };
        // A scratch queue owns this sequence. No fabric event is reserved.
        let capture = fn64_render::OwnedRawDpcCapture::new(
            submission,
            layout,
            1,
            fn64_render::ir::TemporalBoundary::new(1, fn64_render::ir::DpInterruptState::Clear),
        );
        self.offered = RENDER_BACKEND.with_borrow_mut(|slot| {
            let Some(RegisteredRenderBackend::Threaded(worker)) = slot else {
                return false;
            };
            let started = rsp_dpc_task_census_enabled().then(|| Arc::new(AtomicBool::new(false)));
            self.census = started
                .clone()
                .map(|flag| (flag, machine.pending_dp_submissions().len()));
            worker.start_private_prefix(capture, storage, started)
        });
        #[cfg(test)]
        if self.offered {
            if let Some(hook) = AFTER_PREFIX.take() {
                hook();
            }
        }
        if self.offered && rsp_dpc_task_census_enabled() {
            eprintln!(
                "[rsp-dpc-prefix] step={} ends={count} bytes={}",
                machine.ctx.steps,
                end - start
            );
        }
    }

    pub(super) fn at_break(&self, machine: &RspMachine<'_>) {
        if !machine.pending_dp_submissions().is_empty() {
            RENDER_BACKEND.with_borrow_mut(|slot| {
                if let Some(RegisteredRenderBackend::Threaded(worker)) = slot {
                    // A scheduling hint only. No guest state depends on the
                    // preceding task being representative (or even present).
                    worker.prefix_after_steps = machine.ctx.steps * 2 / 5;
                }
            });
        }
        if let (true, Some((started, ends))) = (self.offered, &self.census) {
            eprintln!(
                "[rsp-dpc-overlap] worker_entered={} later_ends={}",
                started.load(Ordering::Acquire),
                machine.pending_dp_submissions().len() - ends
            );
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if self.offered {
            RENDER_BACKEND.with_borrow_mut(|slot| {
                if let Some(backend) = slot
                    .as_mut()
                    .and_then(RegisteredRenderBackend::try_backend_mut)
                {
                    backend.discard_raw_dpc_prefix();
                }
            });
        }
    }
}

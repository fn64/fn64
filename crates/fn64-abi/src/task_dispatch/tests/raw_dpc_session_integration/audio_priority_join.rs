//! The raw-DPC retirement deadline against a renderer worker that has not
//! replied: guest time, presentation, and audio-side RSP work proceed on the
//! guest clock alone.
//!
//! Before the deadline policy, a VI edge polled the worker with a wall-clock
//! `recv_timeout` budget and, on timeout, re-presented the previous field.
//! That kept audio flowing but let host speed choose the guest cycle at which
//! DP completed. Now the batch's retirement instant is fixed at handoff
//! (`schedule_raw_dpc_task_batch`), a VI edge before it re-presents without
//! touching the worker at all, and the only join before the deadline is a
//! later graphics task's.
//!
//! **These tests drive the real path, not a model of it.** The backend is a
//! genuine `fn64_render_wgpu::WgpuBackend` registered through the production
//! `set_threaded_render_backend`, so `execute_raw_dpc_task_batch` really runs
//! on the dedicated `fn64-rdp` worker thread, and guest time moves only
//! through `advance_virtual_time` (the host's `commit_time_target`). The only
//! test-owned part is `GatedRawDpcBackend`, which makes the worker block on a
//! channel until the test releases it. Every interleaving is therefore
//! forced: no assertion depends on host wall time.
//!
//! A regression that joined at a VI edge would deadlock on the held gate, so
//! those advances arm `forbid_blocking_join`, which turns that join into a
//! named panic instead of a hang.

use super::*;

/// RCP cycles charged to the gated graphics task by the deadline tests. Large
/// enough that the retirement floor (`SP_MASTER_CYCLES + 1`) dominates the
/// fixture's workload estimate, so every deadline below is exactly
/// `handoff + SP_MASTER_CYCLES + 1`, and larger than the 40,000-cycle
/// late-worker case.
pub(super) const SP_RSP_CYCLES: u64 = 66_666;

/// [`SP_RSP_CYCLES`] in master cycles: when the gated task's SP completes.
pub(super) const SP_MASTER_CYCLES: u64 = fn64_audio::rsp::rsp_cycles_to_master(SP_RSP_CYCLES);

/// RCP cycles whose master-cycle conversion is exactly `master`, for fixtures
/// that aim an SP completion at a given cycle.
pub(super) fn rsp_cycles_landing_at(master: u64) -> u64 {
    let rsp_cycles = master * 2 / 3;
    assert_eq!(
        fn64_audio::rsp::rsp_cycles_to_master(rsp_cycles),
        master,
        "no RSP cycle count converts to {master} master cycles"
    );
    rsp_cycles
}

/// A `FullBackend` that delegates every method to a real `WgpuBackend` and
/// changes exactly one thing: `execute_raw_dpc_task_batch` blocks on a
/// channel until the test releases it.
///
/// This is how a test manufactures the "renderer worker has not replied yet"
/// state at a chosen guest instant. Nothing else is
/// faked -- the batch really executes on the real worker thread, against the
/// real backend, and produces the real result once released. The wrapper
/// tells no lies: it only delays.
struct GatedRawDpcBackend {
    inner: fn64_render_wgpu::WgpuBackend,
    events: std::sync::mpsc::Sender<DispatchEvent>,
    /// Signalled by the worker once it is inside
    /// `execute_raw_dpc_task_batch`, so the test can be certain the
    /// blocked-worker state is real and not a race it merely hopes for.
    entered: std::sync::mpsc::SyncSender<()>,
    /// Blocks the worker until the test sends. A disconnect (test dropped
    /// the sender) releases it too, so a failing test cannot wedge the
    /// process in `ThreadedRenderBackend::drop`.
    release: std::sync::mpsc::Receiver<()>,
    /// Signalled once the real backend's batch body has returned, so a test
    /// can wait for the work itself without consuming the worker's
    /// completion (which would bypass the join under test).
    finished: std::sync::mpsc::SyncSender<()>,
    /// Physical TMEM bytes `0..PUBLISHED_TMEM_LEN` after each publication,
    /// so a sibling test can compare render output across a threaded join.
    published_tmem: std::sync::Arc<std::sync::Mutex<Vec<Vec<Option<u8>>>>>,
    /// Forward the real backend's concurrent VI presenter. Off by default so
    /// the older tests keep exercising the no-presenter path.
    forward_concurrent_vi: bool,
    outcome: GatedBatchOutcome,
}

/// What the gated worker reports once released.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GatedBatchOutcome {
    /// The production `WgpuBackend` executes the batch.
    Real,
    /// The worker reports a backend failure without executing the batch.
    BackendError,
    /// The worker thread itself panics inside the batch.
    WorkerPanic,
}

/// TMEM prefix recorded by [`GatedRawDpcBackend::publish_raw_dpc`].
pub(super) const PUBLISHED_TMEM_LEN: u16 = 128;

impl fn64_render::RenderBackend for GatedRawDpcBackend {
    fn create(&mut self, cfg: &fn64_render::RenderConfig) -> Result<(), fn64_render::RenderError> {
        self.inner.create(cfg)
    }

    fn observe_non_rdp_write16(
        &mut self,
        write: fn64_render::NonRdpWrite16,
    ) -> fn64_render::NonRdpWrite16Disposition {
        self.inner.observe_non_rdp_write16(write)
    }

    fn deferred_non_rdp_write16_disposition(
        &self,
    ) -> Option<fn64_render::NonRdpWrite16Disposition> {
        self.inner.deferred_non_rdp_write16_disposition()
    }

    fn process_task(
        &mut self,
        rdram: &mut [u8],
        rsp_memory: &mut fn64_runtime::RspMemory,
        task: &fn64_render::OsTask,
        output_addr: u32,
    ) -> Result<fn64_render::FrameStatus, fn64_render::RenderError> {
        self.inner
            .process_task(rdram, rsp_memory, task, output_addr)
    }

    fn last_dp_full_sync(&self) -> fn64_render::DpFullSyncStatus {
        self.inner.last_dp_full_sync()
    }

    fn present(
        &mut self,
        request: fn64_render::PresentRequest<'_>,
    ) -> Result<(), fn64_render::RenderError> {
        self.inner.present(request)
    }

    fn take_presented_source_field(&mut self) -> fn64_render::PresentedSourceFieldAvailability {
        self.inner.take_presented_source_field()
    }

    fn take_presented_post_vi_field(&mut self) -> fn64_render::PresentedPostViFieldAvailability {
        self.inner.take_presented_post_vi_field()
    }

    fn concurrent_vi_presenter(
        &self,
    ) -> Option<std::sync::Arc<dyn fn64_render::ConcurrentViPresenter>> {
        self.forward_concurrent_vi
            .then(|| self.inner.concurrent_vi_presenter())
            .flatten()
    }

    fn resize(&mut self, w: u32, h: u32) {
        self.inner.resize(w, h);
    }

    fn identify_microcode(
        &self,
        imem: &[u8; fn64_runtime::RSP_MEMORY_BANK_SIZE],
    ) -> Option<UcodeId> {
        self.inner.identify_microcode(imem)
    }

    fn identify_microcode_pair(
        &self,
        imem: &[u8; fn64_runtime::RSP_MEMORY_BANK_SIZE],
        data: fn64_render::MicrocodeDataImageIdentity,
    ) -> Option<UcodeId> {
        self.inner.identify_microcode_pair(imem, data)
    }

    fn supported_ucodes(&self) -> &[UcodeId] {
        self.inner.supported_ucodes()
    }
}

impl fn64_render::RawDpcBackend for GatedRawDpcBackend {
    fn raw_dpc_progression(&self) -> fn64_render::RawDpcProgression {
        self.inner.raw_dpc_progression()
    }

    fn raw_dpc_ir_capability(&self) -> fn64_render::RawDpcIrCapability {
        self.inner.raw_dpc_ir_capability()
    }

    fn raw_dpc_task_batch_capability(&self) -> fn64_render::RawDpcTaskBatchCapability {
        self.inner.raw_dpc_task_batch_capability()
    }

    fn prepare_raw_dpc_prefix(
        &mut self,
        prefix: fn64_render::OwnedRawDpcCapture,
        storage: &[u8],
        on_raster_start: Option<Box<dyn FnOnce() + Send>>,
    ) -> Option<Box<dyn FnOnce() + Send>> {
        let gate = early_rdp::PREFIX_GATE.take()?;
        let job = self
            .inner
            .prepare_raw_dpc_prefix(prefix, storage, on_raster_start)?;
        Some(Box::new(move || gate.run(job)))
    }

    fn discard_raw_dpc_prefix(&mut self) {
        self.inner.discard_raw_dpc_prefix();
    }

    fn plan_raw_dpc(
        &mut self,
        request: fn64_render::RawDpcPlanRequest,
    ) -> Result<fn64_render::PlannedRawDpcSubmission, fn64_render::RenderError> {
        let _ = self.events.send(DispatchEvent::Plan(
            request.capture().transaction_sequence(),
            request.capture().submission().clone(),
        ));
        self.inner.plan_raw_dpc(request)
    }

    fn plan_raw_dpc_task_batch(
        &mut self,
        requests: Vec<fn64_render::RawDpcPlanRequest>,
    ) -> Result<Vec<fn64_render::PlannedRawDpcSubmission>, fn64_render::RenderError> {
        self.inner.plan_raw_dpc_task_batch(requests)
    }

    fn execute_raw_dpc(
        &mut self,
        bound: fn64_render::BoundSubmittedRawDpc,
    ) -> Result<fn64_render::BackendPreparedRawDpc, fn64_render::RenderError> {
        let _ = self.events.send(DispatchEvent::Execute(bound.submission()));
        self.inner.execute_raw_dpc(bound)
    }

    /// The one delayed method. Blocking here puts the real `fn64-rdp` worker
    /// into the state the retirement deadline must be immune to: guest time
    /// advances while the worker still owns the backend and has sent nothing
    /// on its completion channel.
    ///
    /// Everything else on this impl is verbatim delegation, so the batch
    /// really is planned, executed, and published by the production
    /// `WgpuBackend`; the wrapper only chooses *when* the execution starts.
    fn execute_raw_dpc_task_batch(
        &mut self,
        bounds: Vec<fn64_render::BoundSubmittedRawDpc>,
    ) -> Result<Vec<fn64_render::BackendPreparedRawDpc>, fn64_render::RenderError> {
        // Tell the test the worker is genuinely inside the batch. Ignore a
        // send error: it only means the test already gave up and dropped the
        // receiver, in which case falling through to the release wait (which
        // will also be disconnected) unwedges the worker.
        let _ = self.entered.send(());
        // `Err` means the test dropped its sender; treat that as a release
        // rather than a panic so the worker always terminates.
        let _ = self.release.recv();
        let result = match self.outcome {
            GatedBatchOutcome::Real => self.inner.execute_raw_dpc_task_batch(bounds),
            GatedBatchOutcome::BackendError => Err(fn64_render::RenderError::Backend {
                backend: "gated-test",
                reason: "injected raw-DPC batch failure".to_owned(),
            }),
            GatedBatchOutcome::WorkerPanic => panic!("injected fn64-rdp worker panic"),
        };
        let _ = self.finished.send(());
        result
    }

    fn take_raw_dpc_task_batch_execution_mechanism(
        &mut self,
    ) -> Option<fn64_render::RawDpcTaskBatchExecutionMechanism> {
        self.inner.take_raw_dpc_task_batch_execution_mechanism()
    }

    fn staged_guest_render_target_writes(
        &mut self,
        submission: fn64_render::ir::SubmissionIdentity,
    ) -> Vec<fn64_render::ir::CompletedWrite> {
        self.inner.staged_guest_render_target_writes(submission)
    }

    fn committed_guest_render_target_bytes(
        &mut self,
        submission: fn64_render::ir::SubmissionIdentity,
    ) -> Vec<std::sync::Arc<[u8]>> {
        self.inner.committed_guest_render_target_bytes(submission)
    }

    fn materialize_pending_deferred_guest_writes(
        &mut self,
        submission: fn64_render::ir::SubmissionIdentity,
    ) -> Option<Vec<std::sync::Arc<[u8]>>> {
        self.inner
            .materialize_pending_deferred_guest_writes(submission)
    }

    fn sync_gpu_resident_rdram_range(
        &mut self,
        range: fn64_render::ir::PhysicalRange,
        rdram: &mut [u8],
    ) -> Result<fn64_render::GpuRangeSyncOutcome, fn64_render::RenderError> {
        self.inner.sync_gpu_resident_rdram_range(range, rdram)
    }

    fn invalidate_gpu_resident_rdram_range(
        &mut self,
        range: fn64_render::ir::PhysicalRange,
    ) -> usize {
        self.inner.invalidate_gpu_resident_rdram_range(range)
    }

    fn take_raw_dpc_visual_target_snapshot(
        &mut self,
        submission: fn64_render::ir::SubmissionIdentity,
    ) -> Result<
        fn64_render::RawDpcVisualTargetSnapshotV1,
        fn64_render::RawDpcVisualTargetSnapshotRefusal,
    > {
        self.inner.take_raw_dpc_visual_target_snapshot(submission)
    }

    fn publish_raw_dpc(
        &mut self,
        publication: fn64_render::ReadyRawDpcCommitCapsule<'_>,
    ) -> fn64_render::CommittedRawDpcOutcome {
        let outcome = self.inner.publish_raw_dpc(publication);
        let _ = self
            .events
            .send(DispatchEvent::Publish(outcome.submission()));
        self.published_tmem.lock().unwrap().push(self.tmem_prefix());
        outcome
    }
}

impl fn64_render::SettingsSink for GatedRawDpcBackend {}

#[derive(Debug)]
enum DispatchEvent {
    Plan(u64, fn64_render::OwnedRawDpcSubmission),
    Execute(fn64_render::ir::SubmissionIdentity),
    Publish(fn64_render::ir::SubmissionIdentity),
    FinalTmem(Vec<Option<u8>>),
}

impl GatedRawDpcBackend {
    fn tmem_prefix(&self) -> Vec<Option<u8>> {
        let physical = self.inner.physical_tmem();
        (0..PUBLISHED_TMEM_LEN)
            .map(|address| physical.valid_byte(address))
            .collect()
    }
}

impl Drop for GatedRawDpcBackend {
    fn drop(&mut self) {
        // The wrapper is the last point with access to live TMEM after guest writes.
        let _ = self
            .events
            .send(DispatchEvent::FinalTmem(self.tmem_prefix()));
    }
}

impl GateHandles {
    pub(super) fn assert_final_tmem(&self, expected: &[Option<u8>]) {
        let rest: Vec<_> = self.events.try_iter().collect();
        assert!(
            matches!(rest.as_slice(), [DispatchEvent::FinalTmem(bytes)] if bytes == expected),
            "{rest:?}"
        );
    }

    pub(super) fn assert_immediate_xbus(&self, members: [(u32, &[u32]); 2]) {
        use DispatchEvent::*;
        let events: Vec<_> = self.events.try_iter().collect();
        let [Plan(a, first), Execute(x), Publish(px), Plan(b, second), Execute(y), Publish(py)] =
            events.as_slice()
        else {
            panic!("expected two immediate plan/execute/publish sequences, got {events:?}");
        };
        assert!(a < b);
        assert_ne!(x, y);
        assert_eq!((x, y), (px, py));
        for (actual, (start, words)) in [first, second].into_iter().zip(members) {
            let bytes = words_to_be_bytes(words);
            assert_eq!(
                *actual,
                fn64_render::OwnedRawDpcSubmission::from_xbus_payload(
                    start,
                    start + bytes.len() as u32,
                    bytes,
                )
                .unwrap()
            );
        }
        assert_eq!(
            self.entered.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        );
        assert!(!crate::task_dispatch::async_lle_render_pending());
        with_host(|host| {
            assert!(host.device_fabric.pending_dpc_submission().is_none());
            assert!(host
                .device_fabric
                .pending_dpc_retirements()
                .next()
                .is_none());
            assert!(host.device_fabric.next_deadline().is_none());
        });
        assert!(!dp_pending());
    }
}

/// Handles the test keeps on a registered [`GatedRawDpcBackend`].
pub(super) struct GateHandles {
    events: std::sync::mpsc::Receiver<DispatchEvent>,
    pub(super) entered: std::sync::mpsc::Receiver<()>,
    pub(super) release: std::sync::mpsc::SyncSender<()>,
    pub(super) finished: std::sync::mpsc::Receiver<()>,
    pub(super) published_tmem: std::sync::Arc<std::sync::Mutex<Vec<Vec<Option<u8>>>>>,
}

/// Register a real `WgpuBackend`, wrapped so its raw-DPC execution can be
/// gated, on the **threaded** worker -- the only registration that defers a
/// batch past its RSP task (the `Local` backend completes synchronously and
/// schedules no retirement).
pub(super) fn register_gated_threaded_backend(rdram_len: usize) -> GateHandles {
    register_gated_threaded_backend_with(
        rdram_len,
        GatedDelivery::Source,
        false,
        GatedBatchOutcome::Real,
    )
}

/// Which presented stage a gated registration selects.
#[derive(Clone, Copy, Debug)]
enum GatedDelivery {
    Source,
    PostVi,
}

fn register_gated_threaded_backend_with(
    rdram_len: usize,
    delivery: GatedDelivery,
    forward_concurrent_vi: bool,
    outcome: GatedBatchOutcome,
) -> GateHandles {
    let (mut inner, session) =
        fn64_render_wgpu::WgpuBackend::try_new().expect("WgpuBackend::try_new is infallible here");
    let _ = inner.create(&fn64_render::RenderConfig {
        width: FILL_TARGET_WIDTH,
        height: FILL_TARGET_HEIGHT,
        tv_type: fn64_runtime::TvType::default(),
    });
    // Opt in to source-field retention, so a successful retrace hands back
    // the actual RGBA bytes rather than `Unsupported`. Without this the
    // generation would still be minted (it is minted before the
    // Ready/Unsupported branch) but there would be no pixels to digest, and
    // "the previous field is re-presented" would be an assertion about a
    // counter instead of about an image.
    match delivery {
        GatedDelivery::Source => inner.enable_presented_source_field_delivery(),
        GatedDelivery::PostVi => inner
            .enable_presented_post_vi_field_delivery()
            .expect("WgpuBackend provides post-VI delivery"),
    }
    let (backend, gate) = gated_backend(inner, forward_concurrent_vi, outcome);
    set_threaded_render_backend(backend, rdram_len);
    set_raw_dpc_session(session);
    gate
}

pub(super) fn register_observed_local_backend(rdram_len: usize) -> GateHandles {
    let (inner, session) = fn64_render_wgpu::WgpuBackend::try_new().unwrap();
    let (backend, gate) = gated_backend(inner, false, GatedBatchOutcome::Real);
    // An unexpected synchronous batch must fail the trace check without blocking.
    gate.release.send(()).unwrap();
    set_render_backend(backend, rdram_len);
    set_raw_dpc_session(session);
    gate
}

fn gated_backend(
    inner: fn64_render_wgpu::WgpuBackend,
    forward_concurrent_vi: bool,
    outcome: GatedBatchOutcome,
) -> (Box<GatedRawDpcBackend>, GateHandles) {
    let (events_tx, events) = std::sync::mpsc::channel();
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let (finished_tx, finished_rx) = std::sync::mpsc::sync_channel(1);
    let published_tmem = std::sync::Arc::default();
    (
        Box::new(GatedRawDpcBackend {
            inner,
            events: events_tx,
            entered: entered_tx,
            release: release_rx,
            finished: finished_tx,
            published_tmem: std::sync::Arc::clone(&published_tmem),
            forward_concurrent_vi,
            outcome,
        }),
        GateHandles {
            events,
            entered: entered_rx,
            release: release_tx,
            finished: finished_rx,
            published_tmem,
        },
    )
}

/// A backend that plans with `inner` but fails every task batch it executes.
/// Dropping the handles opens the gate, so nothing blocks.
pub(super) fn failing_batch_backend(
    inner: fn64_render_wgpu::WgpuBackend,
) -> Box<dyn fn64_render::FullBackend> {
    gated_backend(inner, false, GatedBatchOutcome::BackendError).0
}

/// Undo everything these tests register.
fn teardown_gated() {
    teardown();
}

/// A gated graphics task after its handoff: SP completion and DP retirement
/// are both scheduled on the device clock.
#[derive(Clone, Copy, Debug)]
pub(super) struct ParkedBatch {
    pub(super) handoff_at: u64,
    pub(super) sp_done_at: u64,
    pub(super) deadline: u64,
}

/// Device-clock now. `load_rom` resets the device clock but not the
/// executor's, so tests address time on this clock only.
pub(super) fn device_now() -> u64 {
    with_host(|host| host.device_fabric.snapshot().now.get())
}

pub(super) fn dp_pending() -> bool {
    with_host(|host| {
        host.device_fabric
            .interrupt_pending(fn64_runtime::InterruptSource::Dp)
    })
}

/// Run the RSP program already in IMEM through `dispatch_lle_task` exactly as
/// `osSpTaskStartGo_recomp`'s threaded graphics arm does: dispatch, schedule
/// the SP completion, hand the batch to the fabric, park it.
///
/// Returns once the worker has confirmed it is inside
/// `execute_raw_dpc_task_batch`, so the caller is not racing the handoff.
pub(super) fn dispatch_and_park_gated_task(
    rdram: &mut [u8],
    gate: &GateHandles,
    sp_rsp_cycles: u64,
) -> ParkedBatch {
    let task_addr = RdramAddr::from_offset(0);
    install_running_task_lineage(task_addr, RspTaskAdmissionGeneration::first());
    let mut result = unsafe {
        dispatch_lle_task(
            rdram.as_mut_ptr(),
            Some(task_addr),
            false,
            None,
            None,
            None,
            None,
        )
    };
    let pending = result
        .pending_raw_dpc_task_batch
        .take()
        .expect("the threaded backend must return an owned pending batch");
    assert!(
        !crate::task_dispatch::async_lle_render_pending(),
        "no earlier continuation may be outstanding"
    );
    let handoff_at = device_now();
    crate::pi::start_live_rcp_task_with_latency(
        fn64_runtime::RcpTaskCompletionPlan::SpOnly,
        sp_rsp_cycles,
    )
    .expect("the gated graphics task's SP completion must schedule");
    crate::task_dispatch::schedule_raw_dpc_task_batch(pending, sp_rsp_cycles);
    crate::task_dispatch::retire_rsp_task_lineage_after_synchronous_result(
        task_addr,
        "gated graphics task",
    );
    gate.entered
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("the gated raw-DPC worker must enter its batch");
    assert!(crate::task_dispatch::async_lle_render_pending());
    let deadline = crate::task_dispatch::async_retirement_deadline()
        .expect("a parked batch carries its retirement deadline")
        .get();
    ParkedBatch {
        handoff_at,
        sp_done_at: handoff_at + fn64_audio::rsp::rsp_cycles_to_master(sp_rsp_cycles),
        deadline,
    }
}

/// Stage the proven two-member XBUS batch and park it on a gated worker.
///
/// This is the real RSP-driven producer: an IMEM program writes
/// DPC_START/DPC_END twice through COP0, the same shape
/// `threaded_rsp_batch_joins_its_full_sync_receipt_to_the_real_dp_notification`
/// uses, so the two runs coalesce into one transactional task batch. Member 0
/// at DMEM `0x100` is a TMEM load; member 1 at `0x200` is a TMEM load plus
/// FullSync. Both carry a TMEM load, so the batch stages a physical TMEM
/// successor.
pub(super) fn start_gated_batch(
    rdram: &mut [u8],
    gate: &GateHandles,
    sp_rsp_cycles: u64,
) -> ParkedBatch {
    const DPC_START: u32 = 0x100;
    const DPC_START_2: u32 = 0x200;
    let first_bytes = words_to_be_bytes(&one_load_block_words());
    let second_bytes = words_to_be_bytes(&one_load_block_then_full_sync_words());
    let dpc_end = DPC_START + first_bytes.len() as u32;
    let dpc_end_2 = DPC_START_2 + second_bytes.len() as u32;

    with_host(|host| {
        let memory = host.device_fabric.rsp_memory_mut();
        for (offset, bytes) in [(DPC_START, &first_bytes), (DPC_START_2, &second_bytes)] {
            memory
                .write_bytes(
                    fn64_runtime::RspMemAddr::from_parts(
                        fn64_runtime::RspMemoryBank::Dmem,
                        u16::try_from(offset).unwrap(),
                    ),
                    bytes,
                )
                .expect("DMEM command write must succeed");
        }
        let program = [
            addiu_zero(2, DPC_START),
            mtc0(2, 8),
            addiu_zero(3, 0b10),
            mtc0(3, 11),
            addiu_zero(4, dpc_end),
            mtc0(4, 9),
            addiu_zero(2, DPC_START_2),
            mtc0(2, 8),
            addiu_zero(4, dpc_end_2),
            mtc0(4, 9),
            0x0000_000d,
        ];
        write_imem_program(memory, &program);
    });
    dispatch_and_park_gated_task(rdram, gate, sp_rsp_cycles)
}

pub(super) fn write_imem_program(memory: &mut fn64_runtime::RspMemory, program: &[u32]) {
    let bytes: Vec<u8> = program.iter().copied().flat_map(u32::to_be_bytes).collect();
    memory
        .write_bytes(
            fn64_runtime::RspMemAddr::from_parts(fn64_runtime::RspMemoryBank::Imem, 0),
            &bytes,
        )
        .expect("IMEM program write must succeed");
}

/// Turn any blocking render join until [`ForbiddenJoin::disarm`] into a
/// named panic. With the gate held such a join would wait forever; the
/// assertion it replaces is "this advance did not join".
#[must_use]
pub(super) struct ForbiddenJoin(&'static str);

impl ForbiddenJoin {
    pub(super) fn disarm(self) {
        assert!(
            crate::task_dispatch::clear_before_blocking_render_join_hook(),
            "{}: the forbidden-join hook was consumed",
            self.0
        );
    }
}

pub(super) fn forbid_blocking_join(context: &'static str) -> ForbiddenJoin {
    crate::task_dispatch::set_before_blocking_render_join_hook(move || {
        panic!(
            "{context}: the emulation thread began a blocking render join before the retirement \
             deadline"
        );
    });
    ForbiddenJoin(context)
}

/// Present one real field, and return the guest bytes behind it.
///
/// This establishes the "previous field" that a retrace before the deadline
/// must re-present. It runs the full production retrace path, so the
/// delivery it mints is a genuine `PresentedSourceFieldDelivery::Ready`.
fn present_previous_field(
    rdram: &mut [u8],
) -> (crate::vi::PresentedSourceFieldGeneration, Vec<u8>, Vec<u8>) {
    let contents = poison_fill_target(rdram);
    let presentation = ntsc_replicate_presentation(
        FILL_TARGET_ADDR,
        FILL_TARGET_WIDTH,
        FILL_TARGET_WIDTH,
        FILL_TARGET_HEIGHT,
    );
    crate::task_dispatch::present_render_backend(
        presentation,
        fn64_runtime::EmulatedInstant::new(presentation.noise_seed),
    );
    let delivered = crate::take_presented_source_field()
        .expect("the baseline retrace must mint a field to be re-presented later");
    let crate::vi::PresentedSourceFieldDelivery::Ready { field, .. } = &delivered else {
        panic!("the baseline retrace must deliver a ready field")
    };
    let rgba = field.rgba8().to_vec();
    assert!(
        !rgba.is_empty(),
        "a ready source field must carry the retrace's actual pixels"
    );
    (delivered.generation(), contents, rgba)
}

/// A VI field shorter than the batch's floor, so the deadline lands strictly
/// between the first and second retrace after handoff.
const VI_INTERVAL: u64 = 60_000;

/// **A real VI edge before the retirement deadline re-presents the previous
/// field without joining, while the worker provably cannot reply.** Then the
/// batch retires exactly at its deadline, on the guest clock. This is the
/// fallback for a backend without a concurrent VI presenter (the gated
/// wrapper withholds the real one here); see
/// `vi_edge_presents_committed_front_buffer_while_worker_is_blocked` for the
/// presenter path.
#[test]
fn a_vi_edge_before_the_retirement_deadline_presents_the_previous_field_without_joining() {
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    let gate = register_gated_threaded_backend(rdram.len());
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
    let (previous_generation, previous_bytes, previous_rgba) = present_previous_field(&mut rdram);

    let armed_at = device_now();
    crate::vi::arm_vi_retrace(VI_INTERVAL);
    let vi_edge = with_host(|host| host.device_fabric.next_deadline())
        .expect("an armed VI schedules its first edge")
        .get();
    assert_eq!(vi_edge, armed_at + VI_INTERVAL);

    let skips_before = crate::audio_priority_vi_join_skips();
    let parked = start_gated_batch(&mut rdram, &gate, SP_RSP_CYCLES);
    assert_eq!(parked.handoff_at, armed_at);
    assert_eq!(
        parked.deadline,
        parked.handoff_at + SP_MASTER_CYCLES + 1,
        "a field cap below the SP floor yields to the floor"
    );
    assert!(vi_edge < parked.deadline && parked.deadline < armed_at + 2 * VI_INTERVAL);

    let forbidden = forbid_blocking_join("VI edge before the deadline");
    crate::record_pump_stages(true);
    let before = crate::phase_timing().vi_present_calls;
    let advance = crate::advance_virtual_time(vi_edge);
    forbidden.disarm();
    crate::record_pump_stages(false);
    assert_eq!(crate::phase_timing().vi_present_calls, before + 1);
    assert_eq!(advance.vi_retrace_ticks(), 1, "the VI edge really fired");
    assert!(
        crate::task_dispatch::async_lle_render_pending(),
        "the batch stays parked across a VI edge before its deadline"
    );
    assert_eq!(crate::audio_priority_vi_join_skips(), skips_before + 1);
    assert!(
        crate::take_presented_source_field().is_none(),
        "the retrace re-presents the host's previous field and mints none"
    );
    assert!(crate::last_render_error().is_none());
    assert_eq!(read_fill_target_logical(&rdram), previous_bytes);
    assert!(!dp_pending());

    gate.release
        .send(())
        .expect("releasing the gated raw-DPC worker");
    wait_for_batch_body(&gate);
    let advance = crate::advance_virtual_time(parked.deadline - 1);
    assert_eq!(advance.vi_retrace_ticks(), 0);
    assert!(crate::task_dispatch::async_lle_render_pending());
    assert!(
        !dp_pending(),
        "a finished worker does not retire before its deadline"
    );
    let advance = crate::advance_virtual_time(parked.deadline);
    assert_eq!(advance.vi_retrace_ticks(), 0);
    assert!(!crate::task_dispatch::async_lle_render_pending());
    assert!(dp_pending(), "DP retires exactly at the workload deadline");

    let (next_generation, _, next_rgba) = present_previous_field(&mut rdram);
    assert!(next_generation > previous_generation);
    assert_eq!(
        next_rgba, previous_rgba,
        "the field around the skipped retrace is byte-identical"
    );
    teardown_gated();
}

/// The front buffer a double-buffered guest swapped VI_ORIGIN to while its
/// next frame renders elsewhere. Far from the fill target and the texture
/// source, and written by the guest CPU, so it is committed RDRAM.
const FRONT_BUFFER_ADDR: u32 = 0x10_0000;

fn write_front_buffer(rdram: &mut [u8]) -> Vec<u8> {
    let pattern: Vec<u8> = (0..FILL_TARGET_BYTES)
        .map(|offset| (offset as u8).wrapping_mul(13).wrapping_add(0x21))
        .collect();
    fn64_runtime::RdramViewMut::from_storage(rdram).write_logical_bytes(
        fn64_runtime::RdramAddr::from_offset(FRONT_BUFFER_ADDR),
        &pattern,
    );
    pattern
}

/// Latch the replicate-AA scanout of `origin` into the device's live VI
/// registers through the guest's own MMIO writes, so the next retrace
/// presents it. The sync/interrupt registers stay untouched: they would
/// reschedule the armed VI edge.
fn program_live_vi(origin: u32) {
    let presentation = ntsc_replicate_presentation(
        origin,
        FILL_TARGET_WIDTH,
        FILL_TARGET_WIDTH,
        FILL_TARGET_HEIGHT,
    );
    let words = presentation
        .scanout
        .registers()
        .expect("replicate presentation carries live registers")
        .words();
    for index in [0usize, 1, 2, 9, 10, 12, 13] {
        let addr = fn64_runtime::MmioAddr::new(0xA440_0000 + 4 * index as u32);
        let effect = with_host(|host| host.device_fabric.write_mmio(addr, words[index]))
            .expect("a VI scanout register write is accepted");
        drop(effect);
    }
}

/// One retrace's delivered pixels and identity, for either stage.
struct Delivered {
    generation: u64,
    origin: u32,
    presentation: fn64_render::ViPresentation,
    rgba: Vec<u8>,
}

fn take_delivered(delivery: GatedDelivery) -> Option<Delivered> {
    match delivery {
        GatedDelivery::Source => {
            assert!(
                crate::take_presented_post_vi_field().is_none_or(|d| matches!(
                    d,
                    crate::vi::PresentedPostViFieldDelivery::Unsupported { .. }
                )),
                "source delivery mints no ready post-VI field"
            );
            let delivered = crate::take_presented_source_field()?;
            let generation = delivered.generation().get();
            let crate::vi::PresentedSourceFieldDelivery::Ready { field, .. } = delivered else {
                panic!("source delivery must be ready")
            };
            Some(Delivered {
                generation,
                origin: field.origin(),
                presentation: field.presentation(),
                rgba: field.rgba8().to_vec(),
            })
        }
        GatedDelivery::PostVi => {
            assert!(
                crate::take_presented_source_field().is_none_or(|d| matches!(
                    d,
                    crate::vi::PresentedSourceFieldDelivery::Unsupported { .. }
                )),
                "post-VI delivery mints no ready source field"
            );
            let delivered = crate::take_presented_post_vi_field()?;
            let generation = delivered.generation().get();
            let crate::vi::PresentedPostViFieldDelivery::Ready { field, .. } = delivered else {
                panic!("post-VI delivery must be ready")
            };
            let presentation = field.presentation();
            Some(Delivered {
                generation,
                origin: presentation
                    .scanout
                    .registers()
                    .expect("live presentation retains registers")
                    .origin(),
                presentation,
                rgba: field.rgba8().to_vec(),
            })
        }
    }
}

fn present_idle(presentation: fn64_render::ViPresentation, delivery: GatedDelivery) -> Delivered {
    assert!(!crate::task_dispatch::async_lle_render_pending());
    crate::task_dispatch::present_render_backend(
        presentation,
        fn64_runtime::EmulatedInstant::new(presentation.noise_seed),
    );
    take_delivered(delivery).expect("an idle retrace delivers a field")
}

/// **A VI edge while a back-buffer batch is blocked on `fn64-rdp` scans out
/// the committed front buffer.** The worker is held inside
/// `execute_raw_dpc_task_batch` for the whole retrace, so the field cannot
/// have come from joining it; the retrace neither waits on nor releases it.
/// After the batch retires, an idle retrace of the same presentation is
/// byte-identical, because both paths run the same committed scanout.
fn vi_edge_presents_committed_front_buffer_while_worker_is_blocked(delivery: GatedDelivery) {
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    let gate =
        register_gated_threaded_backend_with(rdram.len(), delivery, true, GatedBatchOutcome::Real);
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
    poison_fill_target(&mut rdram);
    let previous = present_idle(
        ntsc_replicate_presentation(
            FILL_TARGET_ADDR,
            FILL_TARGET_WIDTH,
            FILL_TARGET_WIDTH,
            FILL_TARGET_HEIGHT,
        ),
        delivery,
    );
    assert_eq!(previous.origin, FILL_TARGET_ADDR);

    let front = write_front_buffer(&mut rdram);
    program_live_vi(FRONT_BUFFER_ADDR);
    let armed_at = device_now();
    crate::vi::arm_vi_retrace(VI_INTERVAL);
    let vi_edge = with_host(|host| host.device_fabric.next_deadline())
        .expect("an armed VI schedules its first edge")
        .get();
    let concurrent_before = crate::concurrent_vi_presentations();
    let parked = start_gated_batch(&mut rdram, &gate, SP_RSP_CYCLES);
    assert_eq!(parked.handoff_at, armed_at);
    assert!(vi_edge < parked.deadline);

    let forbidden = forbid_blocking_join("concurrent VI presentation");
    let advance = crate::advance_virtual_time(vi_edge);
    forbidden.disarm();
    assert_eq!(advance.vi_retrace_ticks(), 1, "the VI edge really fired");
    assert!(crate::task_dispatch::async_lle_render_pending());
    assert!(
        matches!(
            gate.finished.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ),
        "the worker is still blocked before its batch body: the retrace neither joined nor \
         released it"
    );
    // Both counters are process-wide and sibling tests run in parallel, so
    // the thread-local delivery below is the evidence that this retrace
    // presented rather than skipped; the counter is only monotone here.
    assert!(crate::concurrent_vi_presentations() > concurrent_before);
    assert!(crate::last_render_error().is_none());
    let concurrent = take_delivered(delivery)
        .expect("the retrace delivers the committed front buffer instead of skipping");
    assert!(concurrent.generation > previous.generation);
    assert_eq!(concurrent.origin, FRONT_BUFFER_ADDR);
    assert_eq!(concurrent.presentation.noise_seed, vi_edge);
    assert_eq!(
        concurrent.rgba.len(),
        (FILL_TARGET_WIDTH * FILL_TARGET_HEIGHT * 4) as usize
    );
    assert_ne!(concurrent.rgba, previous.rgba);
    if let GatedDelivery::Source = delivery {
        let expected: Vec<u8> = front
            .chunks_exact(2)
            .flat_map(|px| {
                fn64_render::presented_rgba5551_to_rgba8888(u16::from_be_bytes([px[0], px[1]]))
            })
            .collect();
        assert_eq!(concurrent.rgba, expected, "the front buffer's own pixels");
    }

    gate.release
        .send(())
        .expect("releasing the gated raw-DPC worker");
    wait_for_batch_body(&gate);
    let advance = crate::advance_virtual_time(parked.deadline);
    assert_eq!(advance.vi_retrace_ticks(), 0);
    assert!(!crate::task_dispatch::async_lle_render_pending());
    assert!(dp_pending(), "DP retires exactly at the workload deadline");

    let idle = present_idle(concurrent.presentation, delivery);
    assert_eq!(idle.origin, FRONT_BUFFER_ADDR);
    assert_eq!(
        idle.rgba, concurrent.rgba,
        "idle and concurrent retraces of one presentation are byte-identical"
    );
    teardown_gated();
}

#[test]
fn a_vi_edge_during_a_blocked_batch_presents_the_committed_front_buffer_source_field() {
    vi_edge_presents_committed_front_buffer_while_worker_is_blocked(GatedDelivery::Source);
}

#[test]
fn a_vi_edge_during_a_blocked_batch_presents_the_committed_front_buffer_post_vi_field() {
    vi_edge_presents_committed_front_buffer_while_worker_is_blocked(GatedDelivery::PostVi);
}

/// `sw $rt, offset($0)`.
fn sw_zero(rt: u32, offset: u32) -> u32 {
    (0x2b << 26) | (rt << 16) | (offset & 0xffff)
}

/// **An audio LLE task runs to SP completion while the graphics gate is
/// held.** The handoff completed command fetch, so the following RSP task
/// never waits on the worker, and its own SP completion lands on the guest
/// clock before the graphics batch's deadline.
#[test]
fn an_audio_lle_task_runs_to_sp_completion_while_the_graphics_gate_is_held() {
    const SENTINEL_DMEM: u32 = 0x300;
    const SENTINEL: u32 = 0x0a0d;
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    let gate = register_gated_threaded_backend(rdram.len());
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
    // A one-step graphics task, so the workload estimate -- not the SP
    // floor -- sets the deadline and leaves room for the audio task after
    // the graphics SP completion.
    let parked = start_gated_batch(&mut rdram, &gate, 1);
    let estimate = parked.deadline - parked.handoff_at;
    assert!(estimate > 2, "the workload estimate dominates the floor");

    let forbidden = forbid_blocking_join("graphics SP completion");
    crate::advance_virtual_time(parked.sp_done_at);
    assert!(!with_host(|host| host.device_fabric.snapshot().sp_busy));
    assert!(crate::task_dispatch::async_lle_render_pending());

    let status = with_host(|host| host.device_fabric.snapshot().dpc_status);
    assert!(
        !rspboot_waits_for_live_dmem_dpc(status),
        "the next RSP boot must not wait on an async-owned fetch: {status:#x}"
    );
    with_host(|host| {
        let program = [
            addiu_zero(5, SENTINEL),
            sw_zero(5, SENTINEL_DMEM),
            0x0000_000d,
        ];
        write_imem_program(host.device_fabric.rsp_memory_mut(), &program);
    });
    crate::pi::set_live_sp_pc(0);
    let result =
        unsafe { dispatch_lle_task(rdram.as_mut_ptr(), None, false, None, None, None, None) };
    assert!(result.pending_raw_dpc_task_batch.is_none());
    crate::pi::start_live_rcp_task_with_latency(
        fn64_runtime::RcpTaskCompletionPlan::SpOnly,
        result.rsp_cycles,
    )
    .expect("the audio task's SP completion must schedule behind the graphics batch");
    let audio_done = device_now() + fn64_audio::rsp::rsp_cycles_to_master(result.rsp_cycles);
    assert!(audio_done < parked.deadline);
    crate::advance_virtual_time(audio_done);
    forbidden.disarm();
    assert!(
        !with_host(|host| host.device_fabric.snapshot().sp_busy),
        "the audio task reached SP completion"
    );
    assert!(crate::task_dispatch::async_lle_render_pending());
    assert!(!dp_pending());
    let sentinel = with_host(|host| {
        let word = host
            .device_fabric
            .rsp_memory_mut()
            .read_bytes(
                fn64_runtime::RspMemAddr::from_parts(
                    fn64_runtime::RspMemoryBank::Dmem,
                    u16::try_from(SENTINEL_DMEM).unwrap(),
                ),
                4,
            )
            .unwrap();
        u32::from_be_bytes(word.try_into().unwrap())
    });
    assert_eq!(sentinel, SENTINEL, "the audio task's program really ran");
    let status = with_host(|host| host.device_fabric.snapshot().dpc_status);
    assert_eq!(status & fn64_runtime::DPC_STATUS_DMA_BUSY, 0, "{status:#x}");
    assert_ne!(status & fn64_runtime::DPC_STATUS_CMD_BUSY, 0, "{status:#x}");

    gate.release
        .send(())
        .expect("releasing the gated raw-DPC worker");
    crate::advance_virtual_time(parked.deadline);
    assert!(!crate::task_dispatch::async_lle_render_pending());
    assert!(dp_pending());
    teardown_gated();
}

/// A single-run DRAM FIFO graphics task (the F3DEX / World Tour shape where
/// `coalesced_dp_runs.len() == 1`) must route asynchronously onto the threaded
/// `fn64-rdp` worker rather than executing synchronously on the emulation
/// thread. Regression guard for the former `coalesced_dp_runs.len() > 1` gate.
#[test]
fn single_run_rdram_fifo_task_routes_through_threaded_render_worker() {
    const DRAM_DPC_START: u32 = 0x0010_0000;
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    let cmd_bytes = words_to_be_bytes(&one_load_block_then_full_sync_words());
    fn64_runtime::RdramViewMut::from_storage(&mut rdram).write_logical_bytes(
        fn64_runtime::RdramAddr::from_offset(DRAM_DPC_START),
        &cmd_bytes,
    );
    let dram_dpc_end = DRAM_DPC_START + cmd_bytes.len() as u32;
    let gate = register_gated_threaded_backend(rdram.len());
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
        let memory = host.device_fabric.rsp_memory_mut();
        // Program writes DPC_STATUS = clear XBUS (bit 0), then one DRAM
        // DPC_START/DPC_END pair, then BREAK.
        let lui = |rt: u32, imm: u32| (0x0f << 26) | (rt << 16) | (imm & 0xffff);
        let ori = |rt: u32, rs: u32, imm: u32| (0x0d << 26) | (rs << 21) | (rt << 16) | (imm & 0xffff);
        let program = [
            addiu_zero(3, 0b01), // CLR_XBUS_DMEM_DMA
            mtc0(3, 11),
            lui(2, DRAM_DPC_START >> 16),
            ori(2, 2, DRAM_DPC_START & 0xffff),
            mtc0(2, 8),
            lui(4, dram_dpc_end >> 16),
            ori(4, 4, dram_dpc_end & 0xffff),
            mtc0(4, 9),
            0x0000_000d,
        ];
        write_imem_program(memory, &program);
    });

    let parked = dispatch_and_park_gated_task(&mut rdram, &gate, SP_RSP_CYCLES);
    assert!(
        crate::task_dispatch::async_lle_render_pending(),
        "a single-run DRAM FIFO graphics task must park on fn64-rdp"
    );

    gate.release
        .send(())
        .expect("releasing the gated raw-DPC worker");
    wait_for_batch_body(&gate);
    crate::advance_virtual_time(parked.deadline);
    assert!(!crate::task_dispatch::async_lle_render_pending());
    assert!(dp_pending(), "single-run DRAM FIFO batch retires DP at deadline");
    teardown_gated();
}

/// Exact interleaving forced: a raw-DPC batch is parked mid-execution on
/// `fn64-rdp` when `teardown_and_reset_session` enters its blocking shutdown
/// join. Releasing the worker only from `set_before_blocking_render_join_hook`
/// proves teardown waits for `fn64-rdp` to finish and exit cleanly without
/// publishing abandoned TMEM/DP state, and leaves the thread ready for a fresh
/// session immediately afterward.
#[test]
fn teardown_and_reset_session_joins_inflight_rdp_worker_without_publishing() {
    const DRAM_DPC_START: u32 = 0x0010_0000;
    let _ = crate::teardown_and_reset_session();
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    let cmd_bytes = words_to_be_bytes(&one_load_block_then_full_sync_words());
    fn64_runtime::RdramViewMut::from_storage(&mut rdram).write_logical_bytes(
        fn64_runtime::RdramAddr::from_offset(DRAM_DPC_START),
        &cmd_bytes,
    );
    let dram_dpc_end = DRAM_DPC_START + cmd_bytes.len() as u32;
    let gate = register_gated_threaded_backend(rdram.len());
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
        let memory = host.device_fabric.rsp_memory_mut();
        let lui = |rt: u32, imm: u32| (0x0f << 26) | (rt << 16) | (imm & 0xffff);
        let ori = |rt: u32, rs: u32, imm: u32| (0x0d << 26) | (rs << 21) | (rt << 16) | (imm & 0xffff);
        let program = [
            addiu_zero(3, 0b01), // CLR_XBUS_DMEM_DMA
            mtc0(3, 11),
            lui(2, DRAM_DPC_START >> 16),
            ori(2, 2, DRAM_DPC_START & 0xffff),
            mtc0(2, 8),
            lui(4, dram_dpc_end >> 16),
            ori(4, 4, dram_dpc_end & 0xffff),
            mtc0(4, 9),
            0x0000_000d,
        ];
        write_imem_program(memory, &program);
    });

    let _parked = dispatch_and_park_gated_task(&mut rdram, &gate, SP_RSP_CYCLES);
    assert!(crate::task_dispatch::async_lle_render_pending());

    let release = gate.release;
    crate::task_dispatch::set_before_blocking_render_join_hook(move || {
        release
            .send(())
            .expect("release in-flight fn64-rdp worker from teardown join hook");
    });

    let summary = crate::teardown_and_reset_session();
    assert_eq!(
        summary,
        fn64_runtime::SessionTeardownSummary {
            threads: 0,
            reclaimed_coroutines: 0,
        }
    );
    assert!(
        gate.finished.try_recv().is_ok(),
        "in-flight fn64-rdp batch must have completed before teardown returned"
    );
    assert!(
        !crate::task_dispatch::async_lle_render_pending(),
        "abandoned LLE continuation must be cleared"
    );
    assert!(
        !dp_pending(),
        "teardown must cancel, never publish, the abandoned DP retirement"
    );
    assert_eq!(
        gate.published_tmem.lock().unwrap().len(),
        0,
        "teardown must not publish abandoned worker TMEM output"
    );
    assert!(!crate::host_evidence_snapshot().rom_installed);
}

/// A backend failure reported by the threaded worker reaches the emulation
/// thread as a panic at the retirement-deadline join. The handed-off batch's
/// `LiveDpcTransaction` drops during that unwind while its retirement ticket
/// is still outstanding, so its rollback is refused; the drop must not panic
/// a second time (a panic inside a destructor during unwinding aborts the
/// process), and session teardown must still reclaim the abandoned state.
#[test]
fn a_backend_error_at_the_retirement_join_unwinds_without_aborting() {
    let _ = crate::teardown_and_reset_session();
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    let gate = register_gated_threaded_backend_with(
        rdram.len(),
        GatedDelivery::Source,
        false,
        GatedBatchOutcome::BackendError,
    );
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
    let parked = start_gated_batch(&mut rdram, &gate, SP_RSP_CYCLES);
    assert!(with_host(|host| host.device_fabric.outstanding_dpc_retirement()).is_some());
    gate.release.send(()).unwrap();
    wait_for_batch_body(&gate);

    let joined = std::panic::catch_unwind(|| crate::advance_virtual_time(parked.deadline));
    let payload = joined.expect_err("an injected backend failure must surface as a panic");
    let message = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied())
        .unwrap_or_default();
    assert!(
        message.contains("injected raw-DPC batch failure"),
        "the surfaced panic is the backend failure, not a destructor fault: {message:?}"
    );
    assert_eq!(
        crate::task_dispatch::unwind_refused_dpc_cancellations(),
        1,
        "the refused rollback during unwind is recorded, not silently dropped"
    );
    assert!(!crate::task_dispatch::async_lle_render_pending());
    assert_eq!(gate.published_tmem.lock().unwrap().len(), 0);

    drop(gate);
    let _ = crate::teardown_and_reset_session();
    assert_eq!(crate::task_dispatch::unwind_refused_dpc_cancellations(), 0);
    assert!(!crate::host_evidence_snapshot().rom_installed);
}

/// The `fn64-rdp` worker panics while its batch is in flight, and the
/// emulation thread is already unwinding from an unrelated panic when the
/// registered backends are dropped (the shell's teardown guard path). The
/// shutdown join must not re-raise the worker's panic inside that unwind:
/// a second panic there aborts the process.
#[test]
fn dropping_backends_during_an_unwind_tolerates_a_panicked_in_flight_worker() {
    struct DropBackendsOnUnwind;
    impl Drop for DropBackendsOnUnwind {
        fn drop(&mut self) {
            crate::task_dispatch::drop_backends();
        }
    }

    let _ = crate::teardown_and_reset_session();
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    let gate = register_gated_threaded_backend_with(
        rdram.len(),
        GatedDelivery::Source,
        false,
        GatedBatchOutcome::WorkerPanic,
    );
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
    let _parked = start_gated_batch(&mut rdram, &gate, SP_RSP_CYCLES);
    assert!(crate::task_dispatch::async_lle_render_pending());
    gate.release.send(()).unwrap();

    let unwound = std::panic::catch_unwind(|| {
        let _guard = DropBackendsOnUnwind;
        panic!("unrelated emulation-thread panic");
    });
    let payload = unwound.expect_err("the outer panic must propagate");
    assert_eq!(
        payload.downcast_ref::<&str>().copied(),
        Some("unrelated emulation-thread panic"),
        "the panic in flight survives; the worker's panic is not re-raised over it"
    );

    drop(gate);
    let _ = crate::teardown_and_reset_session();
    assert!(!crate::task_dispatch::async_lle_render_pending());
}

/// Block until the gated backend reports that its batch body has returned.
///
/// This is the wrapper's own `finished` signal, fired after the real
/// `WgpuBackend::execute_raw_dpc_task_batch` returns and therefore just
/// before the worker loop sends on its completion channel. Waiting on it
/// deliberately does **not** consume the completion, so the join under test
/// still receives it.
pub(super) fn wait_for_batch_body(gate: &GateHandles) {
    gate.finished
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("the released raw-DPC worker never finished its batch body");
}

#[test]
fn lle_poll_raw_graphics_joins_the_prior_owner_before_committing_dpc_registers() {
    join_prior_owner(false);
}

#[test]
fn perf_join_inside_an_rsp_segment_is_charged_once() {
    join_prior_owner(true);
}

fn check_join_charge(rdram: &mut [u8], suspended: bool) {
    crate::record_pump_stages(true);
    crate::task_dispatch::INSIDE_RUN_ONE_STEP.set(true);
    crate::task_dispatch::set_before_blocking_render_join_hook(|| {
        std::thread::sleep(std::time::Duration::from_millis(30));
    });
    let before = crate::pump_totals();
    let start = std::time::Instant::now();
    unsafe { dispatch_raw_rsp_start(rdram.as_mut_ptr(), 0) };
    let wall = start.elapsed().as_nanos() as u64;
    let after = crate::pump_totals();
    crate::task_dispatch::INSIDE_RUN_ONE_STEP.set(false);
    crate::record_pump_stages(false);
    let joined = after.join_ns - before.join_ns;
    let exit = |s: crate::SegmentExits| if suspended { s.suspended } else { s.terminal };
    let first = exit(before.rsp.non_audio);
    let last = exit(after.rsp.non_audio);
    assert_eq!(last.segments, first.segments + 1);
    let segment = last.wall_ns - first.wall_ns;
    assert!(joined >= 30_000_000);
    assert_eq!(after.nested_ns - before.nested_ns, segment + joined);
    assert!(segment + joined <= wall);
}

fn join_prior_owner(measure: bool) {
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    let gate = register_gated_threaded_backend(rdram.len());
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
    let first = start_gated_batch(&mut rdram, &gate, 1);
    crate::advance_virtual_time(first.sp_done_at);
    gate.release.send(()).unwrap();
    wait_for_batch_body(&gate);
    assert!(async_lle_render_pending());

    // The first worker has returned but its register transaction is live.
    // Kick an independent raw producer with a different DPC_END before the
    // first retirement deadline. Reuse only the non-FullSync first member.
    let bytes = words_to_be_bytes(&one_load_block_words());
    let end = 0x300 + bytes.len() as u32;
    with_host(|host| {
        let memory = host.device_fabric.rsp_memory_mut();
        memory
            .write_bytes(
                fn64_runtime::RspMemAddr::from_parts(fn64_runtime::RspMemoryBank::Dmem, 0x300),
                &bytes,
            )
            .unwrap();
        write_imem_program(
            memory,
            &[
                addiu_zero(2, 0x300),
                mtc0(2, 8),
                addiu_zero(3, 0b10),
                mtc0(3, 11),
                addiu_zero(4, end),
                mtc0(4, 9),
                0x0000_000d,
            ],
        );
    });
    crate::pi::set_live_sp_pc(0);
    if measure {
        check_join_charge(&mut rdram, false);
    } else {
        unsafe { dispatch_raw_rsp_start(rdram.as_mut_ptr(), 0) };
    }
    gate.entered
        .recv_timeout(std::time::Duration::from_secs(30))
        .unwrap();
    gate.release.send(()).unwrap();
    wait_for_batch_body(&gate);
    let deadline = async_retirement_deadline().unwrap().get();
    crate::advance_virtual_time(deadline);
    assert!(!async_lle_render_pending());
    teardown_gated();
}

#[test]
fn lle_poll_resuming_at_a_device_boundary_schedules_retirement_from_that_boundary() {
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    let gate = register_gated_threaded_backend(rdram.len());
    let bytes = words_to_be_bytes(&one_load_block_then_full_sync_words());
    let end = 0x300 + bytes.len() as u32;
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
        let memory = host.device_fabric.rsp_memory_mut();
        memory
            .write_bytes(
                fn64_runtime::RspMemAddr::from_parts(fn64_runtime::RspMemoryBank::Dmem, 0x300),
                &bytes,
            )
            .unwrap();
        // Poll an eight-byte DMA until the CPU writes its first word, then
        // kick one XBUS batch ending in FullSync.
        write_imem_program(
            memory,
            &[
                addiu_zero(3, 0x100),
                mtc0(0, 0),
                mtc0(3, 1),
                mtc0(0, 2),
                0x8c02_0000,
                0x1040_fffb,
                0,
                addiu_zero(2, 0x300),
                mtc0(2, 8),
                addiu_zero(3, 0b10),
                mtc0(3, 11),
                addiu_zero(4, end),
                mtc0(4, 9),
                0x0000_000d,
            ],
        );
    });
    crate::pi::set_live_sp_pc(0);
    unsafe { dispatch_raw_rsp_start(rdram.as_mut_ptr(), 0) };
    assert!(lle_poll_pending());
    rdram[0x100..0x104].copy_from_slice(&1u32.to_ne_bytes());

    // The first device event is later than both the poll slice and the
    // entire batch latency. No retirement existed when the host chose it.
    crate::vi::arm_vi_retrace(1_000_000);
    let edge = with_host(|host| host.device_fabric.next_deadline().unwrap().get());
    let forbidden = forbid_blocking_join("handoff at the VI edge");
    assert_eq!(crate::advance_virtual_time(edge).vi_retrace_ticks(), 1);
    assert!(!lle_poll_pending());
    gate.entered
        .recv_timeout(std::time::Duration::from_secs(30))
        .unwrap();
    let sp_done = with_host(|host| host.device_fabric.next_deadline().unwrap().get());
    let retirement = async_retirement_deadline().unwrap().get();
    assert!(edge < sp_done && sp_done < retirement);
    crate::advance_virtual_time(retirement - 1);
    assert!(!dp_pending());
    forbidden.disarm();
    gate.release.send(()).unwrap();
    crate::advance_virtual_time(retirement);
    assert!(dp_pending());
    assert!(!async_lle_render_pending());
    teardown_gated();
}

#[cfg(feature = "field-costs")]
#[test]
fn field_costs_charge_the_real_drawing_join_inside_sound() {
    use fn64_runtime::field_costs::{begin, finish, Sound};
    use fn64_runtime::{RspMemAddr, RspMemoryBank, M_AUDTASK, OS_TASK_DMEM_OFFSET};

    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    let gate = register_gated_threaded_backend(rdram.len());
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
    let first = start_gated_batch(&mut rdram, &gate, 1);
    crate::advance_virtual_time(first.sp_done_at);
    gate.release.send(()).unwrap();
    wait_for_batch_body(&gate);

    // An audio-tagged raw kick that changes DP_END without a new submission
    // must join the prior batch while committing the register write.
    with_host(|host| {
        let end = host.device_fabric.snapshot().dpc_end.checked_sub(8).unwrap();
        let memory = host.device_fabric.rsp_memory_mut();
        memory
            .write_bytes(
                RspMemAddr::from_parts(RspMemoryBank::Dmem, OS_TASK_DMEM_OFFSET as u16),
                &M_AUDTASK.to_be_bytes(),
            )
            .unwrap();
        write_imem_program(memory, &[addiu_zero(2, end), mtc0(2, 9), 0x0000_000d]);
    });
    crate::pi::set_live_sp_pc(0);
    crate::task_dispatch::set_before_blocking_render_join_hook(|| {
        std::thread::sleep(std::time::Duration::from_millis(30));
    });
    crate::record_pump_stages(true);
    let before = crate::pump_totals();
    begin(crate::thread_cpu_time);
    unsafe { dispatch_raw_rsp_start(rdram.as_mut_ptr(), 0) };
    let field = finish();
    let after = crate::pump_totals();
    crate::record_pump_stages(false);
    teardown_gated();

    let terminal = &field.audio[1];
    let join = terminal.parts[Sound::Join as usize];
    assert_eq!(join.calls, 1);
    assert!(join.wall_ns >= 30_000_000);
    assert!(join.wall_ns <= after.join_ns - before.join_ns);
    assert_eq!(
        terminal.parts.iter().map(|p| p.wall_ns).sum::<u64>(),
        terminal.enclosing.wall_ns
    );
}

const PIPE_AND_CLOCK: u32 = (1 << 5) | (1 << 3);

#[test]
fn raw_kick_mutating_dp_end_with_zero_submissions_joins_async_render_cleanly() {
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    let gate = register_gated_threaded_backend(rdram.len());
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
    let first = start_gated_batch(&mut rdram, &gate, 1);
    crate::advance_virtual_time(first.sp_done_at);
    gate.release.send(()).unwrap();
    wait_for_batch_body(&gate);
    assert!(async_lle_render_pending());

    let prior_end = with_host(|host| host.device_fabric.snapshot().dpc_end);
    let lower_end = prior_end.checked_sub(8).expect("prior DPC_END > 8");
    // Kick a raw RSP program that writes DP_END <= CURRENT (producing zero new
    // DPC submissions while still mutating DPC_END) and then executes BREAK.
    with_host(|host| {
        let memory = host.device_fabric.rsp_memory_mut();
        write_imem_program(
            memory,
            &[
                addiu_zero(2, lower_end),
                mtc0(2, 9), // DP_END = lower_end <= CURRENT -> 0 submissions
                0x0000_000d,
            ],
        );
    });
    crate::pi::set_live_sp_pc(0);
    unsafe { dispatch_raw_rsp_start(rdram.as_mut_ptr(), 0) };

    // Join commits the range, but the pipeline stays live until FullSync.
    assert!(!async_lle_render_pending());
    assert!(device_now() < first.deadline);
    with_host(|host| {
        let snap = host.device_fabric.snapshot();
        assert_eq!(snap.dpc_status & PIPE_AND_CLOCK, PIPE_AND_CLOCK);
        assert_eq!(snap.dpc_end, lower_end);
        assert_eq!(
            snap.dpc_status
                & (fn64_runtime::DPC_STATUS_END_VALID
                    | fn64_runtime::DPC_STATUS_DMA_BUSY
                    | fn64_runtime::DPC_STATUS_CMD_BUSY),
            0,
            "retired async batch busy/valid bits must not survive zero-submission commit"
        );
    });
    teardown_gated();
}

#[test]
fn suspended_poll_with_prior_dp_end_submission_settles_once_and_cancels_cleanly_on_cpu_halt() {
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    let gate = register_gated_threaded_backend(rdram.len());
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
    let mut words = fill_load_and_copy_texrect_words();
    words.extend_from_slice(&[0x2900_0000, 0x0000_0000]); // SYNC_FULL
    let start_addr = 0x0002_0000u32;
    let end_addr = start_addr + (words.len() * 4) as u32;
    for (index, &word) in words.iter().enumerate() {
        let offset = start_addr as usize + index * 4;
        rdram[offset..offset + 4].copy_from_slice(&word.to_ne_bytes());
    }

    // RSP submits [start_addr, end_addr) via DP_START/DP_END, then enters a
    // signal poll loop waiting on SIG0.
    //   lui   r2, 0x0002
    //   mtc0  r2, c8        ; DP_START = 0x0002_0000
    //   ori   r3, r2, len
    //   mtc0  r3, c9        ; DP_END   = 0x0002_0000 + len
    // loop:
    //   mfc0  r5, c4        ; SP_STATUS
    //   andi  r5, r5, 0x80  ; SIG0
    //   beq   r5, r0, loop
    //   nop
    //   break
    let len = end_addr - start_addr;
    with_host(|host| {
        let memory = host.device_fabric.rsp_memory_mut();
        write_imem_program(
            memory,
            &[
                0x3c02_0002,
                mtc0(2, 8),
                0x3443_0000 | (len & 0xffff),
                mtc0(3, 9),
                0x4005_2000,
                0x30a5_0080,
                0x10a0_fffd,
                0,
                0x0000_000d,
            ],
        );
    });
    crate::pi::set_live_sp_pc(0);
    unsafe { dispatch_raw_rsp_start(rdram.as_mut_ptr(), 0) };

    // Poll is suspended, and the prior DP_END submission was already handed off
    // to the renderer worker exactly once.
    assert!(lle_poll_pending());
    assert!(async_lle_render_pending());
    gate.entered
        .recv_timeout(std::time::Duration::from_secs(30))
        .unwrap();

    // CPU explicitly halts the RSP while suspended. Must NOT panic on
    // non-empty dp_submissions in commit_rsp_interpreter_phase.
    assert!(crate::pi::write_live_device_mmio(
        0xA404_0010,
        fn64_runtime::device::SP_SET_HALT,
    ));
    assert!(!lle_poll_pending());

    // Let the already-issued async RDP batch retire cleanly.
    gate.release.send(()).unwrap();
    let retirement = async_retirement_deadline()
        .expect("already-issued RDP batch remains scheduled after SP_SET_HALT")
        .get();
    crate::advance_virtual_time(retirement);
    assert!(!async_lle_render_pending());
    assert!(dp_pending(), "already-issued RDP batch retires cleanly once");

    // Verify no second execution entered the worker gate.
    assert!(
        gate.entered.try_recv().is_err(),
        "already-issued DPC submission must execute exactly once"
    );

    // Subsequent raw RSP kick on the same fabric succeeds cleanly.
    assert!(crate::pi::write_live_device_mmio(0xA400_1000, 0x0000_000d));
    crate::pi::set_live_sp_pc(0);
    assert!(crate::pi::write_live_device_mmio(
        0xA404_0010,
        fn64_runtime::device::SP_CLR_HALT,
    ));
    let sp_done = with_host(|host| host.device_fabric.next_deadline().unwrap().get());
    crate::advance_virtual_time(sp_done);
    teardown_gated();
}

#[test]
fn poll_resume_after_pre_suspend_gated_join_does_not_resurrect_dpc_tx_bits() {
    join_then_suspend(false);
}

#[test]
fn perf_join_before_rsp_suspension_is_charged_once() {
    join_then_suspend(true);
}

fn join_then_suspend(measure: bool) {
    const DPC_LIVE_TX_BITS: u32 = fn64_runtime::DPC_STATUS_END_VALID
        | fn64_runtime::DPC_STATUS_DMA_BUSY
        | fn64_runtime::DPC_STATUS_CMD_BUSY;

    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    let gate = register_gated_threaded_backend(rdram.len());
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
    let first = start_gated_batch(&mut rdram, &gate, 1);
    crate::advance_virtual_time(first.sp_done_at);
    gate.release.send(()).unwrap();
    wait_for_batch_body(&gate);
    assert!(async_lle_render_pending());

    let prior_end = with_host(|host| host.device_fabric.snapshot().dpc_end);
    let lower_end = prior_end.checked_sub(8).expect("prior DPC_END > 8");
    with_host(|host| {
        let memory = host.device_fabric.rsp_memory_mut();
        write_imem_program(
            memory,
            &[
                addiu_zero(2, lower_end),
                mtc0(2, 9), // DP_END <= CURRENT -> 0 submissions, mutates DPC
                0x4005_2000, // mfc0 r5, SP_STATUS
                0x30a5_0080, // andi r5, r5, SIG0
                0x10a0_fffd, // beq r5, r0, loop
                0,
                0x0000_000d,
            ],
        );
    });
    crate::pi::set_live_sp_pc(0);
    if measure {
        check_join_charge(&mut rdram, true);
    } else {
        unsafe { dispatch_raw_rsp_start(rdram.as_mut_ptr(), 0) };
    }
    assert!(!async_lle_render_pending());
    assert!(lle_poll_pending());

    // Wake the poll with SIG0 so Segment::Resume restores the saved snapshot and BREAKs.
    assert!(crate::pi::write_live_device_mmio(
        0xA404_0010,
        fn64_runtime::SP_SET_YIELD,
    ));
    crate::advance_virtual_time(device_now().max(crate::sim_time()) + 1);
    assert!(!lle_poll_pending());
    with_host(|host| {
        let snap = host.device_fabric.snapshot();
        assert_eq!(snap.dpc_end, lower_end);
        assert_eq!(
            snap.dpc_status & DPC_LIVE_TX_BITS,
            0,
            "resumed poll after pre-suspend join must not resurrect retired DPC tx bits"
        );
    });
    teardown_gated();
}

#[test]
fn poll_resume_after_retirement_during_suspension_does_not_resurrect_dpc_tx_bits() {
    retire_while_polling(false);
}

#[test]
fn resumed_poll_keeps_pipeline_idle_after_full_sync() {
    retire_while_polling(true);
}

fn retire_while_polling(running: bool) {
    const DPC_LIVE_TX_BITS: u32 = fn64_runtime::DPC_STATUS_END_VALID
        | fn64_runtime::DPC_STATUS_DMA_BUSY
        | fn64_runtime::DPC_STATUS_CMD_BUSY;

    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    let gate = register_gated_threaded_backend(rdram.len());
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
    if running {
        // An empty END starts the pipeline before the signal poll suspends.
        assert!(crate::pi::write_live_device_mmio(0xa410_0000, 0x100));
        assert!(crate::pi::write_live_device_mmio(0xa410_0004, 0x100));
        assert_eq!(
            with_host(|host| host.device_fabric.snapshot().dpc_status) & PIPE_AND_CLOCK,
            PIPE_AND_CLOCK
        );
    }
    let first = start_gated_batch(&mut rdram, &gate, 1);
    crate::advance_virtual_time(first.sp_done_at);
    assert!(async_lle_render_pending());
    assert_ne!(
        with_host(|host| host.device_fabric.snapshot().dpc_status) & DPC_LIVE_TX_BITS,
        0,
        "async render batch must still hold live DPC tx bits when poll suspends"
    );

    with_host(|host| {
        let memory = host.device_fabric.rsp_memory_mut();
        write_imem_program(
            memory,
            &[
                0x4005_2000, // mfc0 r5, SP_STATUS
                0x30a5_0080, // andi r5, r5, SIG0
                0x10a0_fffd, // beq r5, r0, loop
                0,
                0x0000_000d,
            ],
        );
    });
    crate::pi::set_live_sp_pc(0);
    unsafe { dispatch_raw_rsp_start(rdram.as_mut_ptr(), 0) };
    assert!(lle_poll_pending());
    assert!(async_lle_render_pending());

    // Retire the async render batch WHILE the poll is suspended.
    gate.release.send(()).unwrap();
    crate::advance_virtual_time(first.deadline);
    assert!(!async_lle_render_pending());
    assert!(lle_poll_pending());
    assert_eq!(
        with_host(|host| host.device_fabric.snapshot().dpc_status)
            & (DPC_LIVE_TX_BITS | PIPE_AND_CLOCK),
        0
    );

    // Now wake the suspended poll and let it BREAK; it must not resurrect
    // the pre-retirement DPC tx bits captured before suspension.
    assert!(crate::pi::write_live_device_mmio(
        0xA404_0010,
        fn64_runtime::SP_SET_YIELD,
    ));
    crate::advance_virtual_time(device_now().max(crate::sim_time()) + 1);
    assert!(!lle_poll_pending());
    assert_eq!(
        with_host(|host| host.device_fabric.snapshot().dpc_status)
            & (DPC_LIVE_TX_BITS | PIPE_AND_CLOCK),
        0,
        "resumed poll after retirement during suspension must not resurrect DPC tx bits"
    );
    teardown_gated();
}

#[test]
fn graphics_ostask_poll_resume_before_async_retirement_completes_without_worker_panic() {
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    let gate = register_gated_threaded_backend(rdram.len());
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
    let mut words = fill_load_and_copy_texrect_words();
    words.extend_from_slice(&[0x2900_0000, 0x0000_0000]); // SYNC_FULL
    let start_addr = 0x0002_0000u32;
    let end_addr = start_addr + (words.len() * 4) as u32;
    for (index, &word) in words.iter().enumerate() {
        let offset = start_addr as usize + index * 4;
        rdram[offset..offset + 4].copy_from_slice(&word.to_ne_bytes());
    }
    let len = end_addr - start_addr;
    with_host(|host| {
        let memory = host.device_fabric.rsp_memory_mut();
        write_imem_program(
            memory,
            &[
                0x3c02_0002,
                mtc0(2, 8),
                0x3443_0000 | (len & 0xffff),
                mtc0(3, 9),
                0x4005_2000, // mfc0 r5, SP_STATUS
                0x30a5_0080, // andi r5, r5, SIG0
                0x10a0_fffd, // beq r5, r0, loop
                0,
                0x0000_000d, // BREAK without touching DPC registers
            ],
        );
    });
    let task_addr = RdramAddr::from_offset(0x40);
    install_running_task_lineage(task_addr, RspTaskAdmissionGeneration::first());
    let data = TaskMicrocodeDataIdentity {
        addr: RdramAddr::from_offset(0x1000),
        size: 0x800,
        sha256: [0x5Au8; 32],
    };
    crate::pi::set_live_sp_pc(0);
    let suspended = unsafe {
        start_pollable_lle(
            rdram.as_mut_ptr(),
            0,
            Some(task_addr),
            None,
            Some(data),
            None,
            None,
        )
    };
    assert!(suspended.is_none());
    assert!(lle_poll_pending());
    assert!(async_lle_render_pending());

    // Confirm the worker holds RENDER_BACKEND right now.
    gate.entered
        .recv_timeout(std::time::Duration::from_secs(30))
        .unwrap();
    let retirement = async_retirement_deadline()
        .expect("async batch retirement scheduled")
        .get();

    // Wake the graphics OSTask with SIG0 BEFORE the async batch retires. The
    // resumed slice executes BREAK without touching DPC registers; it must
    // complete cleanly without panicking on worker backend ownership and
    // without pulling the async batch's retirement early.
    let forbidden = forbid_blocking_join("resumed graphics OSTask BREAK while worker owns backend");
    assert!(crate::pi::write_live_device_mmio(
        0xA404_0010,
        fn64_runtime::SP_SET_YIELD,
    ));
    let wake_at = device_now().max(crate::sim_time()) + 1;
    assert!(wake_at < retirement);
    crate::advance_virtual_time(wake_at);
    assert!(!lle_poll_pending());
    assert!(
        async_lle_render_pending(),
        "pre-resolved recognition must not force a premature blocking join"
    );
    forbidden.disarm();

    // Now release the worker and retire the async batch at its scheduled deadline.
    gate.release.send(()).unwrap();
    crate::advance_virtual_time(retirement);
    assert!(!async_lle_render_pending());
    assert!(dp_pending());
    teardown_gated();
}

#[test]
fn memory_rules_predicate_read_and_write_do_not_panic_while_async_dpc_worker_owns_backend() {
    use crate::memory_rules::{
        clear_rule_group, install_rule_group, try_execute_on_vi_boundary, MemoryRule,
        MemoryRuleAction, MemoryRuleEvent, MemoryRuleGroup, MemoryRulePredicate, MemoryRuleWidth,
        RdramRuleAddress,
    };

    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    let gate = register_gated_threaded_backend(rdram.len());
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
    clear_rule_group();

    let batch = start_gated_batch(&mut rdram, &gate, SP_RSP_CYCLES);
    assert!(async_lle_render_pending());
    assert!(!dp_pending());

    // Register a GPU-resident surface overlapping `0x0010_0000..0x0010_0100`,
    // and seed both the overlapping target and a separate non-overlapping word.
    let gpu_range = fn64_render::ir::PhysicalRange::try_new(0x0010_0000, 0x0010_0100).unwrap();
    crate::task_dispatch::rsp_commit::record_test_gpu_resident_range(gpu_range);
    let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram.as_mut_ptr()) };
    unsafe {
        storage.write_u8(RdramAddr::from_offset(0x0010_0000), 0x12);
        storage.write_u8(RdramAddr::from_offset(0x0010_0001), 0x34);
        storage.write_u8(RdramAddr::from_offset(0x0010_0200), 0x00);
        storage.write_u8(RdramAddr::from_offset(0x0010_0201), 0x00);
    }

    // Phase 1: write to a non-GPU-resident address while the worker is still
    // actively blocked on `gate.release`. Must NOT block or panic; queues
    // invalidation for drain when the backend returns.
    let non_overlap_group = MemoryRuleGroup::new(
        "async-non-overlap",
        "async-non-overlap",
        vec![MemoryRule {
            rule_id: "write-non-overlap".to_owned(),
            label: "write-non-overlap".to_owned(),
            enabled: true,
            sequence_number: 0,
            event: MemoryRuleEvent::OnViBoundary,
            address: RdramRuleAddress::parse(0x8010_0200, MemoryRuleWidth::U16).unwrap(),
            width: MemoryRuleWidth::U16,
            predicate: MemoryRulePredicate::Always,
            action: MemoryRuleAction::WriteOnce { value: 0xCAFE },
        }],
    )
    .unwrap();
    install_rule_group(non_overlap_group).unwrap();
    let forbidden = forbid_blocking_join("non-overlapping memory-rule write while worker blocked");
    let report = try_execute_on_vi_boundary(fn64_runtime::EmulatedInstant::new(1))
        .expect("non-overlapping write must succeed while async DPC worker is blocked");
    forbidden.disarm();
    assert_eq!(report.applied.len(), 1);
    let non_overlap_val = u16::from_be_bytes(unsafe {
        [
            storage.read_u8(RdramAddr::from_offset(0x0010_0200)),
            storage.read_u8(RdramAddr::from_offset(0x0010_0201)),
        ]
    });
    assert_eq!(non_overlap_val, 0xCAFE);
    assert!(async_lle_render_pending());

    // Phase 2: worker finishes its batch on the worker thread, but backend
    // ownership is still unreturned (`ready == None`, `in_flight == true`).
    // A rule with BOTH a predicate read and write overlapping `gpu_range`
    // must safely reclaim the worker into `CompletedWorker` without panicking
    // at `backend_mut` and without prematurely retiring DP.
    gate.release.send(()).unwrap();
    gate.finished
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("worker must finish batch body");
    assert!(async_lle_render_pending());
    assert!(!dp_pending());

    let overlap_addr = RdramRuleAddress::parse(0x8010_0000, MemoryRuleWidth::U16).unwrap();
    let overlap_group = MemoryRuleGroup::new(
        "async-overlap-pred-and-write",
        "async-overlap-pred-and-write",
        vec![MemoryRule {
            rule_id: "pred-and-write".to_owned(),
            label: "pred-and-write".to_owned(),
            enabled: true,
            sequence_number: 0,
            event: MemoryRuleEvent::OnViBoundary,
            address: overlap_addr,
            width: MemoryRuleWidth::U16,
            predicate: MemoryRulePredicate::Eq {
                address: overlap_addr,
                width: MemoryRuleWidth::U16,
                value: 0x1234,
            },
            action: MemoryRuleAction::WriteOnce { value: 0xBEEF },
        }],
    )
    .unwrap();
    install_rule_group(overlap_group).unwrap();
    let report = try_execute_on_vi_boundary(fn64_runtime::EmulatedInstant::new(2))
        .expect("overlapping predicate read + write must reclaim worker without panicking");
    assert_eq!(report.applied.len(), 1);
    let overlap_val = u16::from_be_bytes(unsafe {
        [
            storage.read_u8(RdramAddr::from_offset(0x0010_0000)),
            storage.read_u8(RdramAddr::from_offset(0x0010_0001)),
        ]
    });
    assert_eq!(overlap_val, 0xBEEF);
    assert!(
        async_lle_render_pending(),
        "reclaiming backend for GPU sync must not retire the async batch early"
    );
    assert!(
        !dp_pending(),
        "DP interrupt must stay scheduled for the deterministic batch deadline"
    );

    // Phase 3: advancing to the scheduled retirement deadline completes the
    // reclaimed `CompletedWorker` batch and raises DP cleanly.
    crate::advance_virtual_time(batch.deadline);
    assert!(!async_lle_render_pending());
    assert!(dp_pending());

    clear_rule_group();
    teardown_gated();
}

/// Real two-batch predecessor-target regression test:
/// Batch 1 publishes a real `WgpuBackend` color target `T1` (`0xF801`) at
/// `FILL_TARGET_ADDR`. Batch 2 draws `0x07C1` onto the SAME color target, so
/// `WgpuBackend` plans Batch 2 with `predecessor: Some(G1)`. While Batch 2 is
/// parked on the async `fn64-rdp` worker, an overlapping memory-rule predicate
/// read + write executes at `FILL_TARGET_ADDR`. Invalidations MUST be deferred
/// until AFTER `publish_raw_dpc` completes so `validate_install` never fails
/// with `StaleCandidateGeneration`, and the post-publish drain must preserve
/// Batch 2's published pixels in RDRAM and leave GPU state coherent.
#[test]
fn memory_rules_overlapping_gpu_predecessor_target_publishes_cleanly_at_deadline() {
    use crate::memory_rules::{
        clear_rule_group, install_rule_group, try_execute_on_vi_boundary, MemoryRule,
        MemoryRuleAction, MemoryRuleEvent, MemoryRuleGroup, MemoryRulePredicate, MemoryRuleWidth,
        RdramRuleAddress,
    };

    const DRAM_DPC_START: u32 = 0x0002_0000;
    const RED_RGBA16: u16 = 0xF801;
    const GREEN_RGBA16: u16 = 0x07C1;

    let stage_fill_batch = |rdram: &mut [u8], fill_color_word: u32| {
        let mut words = fill_half_words(fill_color_word);
        words.extend([0x2900_0000, 0x0000_0000]); // SYNC_FULL
        let cmd_bytes = words_to_be_bytes(&words);
        let dram_dpc_end = DRAM_DPC_START + cmd_bytes.len() as u32;
        fn64_runtime::RdramViewMut::from_storage(rdram).write_logical_bytes(
            fn64_runtime::RdramAddr::from_offset(DRAM_DPC_START),
            &cmd_bytes,
        );
        with_host(|host| {
            let memory = host.device_fabric.rsp_memory_mut();
            let lui = |rt: u32, imm: u32| (0x0f << 26) | (rt << 16) | (imm & 0xffff);
            let ori = |rt: u32, rs: u32, imm: u32| {
                (0x0d << 26) | (rs << 21) | (rt << 16) | (imm & 0xffff)
            };
            let program = [
                addiu_zero(3, 0b01), // CLR_XBUS_DMEM_DMA
                mtc0(3, 11),
                lui(2, DRAM_DPC_START >> 16),
                ori(2, 2, DRAM_DPC_START & 0xffff),
                mtc0(2, 8),
                lui(4, dram_dpc_end >> 16),
                ori(4, 4, dram_dpc_end & 0xffff),
                mtc0(4, 9),
                0x0000_000d,
            ];
            write_imem_program(memory, &program);
        });
    };

    let read_pixel_be = |rdram: &[u8], offset: u32| -> u16 {
        let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram.as_ptr() as *mut u8) };
        u16::from_be_bytes(unsafe {
            [
                storage.read_u8(RdramAddr::from_offset(offset)),
                storage.read_u8(RdramAddr::from_offset(offset + 1)),
            ]
        })
    };

    for deferred_gpu_resident in [false, true] {
        let _ = crate::teardown_and_reset_session();
        crate::load_rom(Vec::new());
        let mut rdram = rdram_with_texture_source();
        let gate = if deferred_gpu_resident {
            let knobs = fn64_render_wgpu::WgpuKnobs {
                dpc_readback_mode: fn64_render_wgpu::DpcReadbackMode::DeferredGpuResident,
                ..fn64_render_wgpu::WgpuKnobs::default()
            };
            let (mut inner, session) =
                fn64_render_wgpu::WgpuBackend::try_new_with_knobs(&knobs).unwrap();
            if inner
                .create(&fn64_render::RenderConfig {
                    width: FILL_TARGET_WIDTH,
                    height: FILL_TARGET_HEIGHT,
                    tv_type: fn64_runtime::TvType::default(),
                })
                .is_err()
            {
                teardown_gated();
                continue;
            }
            inner.enable_presented_source_field_delivery();
            let (backend, gate) = gated_backend(inner, false, GatedBatchOutcome::Real);
            set_threaded_render_backend(backend, rdram.len());
            set_raw_dpc_session(session);
            gate
        } else {
            register_gated_threaded_backend(rdram.len())
        };
        with_host(|host| {
            host.runtime_rdram = rdram.as_mut_ptr();
            host.runtime_rdram_len = rdram.len();
        });
        clear_rule_group();

        // Batch 1: establish a real resident color target `T1` (`RED_RGBA16`) in
        // `WgpuBackend`'s `ColorTargetRegistry`.
        stage_fill_batch(&mut rdram, 0xF801_F801);
        let batch1 = dispatch_and_park_gated_task(&mut rdram, &gate, SP_RSP_CYCLES);
        gate.release.send(()).unwrap();
        wait_for_batch_body(&gate);
        crate::advance_virtual_time(batch1.deadline);
        assert!(!async_lle_render_pending());
        assert!(dp_pending());
        if deferred_gpu_resident {
            assert!(
                crate::task_dispatch::has_gpu_resident_ranges(),
                "Batch 1 must leave a real DeferredGpuResident target"
            );
        } else {
            assert_eq!(read_pixel_be(&rdram, FILL_TARGET_ADDR), RED_RGBA16);
        }

        // Clear DP interrupt before launching Batch 2.
        with_host(|host| host.device_fabric.clear_interrupt(fn64_runtime::InterruptSource::Dp));
        assert!(!dp_pending());

        // Batch 2: draw `GREEN_RGBA16` onto the SAME `FILL_TARGET_ADDR` so
        // `WgpuBackend` plans Batch 2 with `predecessor: Some(G1)`.
        stage_fill_batch(&mut rdram, 0x07C1_07C1);
        let batch2 = dispatch_and_park_gated_task(&mut rdram, &gate, SP_RSP_CYCLES);
        assert!(async_lle_render_pending());
        assert!(!dp_pending());

        // Release the worker body so it finishes executing Batch 2 on the worker
        // thread while backend ownership is still unreturned (`ready == None`).
        gate.release.send(()).unwrap();
        wait_for_batch_body(&gate);
        assert!(async_lle_render_pending());

        // Run an overlapping memory-rule predicate read + write on `FILL_TARGET_ADDR`
        // while Batch 2 is parked awaiting publication. Must NOT evict `T1` (`G1`)
        // before Batch 2 publishes!
        let target_kseg0 = 0x8000_0000 | FILL_TARGET_ADDR;
        let rule_addr = RdramRuleAddress::parse(target_kseg0, MemoryRuleWidth::U16).unwrap();
        let predicate = if deferred_gpu_resident {
            MemoryRulePredicate::Ne {
                address: rule_addr,
                width: MemoryRuleWidth::U16,
                value: 0xBEEF,
            }
        } else {
            MemoryRulePredicate::Eq {
                address: rule_addr,
                width: MemoryRuleWidth::U16,
                value: RED_RGBA16,
            }
        };
        let rule_group = MemoryRuleGroup::new(
            "predecessor-overlap",
            "predecessor-overlap",
            vec![MemoryRule {
                rule_id: "pred-read-and-write-predecessor".to_owned(),
                label: "pred-read-and-write-predecessor".to_owned(),
                enabled: true,
                sequence_number: 0,
                event: MemoryRuleEvent::OnViBoundary,
                address: rule_addr,
                width: MemoryRuleWidth::U16,
                predicate,
                action: MemoryRuleAction::WriteOnce { value: 0xBEEF },
            }],
        )
        .unwrap();
        install_rule_group(rule_group).unwrap();
        let report = try_execute_on_vi_boundary(fn64_runtime::EmulatedInstant::new(1))
            .expect("overlapping rule while Batch 2 is parked must not panic");
        assert_eq!(report.applied.len(), 1);
        assert_eq!(read_pixel_be(&rdram, FILL_TARGET_ADDR), 0xBEEF);
        assert!(
            async_lle_render_pending(),
            "Batch 2 must remain parked until its deterministic deadline"
        );
        assert!(!dp_pending());

        // Advance to `batch2.deadline`: Batch 2 MUST publish with ZERO
        // `StaleCandidateGeneration` panic, materialize `GREEN_RGBA16` into RDRAM,
        // and drain the deferred GPU invalidation cleanly afterward.
        crate::advance_virtual_time(batch2.deadline);
        assert!(!async_lle_render_pending());
        assert!(dp_pending());
        assert_eq!(
            read_pixel_be(&rdram, FILL_TARGET_ADDR),
            GREEN_RGBA16,
            "deferred={deferred_gpu_resident}: Batch 2 published pixel 0 must land cleanly in RDRAM"
        );
        assert_eq!(
            read_pixel_be(&rdram, FILL_TARGET_ADDR + 2),
            GREEN_RGBA16,
            "deferred={deferred_gpu_resident}: Batch 2 published pixel 1 must remain intact in RDRAM"
        );
        assert!(
            !crate::task_dispatch::has_gpu_resident_ranges(),
            "deferred={deferred_gpu_resident}: post-publish invalidation drain must leave no stale GPU-resident entry"
        );

        // Follow-up post-publication rule write confirms GPU/RDRAM state stays
        // completely coherent after the deferred invalidation drained.
        let followup_group = MemoryRuleGroup::new(
            "post-publish-write",
            "post-publish-write",
            vec![MemoryRule {
                rule_id: "post-publish-write".to_owned(),
                label: "post-publish-write".to_owned(),
                enabled: true,
                sequence_number: 1,
                event: MemoryRuleEvent::OnViBoundary,
                address: rule_addr,
                width: MemoryRuleWidth::U16,
                predicate: MemoryRulePredicate::Eq {
                    address: rule_addr,
                    width: MemoryRuleWidth::U16,
                    value: GREEN_RGBA16,
                },
                action: MemoryRuleAction::WriteOnce { value: 0xCAFE },
            }],
        )
        .unwrap();
        install_rule_group(followup_group).unwrap();
        let report = try_execute_on_vi_boundary(fn64_runtime::EmulatedInstant::new(2))
            .expect("post-publish rule must observe GREEN_RGBA16 and write 0xCAFE");
        assert_eq!(report.applied.len(), 1);
        assert_eq!(read_pixel_be(&rdram, FILL_TARGET_ADDR), 0xCAFE);

        clear_rule_group();
        teardown_gated();
    }
}

mod early_rdp;
#[cfg(feature = "recomp-rs")]
mod trace_tests;

#[test]
fn raw_rsp_live_dpc_end_poll_sees_the_previous_batch_drain() {
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    let gate = register_gated_threaded_backend(rdram.len());
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
    let first = start_gated_batch(&mut rdram, &gate, 1);
    crate::advance_virtual_time(first.sp_done_at);
    gate.release.send(()).unwrap();
    wait_for_batch_body(&gate);
    assert!(async_lle_render_pending());
    with_host(|host| {
        assert_ne!(
            host.device_fabric.snapshot().dpc_status & fn64_runtime::DPC_STATUS_END_VALID,
            0
        );
        // Both before and after the outstanding END drains, CURRENT
        // must identify the last fetch, even with the first token live.
        write_imem_program(
            host.device_fabric.rsp_memory_mut(),
            &[
                0x4004_5000,
                0xac04_0004,
                0x4002_5800,
                0x3043_0200,
                0x1460_fffe,
                0x4002_5800,
                0x4004_5000,
                0xac04_0000,
                0x0000_000d,
            ],
        );
    });
    crate::pi::set_live_sp_pc(0);
    assert!(crate::pi::write_live_device_mmio(0xa404_0010, 1));
    crate::advance_virtual_time(first.deadline + 1_000_000);
    assert_eq!(
        crate::pi::live_sp_halt_wait(),
        fn64_runtime::SpHaltWait::Halted
    );
    with_host(|host| {
        let fabric = &host.device_fabric;
        let end = 0x200 + words_to_be_bytes(&one_load_block_then_full_sync_words()).len() as u32;
        for address in [0, 4] {
            assert_eq!(
                fabric
                    .rsp_memory()
                    .read_word(fn64_runtime::RspMemAddr::from_register(address))
                    .unwrap(),
                end
            );
        }
    });
    teardown_gated();
}

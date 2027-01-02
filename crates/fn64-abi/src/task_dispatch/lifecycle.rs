use super::*;

#[path = "slow_batch_probe.rs"]
mod slow_batch_probe;

/// Queue publication owner for the synthetic raw-DPC render-IR integration
/// path. Production DPC scheduling still uses [`LiveDpcTransaction`].
#[cfg(test)]
pub(crate) struct RawDpcIrSubmissionOwner {
    queue: fn64_render::ir::SubmissionQueue,
}

#[cfg(test)]
impl RawDpcIrSubmissionOwner {
    pub(crate) const fn new(queue: fn64_render::ir::SubmissionQueue) -> Self {
        Self { queue }
    }

    pub(crate) fn submit(
        &mut self,
        decoded: fn64_render::ir::DecodedTicket,
    ) -> Result<fn64_render::ir::SubmittedTicket, fn64_render::ir::ValidationError> {
        self.queue.submit(decoded)
    }
}

/// Guest-memory owner for the synthetic raw-DPC render-IR integration path.
///
/// The renderer supplies only staged bytes plus a backend-complete ticket.
/// Every range and content digest is checked before the matching guest receipt
/// is consumed. Copyback then has no fallible operation left, so live memory
/// cannot change on any receipt or effect mismatch.
#[cfg(test)]
pub(crate) struct RawDpcIrGuestCommitOwner {
    authority: fn64_render::ir::GuestCommitAuthority,
    next_transaction_ordinal: u64,
}

#[cfg(test)]
impl RawDpcIrGuestCommitOwner {
    pub(crate) const fn new(authority: fn64_render::ir::GuestCommitAuthority) -> Self {
        Self {
            authority,
            next_transaction_ordinal: 0,
        }
    }

    pub(crate) fn begin<'owner, 'memory>(
        &'owner mut self,
        live_rdram: &'memory mut [u8],
        submitted: &fn64_render::ir::SubmittedTicket,
    ) -> Result<
        RawDpcIrCapturedLiveMemoryTransaction<'owner, 'memory>,
        fn64_render::ir::ValidationError,
    > {
        if submitted.queue() != self.authority.queue_identity() {
            return Err(fn64_render::ir::ValidationError::ReceiptAuthorityMismatch);
        }
        let ordinal = self.next_transaction_ordinal;
        let next =
            ordinal
                .checked_add(1)
                .ok_or(fn64_render::ir::ValidationError::NumericOverflow {
                    field: "ABI raw-DPC IR live-memory transaction ordinal",
                })?;
        let snapshot = fn64_render::IrGuestMemorySnapshot::try_capture(
            self.authority.queue_identity(),
            ordinal,
            submitted.identity(),
            submitted.ordinal(),
            live_rdram,
        )?;
        self.next_transaction_ordinal = next;
        Ok(RawDpcIrCapturedLiveMemoryTransaction {
            authority: &mut self.authority,
            live_rdram,
            preimage: snapshot.preimage(),
            snapshot,
        })
    }
}

/// Move-only ABI ownership of one exact live allocation from capture through
/// guest commit. The exclusive borrow makes allocation substitution
/// impossible in safe code; the transaction/preimage binding also rejects a
/// stale completion after the transaction is dropped or memory is changed by
/// an ABI-owned device path.
#[cfg(test)]
pub(crate) struct RawDpcIrCapturedLiveMemoryTransaction<'owner, 'memory> {
    authority: &'owner mut fn64_render::ir::GuestCommitAuthority,
    live_rdram: &'memory mut [u8],
    preimage: fn64_render::IrGuestMemoryPreimage,
    snapshot: fn64_render::IrGuestMemorySnapshot,
}

#[cfg(test)]
impl<'owner, 'memory> RawDpcIrCapturedLiveMemoryTransaction<'owner, 'memory> {
    pub(crate) fn transfer_snapshot(
        self,
    ) -> (
        RawDpcIrSnapshotTransferredTransaction<'owner, 'memory>,
        fn64_render::IrGuestMemorySnapshot,
    ) {
        (
            RawDpcIrSnapshotTransferredTransaction {
                authority: self.authority,
                live_rdram: self.live_rdram,
                preimage: self.preimage,
            },
            self.snapshot,
        )
    }
}

/// ABI transaction state after its one immutable snapshot has moved to the
/// renderer. Only this state can consume a matching completion and commit.
#[cfg(test)]
pub(crate) struct RawDpcIrSnapshotTransferredTransaction<'owner, 'memory> {
    authority: &'owner mut fn64_render::ir::GuestCommitAuthority,
    live_rdram: &'memory mut [u8],
    preimage: fn64_render::IrGuestMemoryPreimage,
}

#[cfg(test)]
impl RawDpcIrSnapshotTransferredTransaction<'_, '_> {
    pub(crate) fn live_rdram_for_intervening_write_test(&mut self) -> &mut [u8] {
        self.live_rdram
    }

    pub(crate) fn commit(
        self,
        completion: fn64_render::IrRawDpcBackendCompletion,
    ) -> Result<fn64_render::ir::GuestCommittedTicket, fn64_render::ir::ValidationError> {
        if completion.guest_preimage() != self.preimage
            || fn64_render::IrGuestMemoryPreimage::try_capture(
                self.preimage.queue(),
                self.preimage.transaction_ordinal(),
                self.preimage.submission(),
                self.preimage.submission_ordinal(),
                self.live_rdram,
            )? != self.preimage
        {
            return Err(fn64_render::ir::ValidationError::GuestMemoryPreimageMismatch);
        }

        let (complete, completion_preimage, staged) = completion.into_parts();
        debug_assert_eq!(completion_preimage, self.preimage);
        let expected_layout = complete.packet().memory_layout().bytes();
        if self.live_rdram.len() != expected_layout as usize {
            return Err(fn64_render::ir::ValidationError::MemoryLayoutMismatch {
                expected: expected_layout,
            });
        }

        let mut completed_writes = Vec::with_capacity(staged.len());
        for write in &staged {
            let fn64_render::ir::ResourceRegion::Rdram { range, .. } = write.access().region()
            else {
                return Err(fn64_render::ir::ValidationError::EffectAccessMismatch {
                    field: "guest RDRAM copyback",
                    index: completed_writes.len(),
                });
            };
            let start = range.start().get() as usize;
            let end = range.end() as usize;
            if end > self.live_rdram.len() || write.bytes().len() != end - start {
                return Err(fn64_render::ir::ValidationError::EffectByteCountMismatch {
                    expected: range.len(),
                    actual: u32::try_from(write.bytes().len()).unwrap_or(u32::MAX),
                });
            }
            completed_writes.push(write.completed_write());
        }

        let effects =
            fn64_render::ir::GuestCommitEffectReport::try_new(&complete, completed_writes)?;
        let receipt = self.authority.issue(&complete, effects)?;
        let committed = complete.commit_guest(receipt)?;

        // Interleaving closed here: only the matching backend-effect receipt
        // can reach this point. `committed` remains local until the copyback
        // loop finishes, the exclusive `&mut [u8]` prevents a guest observer,
        // and the preflight above leaves no fallible copy operation.
        for write in staged {
            let fn64_render::ir::ResourceRegion::Rdram { range, .. } = write.access().region()
            else {
                unreachable!("copyback regions were preflighted above")
            };
            self.live_rdram[range.start().get() as usize..range.end() as usize]
                .copy_from_slice(write.bytes());
        }
        Ok(committed)
    }
}

type SendRenderBackend = Box<dyn FullBackend + Send>;
type ThreadedRawDpcBatchResult =
    Result<Vec<fn64_render::BackendPreparedRawDpc>, fn64_render::RenderError>;
pub(crate) struct ThreadedRawDpcBatchExecution {
    pub(crate) result: ThreadedRawDpcBatchResult,
    pub(crate) worker_span: Option<crate::render_observation::RenderWorkerSpan>,
    pub(crate) mechanism: Option<fn64_render::RawDpcTaskBatchExecutionMechanism>,
}
type ThreadedRawDpcBatchCompletion = (SendRenderBackend, ThreadedRawDpcBatchExecution);

enum ThreadedRenderWorkerCommand {
    Prefix(Box<dyn FnOnce() + Send>),
    Execute {
        backend: SendRenderBackend,
        bounds: Vec<fn64_render::BoundSubmittedRawDpc>,
        observe_worker: bool,
        record_busy: bool,
        phase_totals: Option<std::sync::Arc<std::sync::Mutex<WorkerPhaseTotals>>>,
    },
    Shutdown,
}

#[cfg(feature = "dynamic-mapped-runtime")]
type RendererStateCheck = fn(&[u8]) -> Result<(), fn64_render::RenderError>;

pub(crate) struct ThreadedRenderBackend {
    pub(super) previous_rsp_steps: u64,
    ready: Option<SendRenderBackend>,
    worker: Option<std::thread::JoinHandle<()>>,
    command_tx: std::sync::mpsc::SyncSender<ThreadedRenderWorkerCommand>,
    completion_rx: std::sync::mpsc::Receiver<ThreadedRawDpcBatchCompletion>,
    completion_ready: std::sync::Arc<std::sync::atomic::AtomicBool>,
    in_flight: bool,
    deferred_non_rdp_writes: Vec<fn64_render::NonRdpWrite16>,
    deferred_write_disposition: fn64_render::NonRdpWrite16Disposition,
    /// Captured once at registration. Delivery selection made later lives in
    /// the presenter's shared committed state, so it needs no refresh.
    concurrent_vi_presenter: Option<std::sync::Arc<dyn fn64_render::ConcurrentViPresenter>>,
    /// Captured once at registration, for a load that comes while it draws.
    #[cfg(feature = "recomp-rs")]
    state_format: Option<u32>,
    #[cfg(feature = "dynamic-mapped-runtime")]
    state_check: RendererStateCheck,
}

impl ThreadedRenderBackend {
    fn new(backend: SendRenderBackend) -> Self {
        let deferred_write_disposition = backend
            .deferred_non_rdp_write16_disposition()
            .expect("a threaded renderer must declare deferred non-RDP write behavior");
        let concurrent_vi_presenter = backend.concurrent_vi_presenter();
        #[cfg(feature = "recomp-rs")]
        let state_format = backend.renderer_state_format();
        #[cfg(feature = "dynamic-mapped-runtime")]
        let state_check = backend.renderer_state_check();
        let (command_tx, command_rx) = std::sync::mpsc::sync_channel(1);
        let (completion_tx, completion_rx) = std::sync::mpsc::sync_channel(1);
        let completion_ready = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_completion_ready = std::sync::Arc::clone(&completion_ready);
        let worker = std::thread::Builder::new()
            .name("fn64-rdp".to_string())
            .spawn(move || {
                #[cfg(target_os = "macos")]
                set_render_worker_qos_user_initiated();
                let slow_probe = std::cell::OnceCell::new();
                let mut slow_rows = 0;
                let mut measured_ordinal = 0;
                while let Ok(command) = command_rx.recv() {
                    match command {
                        ThreadedRenderWorkerCommand::Prefix(job) => job(),
                        ThreadedRenderWorkerCommand::Execute {
                            mut backend,
                            bounds,
                            observe_worker,
                            phase_totals,
                            record_busy,
                        } => {
                            let probe = if phase_totals.is_some() && slow_rows < slow_batch_probe::LIMIT {
                                slow_probe.get_or_init(slow_batch_probe::Probe::configured).as_ref()
                            } else {
                                None
                            };
                            let members = bounds.len();
                            let measure = observe_worker || phase_totals.is_some();
                            let worker_started_at =
                                (measure || record_busy).then(std::time::Instant::now);
                            let worker_cpu_started_at = measure
                                .then(crate::render_observation::thread_cpu_time)
                                .flatten();
                            let raw_start = probe.map(|_| slow_batch_probe::raw_ns());
                            let result = crate::session_phase_census::timed(
                                crate::session_phase_census::Phase::Execute,
                                || backend.execute_raw_dpc_task_batch(bounds),
                            );
                            let mechanism = result.as_ref().ok().and_then(|_| {
                                backend.take_raw_dpc_task_batch_execution_mechanism()
                            });
                            let raw_bounds =
                                raw_start.map(|start| (start, slow_batch_probe::raw_ns()));
                            let busy = worker_started_at.filter(|_| record_busy);
                            Self::record_busy(busy);
                            let worker_span =
                                worker_started_at.filter(|_| measure).map(|started_at| {
                                    let cpu_time = worker_cpu_started_at.and_then(|started| {
                                        crate::render_observation::thread_cpu_time()
                                            .and_then(|finished| finished.checked_sub(started))
                                    });
                                    crate::render_observation::RenderWorkerSpan {
                                        started_at,
                                        finished_at: std::time::Instant::now(),
                                        cpu_time,
                                    }
                                });
                            if let (Some(totals), Some(span)) = (phase_totals, worker_span) {
                                // The pump can sample concurrently with worker completion. Publish one
                                // complete span so a batch's count and clocks always land together.
                                totals.lock().unwrap().record(span);
                            }
                            worker_completion_ready
                                .store(true, std::sync::atomic::Ordering::Release);
                            if completion_tx
                                .send((
                                    backend,
                                    ThreadedRawDpcBatchExecution {
                                        result,
                                        worker_span: worker_span.filter(|_| observe_worker),
                                        mechanism,
                                    },
                                ))
                                .is_err()
                            {
                                return;
                            }
                            // Never hold back this batch's completion to format or write a row.
                            if let (Some(probe), Some((start, finish))) = (probe, raw_bounds) {
                                measured_ordinal += 1;
                                if let Some(wall) = probe.wall_ns_if_slow(start, finish) {
                                    let cpu = worker_span.and_then(|s| s.cpu_time);
                                    probe.report(measured_ordinal, members, start, finish, wall, cpu);
                                    slow_rows += 1;
                                }
                            }
                        }
                        ThreadedRenderWorkerCommand::Shutdown => return,
                    }
                }
            })
            .unwrap_or_else(|error| panic!("spawning persistent fn64-rdp worker: {error}"));
        Self {
            ready: Some(backend),
            worker: Some(worker),
            command_tx,
            completion_rx,
            completion_ready,
            in_flight: false,
            previous_rsp_steps: 0,
            deferred_non_rdp_writes: Vec::new(),
            deferred_write_disposition,
            concurrent_vi_presenter,
            #[cfg(feature = "recomp-rs")]
            state_format,
            #[cfg(feature = "dynamic-mapped-runtime")]
            state_check,
        }
    }

    fn backend_mut(&mut self, operation: &'static str) -> &mut dyn FullBackend {
        self.ready
            .as_deref_mut()
            .map(|backend| backend as &mut dyn FullBackend)
            .unwrap_or_else(|| {
                panic!("{operation}: renderer backend is owned by an outstanding raw-DPC worker")
            })
    }

    fn start_raw_dpc_task_batch(
        &mut self,
        bounds: Vec<fn64_render::BoundSubmittedRawDpc>,
        observe_worker: bool,
    ) {
        assert!(
            !self.in_flight,
            "a second raw-DPC worker cannot overtake the outstanding task batch"
        );
        let backend = self
            .ready
            .take()
            .expect("threaded raw-DPC execution requires an idle backend");
        // Exact interleaving: one command owns the backend until its matching
        // completion is received. The emulation thread may only queue ordered
        // non-RDP writes meanwhile; it cannot submit a successor, publish, or
        // present through that backend. A retrace meanwhile presents only
        // through the backend's separate concurrent presenter, whose state the
        // worker never touches. Reusing the host thread changes no
        // guest/device ordering and cannot let batch N+1 overtake batch N.
        self.in_flight = true;
        // `PHASE_TIMING` is thread-local, so carry the emulation thread's
        // cached arming state into the persistent worker.
        let phase_totals = PHASE_TIMING.with(Cell::get)
            .then(|| WORKER_PHASE_TOTALS.with(std::sync::Arc::clone));
        if self
            .command_tx
            .send(ThreadedRenderWorkerCommand::Execute {
                backend,
                bounds,
                observe_worker,
                record_busy: RECORD_PUMPS.get(),
                phase_totals,
            })
            .is_err()
        {
            self.resume_worker_panic("sending a raw-DPC batch to the persistent worker")
        }
    }

    fn worker_finished(&self) -> bool {
        self.in_flight
            && (self
                .completion_ready
                .load(std::sync::atomic::Ordering::Acquire)
                || self
                    .worker
                    .as_ref()
                    .is_some_and(std::thread::JoinHandle::is_finished))
    }

    fn poll_raw_dpc_task_batch(&mut self, wait: bool) -> Option<ThreadedRawDpcBatchExecution> {
        if !self.in_flight {
            return None;
        }
        if !wait && !self.worker_finished() {
            return None;
        }
        let completion = if wait {
            #[cfg(feature = "render-test-support")]
            run_before_blocking_render_join_hook();
            match self.completion_rx.recv() {
                Ok(completion) => completion,
                Err(_) => {
                    self.resume_worker_panic("receiving a raw-DPC batch from the persistent worker")
                }
            }
        } else {
            match self.completion_rx.try_recv() {
                Ok(completion) => completion,
                Err(std::sync::mpsc::TryRecvError::Empty) => return None,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.resume_worker_panic("receiving a raw-DPC batch from the persistent worker")
                }
            }
        };
        Some(self.accept_completion(completion))
    }

    /// Shared completion tail: replay deferred writes in guest order and
    /// return backend ownership before anything can observe its state.
    fn accept_completion(
        &mut self,
        completion: (Box<dyn FullBackend + Send>, ThreadedRawDpcBatchExecution),
    ) -> ThreadedRawDpcBatchExecution {
        let (mut backend, result) = completion;
        self.completion_ready
            .store(false, std::sync::atomic::Ordering::Release);
        self.in_flight = false;
        // Interleaving closed here: guest CPU stores may occur after the RSP
        // handed immutable DPC inputs to the worker but before that worker
        // returns its backend. Preserve their single guest-thread order and
        // replay them before any publication, presentation, or later plan can
        // observe backend state.
        for write in self.deferred_non_rdp_writes.drain(..) {
            assert_eq!(
                backend.observe_non_rdp_write16(write),
                self.deferred_write_disposition,
                "threaded renderer changed its declared deferred-write disposition"
            );
        }
        self.ready = Some(backend);
        result
    }

    /// Join an in-flight batch before shutdown. While this thread is already
    /// unwinding, a worker panic or a refused deferred-write replay must not
    /// raise a second panic (that aborts the process and hides the panic in
    /// flight), so the batch is drained without `accept_completion` and the
    /// worker's own payload is left to `worker.join()` in `Drop`.
    fn finish_in_flight_for_shutdown(&mut self) {
        if !std::thread::panicking() {
            let _ = self.poll_raw_dpc_task_batch(true);
            return;
        }
        if !self.in_flight {
            return;
        }
        #[cfg(feature = "render-test-support")]
        run_before_blocking_render_join_hook();
        self.in_flight = false;
        self.completion_ready
            .store(false, std::sync::atomic::Ordering::Release);
        self.deferred_non_rdp_writes.clear();
        if let Ok((backend, _)) = self.completion_rx.recv() {
            self.ready = Some(backend);
        }
    }

    fn resume_worker_panic(&mut self, operation: &'static str) -> ! {
        self.in_flight = false;
        let worker = self
            .worker
            .take()
            .unwrap_or_else(|| panic!("{operation}: persistent fn64-rdp worker is absent"));
        match worker.join() {
            Err(payload) => std::panic::resume_unwind(payload),
            Ok(()) => panic!("{operation}: persistent fn64-rdp worker stopped without completion"),
        }
    }

    fn observe_non_rdp_write16(
        &mut self,
        write: fn64_render::NonRdpWrite16,
    ) -> fn64_render::NonRdpWrite16Disposition {
        if let Some(backend) = self.ready.as_deref_mut() {
            return backend.observe_non_rdp_write16(write);
        }
        self.deferred_non_rdp_writes.push(write);
        self.deferred_write_disposition
    }
}

/// Ask the scheduler to treat the persistent renderer worker like the
/// emulation thread's own interactive work. A raw-DPC batch can be joined at
/// its retirement deadline, so a worker demoted to an efficiency core turns
/// directly into emulation-thread blocking.
#[cfg(target_os = "macos")]
fn set_render_worker_qos_user_initiated() {
    // SAFETY: affects only the calling thread's scheduling class and retains
    // no pointer.
    let status = unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INITIATED, 0)
    };
    assert_eq!(
        status, 0,
        "pthread_set_qos_class_self_np(QOS_CLASS_USER_INITIATED) failed for fn64-rdp"
    );
}

#[cfg(feature = "render-test-support")]
thread_local! {
    static BEFORE_BLOCKING_RENDER_JOIN: RefCell<Option<Box<dyn FnOnce()>>> =
        const { RefCell::new(None) };
}

/// Run `hook` on this thread once the next blocking renderer join has
/// committed to waiting, immediately before its `recv`. Tests use it to
/// release a gated worker only after the emulation thread reached the join,
/// forcing the "worker unfinished at the join" interleaving.
#[cfg(feature = "render-test-support")]
pub(crate) fn set_before_blocking_render_join_hook(hook: impl FnOnce() + 'static) {
    BEFORE_BLOCKING_RENDER_JOIN.with(|cell| {
        // host-invariant: each test arms only one release hook per worker join.
        assert!(
            cell.replace(Some(Box::new(hook))).is_none(),
            "a blocking-join hook is already installed"
        );
    });
}

/// Remove an installed hook that no join consumed. Returns whether one was
/// installed.
#[cfg(feature = "render-test-support")]
pub(crate) fn clear_before_blocking_render_join_hook() -> bool {
    BEFORE_BLOCKING_RENDER_JOIN.with(|cell| cell.borrow_mut().take().is_some())
}

#[cfg(feature = "render-test-support")]
fn run_before_blocking_render_join_hook() {
    // `try_with`: a backend dropped during thread-local destruction joins
    // its in-flight worker after this slot may already be gone.
    if let Ok(Some(hook)) = BEFORE_BLOCKING_RENDER_JOIN.try_with(|cell| cell.borrow_mut().take()) {
        hook();
    }
}

impl Drop for ThreadedRenderBackend {
    fn drop(&mut self) {
        self.finish_in_flight_for_shutdown();
        let _ = self.command_tx.send(ThreadedRenderWorkerCommand::Shutdown);
        if let Some(worker) = self.worker.take() {
            if let Err(payload) = worker.join() {
                if !std::thread::panicking() {
                    std::panic::resume_unwind(payload);
                }
            }
        }
    }
}

pub(crate) enum RegisteredRenderBackend {
    Local(Box<dyn FullBackend>),
    Threaded(ThreadedRenderBackend),
}

impl RegisteredRenderBackend {
    /// See [`fn64_render::RawDpcBackend::renderer_state_format`]. Answers while
    /// the worker owns the backend too.
    #[cfg(feature = "recomp-rs")]
    pub(crate) fn state_format(&self) -> Option<u32> {
        match self {
            Self::Local(backend) => backend.renderer_state_format(),
            Self::Threaded(backend) => backend.state_format,
        }
    }

    /// See [`fn64_render::RawDpcBackend::renderer_state_check`]. Answers while
    /// the worker owns the backend too.
    #[cfg(feature = "dynamic-mapped-runtime")]
    pub(crate) fn state_check(&self) -> RendererStateCheck {
        match self {
            Self::Local(backend) => backend.renderer_state_check(),
            Self::Threaded(backend) => backend.state_check,
        }
    }

    /// Side-effect-free host-coherence peek. Returns `None` while the raw-DPC
    /// worker thread currently owns the backend (i.e. an async batch is in
    /// flight and has not been joined).
    pub(crate) fn try_save_coherence_snapshot(
        &self,
    ) -> Option<fn64_render::RendererSaveCoherenceSnapshot> {
        match self {
            Self::Local(backend) => Some(backend.save_coherence_snapshot()),
            Self::Threaded(backend) => backend
                .ready
                .as_deref()
                .map(|backend| backend.save_coherence_snapshot()),
        }
    }

    pub(crate) fn backend_mut(&mut self, operation: &'static str) -> &mut dyn FullBackend {
        match self {
            Self::Local(backend) => backend.as_mut(),
            Self::Threaded(backend) => backend.backend_mut(operation),
        }
    }

    pub(crate) fn try_backend_mut(&mut self) -> Option<&mut dyn FullBackend> {
        match self {
            Self::Local(backend) => Some(backend.as_mut()),
            Self::Threaded(backend) => backend
                .ready
                .as_deref_mut()
                .map(|backend| backend as &mut dyn FullBackend),
        }
    }

    pub(crate) fn backend(&self, operation: &'static str) -> &dyn FullBackend {
        match self {
            Self::Local(backend) => backend.as_ref(),
            Self::Threaded(backend) => backend
                .ready
                .as_deref()
                .map(|backend| backend as &dyn FullBackend)
                .unwrap_or_else(|| {
                    panic!(
                        "{operation}: renderer backend is owned by an outstanding raw-DPC worker"
                    )
                }),
        }
    }

    pub(crate) fn start_raw_dpc_task_batch(
        &mut self,
        bounds: Vec<fn64_render::BoundSubmittedRawDpc>,
        observe_worker: bool,
    ) -> Option<ThreadedRawDpcBatchExecution> {
        match self {
            Self::Local(backend) => {
                let result = crate::session_phase_census::timed(
                    crate::session_phase_census::Phase::Execute,
                    || backend.execute_raw_dpc_task_batch(bounds),
                );
                let mechanism = result
                    .as_ref()
                    .ok()
                    .and_then(|_| backend.take_raw_dpc_task_batch_execution_mechanism());
                Some(ThreadedRawDpcBatchExecution {
                    result,
                    worker_span: None,
                    mechanism,
                })
            }
            Self::Threaded(backend) => {
                backend.start_raw_dpc_task_batch(bounds, observe_worker);
                None
            }
        }
    }

    pub(crate) fn poll_raw_dpc_task_batch(
        &mut self,
        wait: bool,
    ) -> Option<ThreadedRawDpcBatchExecution> {
        match self {
            Self::Local(_) => None,
            Self::Threaded(backend) => backend.poll_raw_dpc_task_batch(wait),
        }
    }

    pub(crate) fn observe_non_rdp_write16(
        &mut self,
        write: fn64_render::NonRdpWrite16,
    ) -> fn64_render::NonRdpWrite16Disposition {
        match self {
            Self::Local(backend) => backend.observe_non_rdp_write16(write),
            Self::Threaded(backend) => backend.observe_non_rdp_write16(write),
        }
    }

    /// The presenter that scans out committed fields while a raw-DPC worker
    /// owns the backend. A local backend never has a worker.
    pub(crate) fn concurrent_vi_presenter(
        &self,
    ) -> Option<&dyn fn64_render::ConcurrentViPresenter> {
        match self {
            Self::Local(_) => None,
            Self::Threaded(backend) => backend.concurrent_vi_presenter.as_deref(),
        }
    }

    fn finish_worker_for_shutdown(&mut self) {
        if let Self::Threaded(backend) = self {
            backend.finish_in_flight_for_shutdown();
        }
    }
}

/// Packs this module's `const`-initialized thread-local `Cell` counters and
/// flags into a single `thread_local!` key. Android Bionic enforces a 128-key
/// process-wide `pthread_key_t` limit, and Rust's `aarch64-linux-android`
/// target allocates one `pthread_key_t` per `thread_local!` static.
struct LifecycleCells {
    next_presented_source_field_generation: Cell<u64>,
    next_presented_post_vi_field_generation: Cell<u64>,
    graphics_task_execution_policy: Cell<GraphicsTaskExecutionPolicy>,
    rdram_len: Cell<usize>,
    host_execution_probe_enabled: Cell<bool>,
    host_execution_phase_epoch: Cell<u64>,
    audio_rdram_len: Cell<usize>,
    audio_ucode_ns: Cell<u64>,
    audio_ucode_calls: Cell<u64>,
    audio_task_dump: Cell<AudioTaskDumpState>,
    audio_pcm_dumped: Cell<bool>,
    audio_output_stats: Cell<AudioOutputStats>,
    executor_ns: Cell<u64>,
    executor_calls: Cell<u64>,
    exec_mirror_ns: Cell<u64>,
    exec_mirror_calls: Cell<u64>,
    exec_resume_ns: Cell<u64>,
    exec_devtime_ns: Cell<u64>,
    exec_guard_suspend_ns: Cell<u64>,
    exec_guard_suspend_calls: Cell<u64>,
    exec_guard_device_ns: Cell<u64>,
    exec_guard_device_calls: Cell<u64>,
    resume_reconcile_ns: Cell<u64>,
    resume_reconcile_calls: Cell<u64>,
    resume_cop0_ns: Cell<u64>,
    resume_dispatch_ns: Cell<u64>,
    resume_dispatch_calls: Cell<u64>,
    resume_invalidate_ns: Cell<u64>,
    resume_exit_ns: Cell<u64>,
    resume_suspend_ns: Cell<u64>,
    resume_resolve_ns: Cell<u64>,
    resume_hostcall_ns: Cell<u64>,
    resume_hostcall_calls: Cell<u64>,
    suspended_ns: Cell<u64>,
    inside_run_one_step: Cell<bool>,
    vi_present_in_executor_calls: Cell<u64>,
    vi_present_outside_executor_calls: Cell<u64>,
    gfx_ns: Cell<u64>,
    gfx_calls: Cell<u64>,
    gfx_lle_ns: Cell<u64>,
    gfx_lle_calls: Cell<u64>,
    gfx_lle_rsp_ns: Cell<u64>,
    gfx_lle_rdp_ns: Cell<u64>,
    render_join_wait_ns: Cell<u64>,
    render_join_waits: Cell<u64>,
    render_join_wait_later_graphics_ns: Cell<u64>,
    render_join_later_graphics_waits: Cell<u64>,
    render_join_wait_dmem_dependency_ns: Cell<u64>,
    render_join_dmem_dependency_waits: Cell<u64>,
    render_join_wait_later_graphics_and_dmem_dependency_ns: Cell<u64>,
    render_join_later_graphics_and_dmem_dependency_waits: Cell<u64>,
    render_join_wait_rdp_deadline_ns: Cell<u64>,
    render_join_rdp_deadline_waits: Cell<u64>,
    render_join_wait_max_ns: Cell<u64>,
    audio_dispatch_ns: Cell<u64>,
    audio_dispatch_calls: Cell<u64>,
    vi_present_ns: Cell<u64>,
    vi_present_calls: Cell<u64>,
    audio_lle_ns: Cell<u64>,
    audio_lle_calls: Cell<u64>,
    audio_lle_rsp_ns: Cell<u64>,
    rdp_deadline_stalls: Cell<u64>,
    rdp_deadline_stall_ns: Cell<u64>,
    vi_join_skips: Cell<u64>,
    vi_concurrent_presents: Cell<u64>,
    record_pumps: Cell<bool>,
    rsp_segments: Cell<RspSegments>,
    nested_stage_ns: Cell<u64>,
    native_image_ns: Cell<u64>,
    rsp_image_ns: Cell<u64>,
    #[cfg(all(test, feature = "recomp-rs"))]
    image_checks: Cell<u64>,
    audio_guest_rate: Cell<u32>,
    audio_sample_period: Cell<Option<fn64_runtime::device::AiSamplePeriod>>,
    audio_idle_since_cycle: Cell<Option<u64>>,
    audio_idle_cycle_remainder: Cell<u128>,
    audio_ucode_fn: Cell<Option<AudioUcodeFn>>,
}

impl LifecycleCells {
    const fn new() -> Self {
        Self {
            next_presented_source_field_generation: Cell::new(0),
            next_presented_post_vi_field_generation: Cell::new(0),
            graphics_task_execution_policy: Cell::new(GraphicsTaskExecutionPolicy::HleOptimized),
            rdram_len: Cell::new(0),
            host_execution_probe_enabled: Cell::new(false),
            host_execution_phase_epoch: Cell::new(0),
            audio_rdram_len: Cell::new(0),
            audio_ucode_ns: Cell::new(0),
            audio_ucode_calls: Cell::new(0),
            audio_task_dump: Cell::new(AudioTaskDumpState {
                seen: 0,
                dumped: false,
            }),
            audio_pcm_dumped: Cell::new(false),
            audio_output_stats: Cell::new(AudioOutputStats::new()),
            executor_ns: Cell::new(0),
            executor_calls: Cell::new(0),
            exec_mirror_ns: Cell::new(0),
            exec_mirror_calls: Cell::new(0),
            exec_resume_ns: Cell::new(0),
            exec_devtime_ns: Cell::new(0),
            exec_guard_suspend_ns: Cell::new(0),
            exec_guard_suspend_calls: Cell::new(0),
            exec_guard_device_ns: Cell::new(0),
            exec_guard_device_calls: Cell::new(0),
            resume_reconcile_ns: Cell::new(0),
            resume_reconcile_calls: Cell::new(0),
            resume_cop0_ns: Cell::new(0),
            resume_dispatch_ns: Cell::new(0),
            resume_dispatch_calls: Cell::new(0),
            resume_invalidate_ns: Cell::new(0),
            resume_exit_ns: Cell::new(0),
            resume_suspend_ns: Cell::new(0),
            resume_resolve_ns: Cell::new(0),
            resume_hostcall_ns: Cell::new(0),
            resume_hostcall_calls: Cell::new(0),
            suspended_ns: Cell::new(0),
            inside_run_one_step: Cell::new(false),
            vi_present_in_executor_calls: Cell::new(0),
            vi_present_outside_executor_calls: Cell::new(0),
            gfx_ns: Cell::new(0),
            gfx_calls: Cell::new(0),
            gfx_lle_ns: Cell::new(0),
            gfx_lle_calls: Cell::new(0),
            gfx_lle_rsp_ns: Cell::new(0),
            gfx_lle_rdp_ns: Cell::new(0),
            render_join_wait_ns: Cell::new(0),
            render_join_waits: Cell::new(0),
            render_join_wait_later_graphics_ns: Cell::new(0),
            render_join_later_graphics_waits: Cell::new(0),
            render_join_wait_dmem_dependency_ns: Cell::new(0),
            render_join_dmem_dependency_waits: Cell::new(0),
            render_join_wait_later_graphics_and_dmem_dependency_ns: Cell::new(0),
            render_join_later_graphics_and_dmem_dependency_waits: Cell::new(0),
            render_join_wait_rdp_deadline_ns: Cell::new(0),
            render_join_rdp_deadline_waits: Cell::new(0),
            render_join_wait_max_ns: Cell::new(0),
            audio_dispatch_ns: Cell::new(0),
            audio_dispatch_calls: Cell::new(0),
            vi_present_ns: Cell::new(0),
            vi_present_calls: Cell::new(0),
            audio_lle_ns: Cell::new(0),
            audio_lle_calls: Cell::new(0),
            audio_lle_rsp_ns: Cell::new(0),
            rdp_deadline_stalls: Cell::new(0),
            rdp_deadline_stall_ns: Cell::new(0),
            vi_join_skips: Cell::new(0),
            vi_concurrent_presents: Cell::new(0),
            record_pumps: Cell::new(false),
            rsp_segments: Cell::new(RspSegments::ZERO),
            nested_stage_ns: Cell::new(0),
            native_image_ns: Cell::new(0),
            rsp_image_ns: Cell::new(0),
            #[cfg(all(test, feature = "recomp-rs"))]
            image_checks: Cell::new(0),
            audio_guest_rate: Cell::new(0),
            audio_sample_period: Cell::new(None),
            audio_idle_since_cycle: Cell::new(None),
            audio_idle_cycle_remainder: Cell::new(0),
            audio_ucode_fn: Cell::new(None),
        }
    }
}

/// Separate lazy-initialized env-driven diagnostic flags so `LIFECYCLE_CELLS`
/// stays `const`-initialized with zero lazy-init check overhead on hot paths.
struct LifecycleEnvFlags {
    audio_ucode_timing: Cell<bool>,
    phase_timing: Cell<bool>,
    executor_split: Cell<bool>,
    resume_split: Cell<bool>,
}

impl LifecycleEnvFlags {
    fn new() -> Self {
        Self {
            audio_ucode_timing: Cell::new(crate::diag_env::diag_env_present("FN64_AUDIO_UCODE_TIMING")),
            phase_timing: Cell::new(crate::diag_env::diag_env_present("FN64_PHASE_TIMING")),
            executor_split: Cell::new(crate::diag_env::diag_env_present("FN64_EXECUTOR_SPLIT")),
            resume_split: Cell::new(crate::diag_env::diag_env_present("FN64_RESUME_SPLIT")),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct LifecycleCell<T: Copy + 'static>(fn(&LifecycleCells) -> &Cell<T>);

#[allow(dead_code)]
impl<T: Copy + 'static> LifecycleCell<T> {
    #[inline]
    pub(crate) fn get(&self) -> T {
        LIFECYCLE_CELLS.with(|cells| (self.0)(cells).get())
    }

    #[inline]
    pub(crate) fn set(&self, value: T) {
        LIFECYCLE_CELLS.with(|cells| (self.0)(cells).set(value));
    }

    #[inline]
    pub(crate) fn replace(&self, value: T) -> T {
        LIFECYCLE_CELLS.with(|cells| (self.0)(cells).replace(value))
    }

    #[inline]
    pub(crate) fn with<R>(&self, f: impl FnOnce(&Cell<T>) -> R) -> R {
        LIFECYCLE_CELLS.with(|cells| f((self.0)(cells)))
    }
}

#[derive(Clone, Copy)]
pub(crate) struct LifecycleEnvFlag(fn(&LifecycleEnvFlags) -> &Cell<bool>);

#[allow(dead_code)]
impl LifecycleEnvFlag {
    #[inline]
    pub(crate) fn get(&self) -> bool {
        LIFECYCLE_ENV_FLAGS.with(|flags| (self.0)(flags).get())
    }

    #[inline]
    pub(crate) fn set(&self, value: bool) {
        LIFECYCLE_ENV_FLAGS.with(|flags| (self.0)(flags).set(value));
    }

    #[inline]
    pub(crate) fn with<R>(&self, f: impl FnOnce(&Cell<bool>) -> R) -> R {
        LIFECYCLE_ENV_FLAGS.with(|flags| f((self.0)(flags)))
    }
}

thread_local! {
    static LIFECYCLE_CELLS: LifecycleCells = const { LifecycleCells::new() };
    static LIFECYCLE_ENV_FLAGS: LifecycleEnvFlags = LifecycleEnvFlags::new();
}

pub(crate) static NEXT_PRESENTED_SOURCE_FIELD_GENERATION: LifecycleCell<u64> =
    LifecycleCell(|c| &c.next_presented_source_field_generation);
pub(crate) static NEXT_PRESENTED_POST_VI_FIELD_GENERATION: LifecycleCell<u64> =
    LifecycleCell(|c| &c.next_presented_post_vi_field_generation);
/// Graphics microcode execution is a host policy, not a renderer
/// capability guess. Compatibility callers retain the optimized default;
/// accuracy/release harnesses opt into LLE at registration.
static GRAPHICS_TASK_EXECUTION_POLICY: LifecycleCell<GraphicsTaskExecutionPolicy> =
    LifecycleCell(|c| &c.graphics_task_execution_policy);
/// The rdram buffer length the registered backend should treat as
/// valid, set once by `set_render_backend`'s caller. Needed because
/// `osSpTaskYielded_recomp` only receives a raw `*mut u8` (matching
/// generated code's own `RECOMP_FUNC` signature), not a length --
/// exactly the reason `fn64_runtime::Rdram` exists as an owned buffer
/// with a known size elsewhere in this crate; this mirrors that same
/// length knowledge for the one raw-pointer call site that needs it.
pub(crate) static RDRAM_LEN: LifecycleCell<usize> = LifecycleCell(|c| &c.rdram_len);
static HOST_EXECUTION_PROBE_ENABLED: LifecycleCell<bool> =
    LifecycleCell(|c| &c.host_execution_probe_enabled);
/// Incremented whenever registered backends are torn down so a stale
/// [`HostExecutionPhaseGuard`] dropped after session teardown or process
/// exit neither panics nor clobbers the next session's active phase.
static HOST_EXECUTION_PHASE_EPOCH: LifecycleCell<u64> =
    LifecycleCell(|c| &c.host_execution_phase_epoch);
/// The rdram buffer length the registered audio backend should treat
/// as valid, set once by `set_audio_backend`'s caller. Mirrors
/// `RDRAM_LEN`'s role for the render seam.
pub(crate) static AUDIO_RDRAM_LEN: LifecycleCell<usize> = LifecycleCell(|c| &c.audio_rdram_len);
/// Perf profiling: when true (env `FN64_AUDIO_UCODE_TIMING`), the M_AUDTASK
/// dispatch times each recompiled-ucode call and accumulates total ns +
/// call count for a caller to read via `audio_ucode_timing()`.
pub(crate) static AUDIO_UCODE_TIMING: LifecycleEnvFlag =
    LifecycleEnvFlag(|f| &f.audio_ucode_timing);
pub(crate) static AUDIO_UCODE_NS: LifecycleCell<u64> = LifecycleCell(|c| &c.audio_ucode_ns);
pub(crate) static AUDIO_UCODE_CALLS: LifecycleCell<u64> = LifecycleCell(|c| &c.audio_ucode_calls);
pub(crate) static AUDIO_TASK_DUMP: LifecycleCell<AudioTaskDumpState> =
    LifecycleCell(|c| &c.audio_task_dump);
pub(crate) static AUDIO_PCM_DUMPED: LifecycleCell<bool> = LifecycleCell(|c| &c.audio_pcm_dumped);
pub(crate) static AUDIO_OUTPUT_STATS: LifecycleCell<AudioOutputStats> =
    LifecycleCell(|c| &c.audio_output_stats);
/// Coarse wall-time attribution for the rs-lane OoT performance harness.
/// Kept behind an environment flag (`FN64_PHASE_TIMING`) so ordinary execution
/// pays no `Instant::now` cost at task or executor boundaries.
pub(crate) static PHASE_TIMING: LifecycleEnvFlag = LifecycleEnvFlag(|f| &f.phase_timing);
pub(crate) static EXECUTOR_NS: LifecycleCell<u64> = LifecycleCell(|c| &c.executor_ns);
pub(crate) static EXECUTOR_CALLS: LifecycleCell<u64> = LifecycleCell(|c| &c.executor_calls);
/// Split `EXECUTOR_NS` into named phases inside `host::run_one_step`, gated
/// separately by `FN64_EXECUTOR_SPLIT` so its perturbation is measurable.
pub(crate) static EXECUTOR_SPLIT: LifecycleEnvFlag = LifecycleEnvFlag(|f| &f.executor_split);
/// `mirror_guest_running_thread` -- the scheduler-selection journal boundary.
pub(crate) static EXEC_MIRROR_NS: LifecycleCell<u64> = LifecycleCell(|c| &c.exec_mirror_ns);
pub(crate) static EXEC_MIRROR_CALLS: LifecycleCell<u64> = LifecycleCell(|c| &c.exec_mirror_calls);
/// `Executor::run_one_step` inclusive of scheduler pick, coroutine resume, and yield handling.
pub(crate) static EXEC_RESUME_NS: LifecycleCell<u64> = LifecycleCell(|c| &c.exec_resume_ns);
/// `crate::pi::advance_device_time(now)` inclusive.
pub(crate) static EXEC_DEVTIME_NS: LifecycleCell<u64> = LifecycleCell(|c| &c.exec_devtime_ns);
/// `checkpoint_catalog_host_transaction_before_suspend` (nested inside `EXEC_RESUME_NS`).
pub(crate) static EXEC_GUARD_SUSPEND_NS: LifecycleCell<u64> =
    LifecycleCell(|c| &c.exec_guard_suspend_ns);
pub(crate) static EXEC_GUARD_SUSPEND_CALLS: LifecycleCell<u64> =
    LifecycleCell(|c| &c.exec_guard_suspend_calls);
/// `process_live_executable_writes_from_host` (nested inside `EXEC_DEVTIME_NS`).
pub(crate) static EXEC_GUARD_DEVICE_NS: LifecycleCell<u64> =
    LifecycleCell(|c| &c.exec_guard_device_ns);
pub(crate) static EXEC_GUARD_DEVICE_CALLS: LifecycleCell<u64> =
    LifecycleCell(|c| &c.exec_guard_device_calls);
/// Third-level per-step resume split gated by `FN64_RESUME_SPLIT`.
pub(crate) static RESUME_SPLIT: LifecycleEnvFlag = LifecycleEnvFlag(|f| &f.resume_split);
pub(crate) static RESUME_RECONCILE_NS: LifecycleCell<u64> =
    LifecycleCell(|c| &c.resume_reconcile_ns);
pub(crate) static RESUME_RECONCILE_CALLS: LifecycleCell<u64> =
    LifecycleCell(|c| &c.resume_reconcile_calls);
pub(crate) static RESUME_COP0_NS: LifecycleCell<u64> = LifecycleCell(|c| &c.resume_cop0_ns);
pub(crate) static RESUME_DISPATCH_NS: LifecycleCell<u64> = LifecycleCell(|c| &c.resume_dispatch_ns);
pub(crate) static RESUME_DISPATCH_CALLS: LifecycleCell<u64> =
    LifecycleCell(|c| &c.resume_dispatch_calls);
pub(crate) static RESUME_INVALIDATE_NS: LifecycleCell<u64> =
    LifecycleCell(|c| &c.resume_invalidate_ns);
pub(crate) static RESUME_EXIT_NS: LifecycleCell<u64> = LifecycleCell(|c| &c.resume_exit_ns);
pub(crate) static RESUME_SUSPEND_NS: LifecycleCell<u64> = LifecycleCell(|c| &c.resume_suspend_ns);
pub(crate) static RESUME_RESOLVE_NS: LifecycleCell<u64> = LifecycleCell(|c| &c.resume_resolve_ns);
pub(crate) static RESUME_HOSTCALL_NS: LifecycleCell<u64> = LifecycleCell(|c| &c.resume_hostcall_ns);
pub(crate) static RESUME_HOSTCALL_CALLS: LifecycleCell<u64> =
    LifecycleCell(|c| &c.resume_hostcall_calls);
/// Nanoseconds this thread has spent parked inside `suspend_active_coroutine`.
pub(crate) static SUSPENDED_NS: LifecycleCell<u64> = LifecycleCell(|c| &c.suspended_ns);
/// True for exactly the dynamic extent of `host::run_one_step`'s body.
pub(crate) static INSIDE_RUN_ONE_STEP: LifecycleCell<bool> =
    LifecycleCell(|c| &c.inside_run_one_step);
/// Presentations observed with `INSIDE_RUN_ONE_STEP` set (expected zero).
pub(crate) static VI_PRESENT_IN_EXECUTOR_CALLS: LifecycleCell<u64> =
    LifecycleCell(|c| &c.vi_present_in_executor_calls);
/// Presentations observed outside `run_one_step` (harness-driven).
pub(crate) static VI_PRESENT_OUTSIDE_EXECUTOR_CALLS: LifecycleCell<u64> =
    LifecycleCell(|c| &c.vi_present_outside_executor_calls);
pub(crate) static GFX_NS: LifecycleCell<u64> = LifecycleCell(|c| &c.gfx_ns);
pub(crate) static GFX_CALLS: LifecycleCell<u64> = LifecycleCell(|c| &c.gfx_calls);
pub(crate) static GFX_LLE_NS: LifecycleCell<u64> = LifecycleCell(|c| &c.gfx_lle_ns);
pub(crate) static GFX_LLE_CALLS: LifecycleCell<u64> = LifecycleCell(|c| &c.gfx_lle_calls);
pub(crate) static GFX_LLE_RSP_NS: LifecycleCell<u64> = LifecycleCell(|c| &c.gfx_lle_rsp_ns);
pub(crate) static GFX_LLE_RDP_NS: LifecycleCell<u64> = LifecycleCell(|c| &c.gfx_lle_rdp_ns);
/// Wall time the guest executor spends blocked joining an overlapped RDP
/// worker for a non-VI dependency. Nested inside `resume_hostcall_ns`.
pub(crate) static RENDER_JOIN_WAIT_NS: LifecycleCell<u64> =
    LifecycleCell(|c| &c.render_join_wait_ns);
pub(crate) static RENDER_JOIN_WAITS: LifecycleCell<u64> = LifecycleCell(|c| &c.render_join_waits);
pub(crate) static RENDER_JOIN_WAIT_LATER_GRAPHICS_NS: LifecycleCell<u64> =
    LifecycleCell(|c| &c.render_join_wait_later_graphics_ns);
pub(crate) static RENDER_JOIN_LATER_GRAPHICS_WAITS: LifecycleCell<u64> =
    LifecycleCell(|c| &c.render_join_later_graphics_waits);
pub(crate) static RENDER_JOIN_WAIT_DMEM_DEPENDENCY_NS: LifecycleCell<u64> =
    LifecycleCell(|c| &c.render_join_wait_dmem_dependency_ns);
pub(crate) static RENDER_JOIN_DMEM_DEPENDENCY_WAITS: LifecycleCell<u64> =
    LifecycleCell(|c| &c.render_join_dmem_dependency_waits);
pub(crate) static RENDER_JOIN_WAIT_LATER_GRAPHICS_AND_DMEM_DEPENDENCY_NS: LifecycleCell<u64> =
    LifecycleCell(|c| &c.render_join_wait_later_graphics_and_dmem_dependency_ns);
pub(crate) static RENDER_JOIN_LATER_GRAPHICS_AND_DMEM_DEPENDENCY_WAITS: LifecycleCell<u64> =
    LifecycleCell(|c| &c.render_join_later_graphics_and_dmem_dependency_waits);
/// Blocking joins at a batch's retirement deadline (outside `executor_ns`).
pub(crate) static RENDER_JOIN_WAIT_RDP_DEADLINE_NS: LifecycleCell<u64> =
    LifecycleCell(|c| &c.render_join_wait_rdp_deadline_ns);
pub(crate) static RENDER_JOIN_RDP_DEADLINE_WAITS: LifecycleCell<u64> =
    LifecycleCell(|c| &c.render_join_rdp_deadline_waits);
/// Maximum non-VI join wait since the last phase-timing snapshot.
pub(crate) static RENDER_JOIN_WAIT_MAX_NS: LifecycleCell<u64> =
    LifecycleCell(|c| &c.render_join_wait_max_ns);
pub(crate) static AUDIO_DISPATCH_NS: LifecycleCell<u64> = LifecycleCell(|c| &c.audio_dispatch_ns);
pub(crate) static AUDIO_DISPATCH_CALLS: LifecycleCell<u64> =
    LifecycleCell(|c| &c.audio_dispatch_calls);
/// VI retrace presentation (`present_render_backend` -> `RenderBackend::present`).
pub(crate) static VI_PRESENT_NS: LifecycleCell<u64> = LifecycleCell(|c| &c.vi_present_ns);
pub(crate) static VI_PRESENT_CALLS: LifecycleCell<u64> = LifecycleCell(|c| &c.vi_present_calls);
/// Non-graphics LLE (the audio ucode under `LleAccuracy`).
pub(crate) static AUDIO_LLE_NS: LifecycleCell<u64> = LifecycleCell(|c| &c.audio_lle_ns);
pub(crate) static AUDIO_LLE_CALLS: LifecycleCell<u64> = LifecycleCell(|c| &c.audio_lle_calls);
pub(crate) static AUDIO_LLE_RSP_NS: LifecycleCell<u64> = LifecycleCell(|c| &c.audio_lle_rsp_ns);
/// Blocking joins forced by a retirement deadline, and the host time they
/// waited. Per emulation thread, reset on session teardown.
static RDP_DEADLINE_STALLS: LifecycleCell<u64> = LifecycleCell(|c| &c.rdp_deadline_stalls);
static RDP_DEADLINE_STALL_NS: LifecycleCell<u64> = LifecycleCell(|c| &c.rdp_deadline_stall_ns);
/// VI retraces that kept the previous field because a raw-DPC batch was still
/// before its retirement deadline and the backend offered no concurrent
/// presenter (or declined its delivery stage). Monotonic within a session.
static VI_JOIN_SKIPS: LifecycleCell<u64> = LifecycleCell(|c| &c.vi_join_skips);
/// VI retraces that scanned out committed RDRAM through the backend's
/// concurrent presenter while a raw-DPC batch was before its retirement
/// deadline. Monotonic within a session.
static VI_CONCURRENT_PRESENTS: LifecycleCell<u64> = LifecycleCell(|c| &c.vi_concurrent_presents);
static RECORD_PUMPS: LifecycleCell<bool> = LifecycleCell(|c| &c.record_pumps);
static RSP_SEGMENTS: LifecycleCell<RspSegments> = LifecycleCell(|c| &c.rsp_segments);
static NESTED_STAGE_NS: LifecycleCell<u64> = LifecycleCell(|c| &c.nested_stage_ns);
pub(crate) static NATIVE_IMAGE_NS: LifecycleCell<u64> = LifecycleCell(|c| &c.native_image_ns);
static RSP_IMAGE_NS: LifecycleCell<u64> = LifecycleCell(|c| &c.rsp_image_ns);
#[cfg(all(test, feature = "recomp-rs"))]
pub(crate) static IMAGE_CHECKS: LifecycleCell<u64> = LifecycleCell(|c| &c.image_checks);
/// The floored AI DAC rate last forwarded by `notify_audio_sample_period`
/// (0 = the game has not set a frequency yet). Exact resampling authority
/// stays in the backend's typed period.
pub(crate) static AUDIO_GUEST_RATE: LifecycleCell<u32> = LifecycleCell(|c| &c.audio_guest_rate);
/// Exact AI DAC sample period last forwarded by `notify_audio_sample_period`,
/// used to translate AI-idle master cycles into exact silence frames without
/// rounding drift.
static AUDIO_SAMPLE_PERIOD: LifecycleCell<Option<fn64_runtime::device::AiSamplePeriod>> =
    LifecycleCell(|c| &c.audio_sample_period);
/// Emulated master cycle at which the AI FIFO last drained idle (host-only
/// pacing state; never affects guest-visible AI registers or digests).
static AUDIO_IDLE_SINCE_CYCLE: LifecycleCell<Option<u64>> =
    LifecycleCell(|c| &c.audio_idle_since_cycle);
/// Exact sub-frame remainder (`numerator mod (CPU_CLOCK_HZ * dacrate_plus_one)`)
/// carried across AI-idle silence flushes so multi-field pauses stay frame-exact.
static AUDIO_IDLE_CYCLE_REMAINDER: LifecycleCell<u128> =
    LifecycleCell(|c| &c.audio_idle_cycle_remainder);
/// The out-of-tree translated audio ucode paired atomically with the
/// installed ROM's `Translated` policy. All other policies own `None`.
static AUDIO_UCODE_FN: LifecycleCell<Option<AudioUcodeFn>> = LifecycleCell(|c| &c.audio_ucode_fn);

thread_local! {
    /// The single registered graphics backend, if the shell/harness has
    /// called `set_render_backend`. `RefCell` (not `Cell`, unlike
    /// `AUDIO_UCODE_FN`) because a `Box<dyn FullBackend>` is not `Copy`
    /// and needs `&mut` access across calls to drive its own internal
    /// state (`create`/`process_task`/`present`).
    pub(crate) static RENDER_BACKEND: RefCell<Option<RegisteredRenderBackend>> = const { RefCell::new(None) };
    pub(crate) static PENDING_PRESENTED_SOURCE_FIELD: RefCell<Option<crate::vi::PresentedSourceFieldDelivery>> = const { RefCell::new(None) };
    pub(crate) static PENDING_PRESENTED_POST_VI_FIELD: RefCell<Option<crate::vi::PresentedPostViFieldDelivery>> = const { RefCell::new(None) };
    /// The ABI-owned half of the T4 production raw-DPC session pair, present
    /// only when the registered `RENDER_BACKEND` was constructed alongside
    /// one (`fn64_render::new_raw_dpc_roles`) and the caller registered it
    /// through `set_raw_dpc_session`. `fn64-abi` never constructs this
    /// itself and never names the concrete backend type that produced it
    /// (`RawDpcAbiSession` is a `fn64-render` type, not a backend-crate
    /// type) -- doing so would break the backend-agnostic dependency rule
    /// `docs/DECOUPLING.md` states for this crate. Its presence is exactly
    /// what selects the plan/execute/publish production routing in
    /// `task_dispatch::dispatch_dpc_submission`/`dispatch_captured_raw_rdp`
    /// over the legacy atomic `process_rdp_commands` path; `None` (no
    /// session registered, e.g. `Rt64Backend`) always keeps the legacy path.
    pub(crate) static RAW_DPC_SESSION: RefCell<Option<fn64_render::RawDpcAbiSession>> =
        const { RefCell::new(None) };
    /// The most recent `RenderBackend::process_task` error, if any,
    /// stringified -- a harness/test observability hook (see
    /// `GFX_RENDER_NOTE`'s doc comment for why this isn't surfaced as a
    /// MIPS-side fault instead).
    pub(crate) static RENDER_LAST_ERROR: RefCell<Option<String>> = const { RefCell::new(None) };
    /// The scheduler owns only this opaque token and immutable task identity;
    /// renderer-local stacks/state remain behind `RenderBackend`.
    pub(crate) static HLE_RENDER_CONTINUATION: RefCell<Option<HleRenderContinuation>> = const { RefCell::new(None) };
    /// One graphics RSP task whose immutable raw-DPC batch is executing on
    /// the renderer worker. The emulation thread remains the sole owner of
    /// guest memory, DPC publication, and interrupt scheduling.
    pub(crate) static ASYNC_LLE_RENDER_CONTINUATION: RefCell<Option<ScheduledRawDpcTaskBatch>> = const { RefCell::new(None) };
    /// Reused full-RDRAM raw-DPC transaction image. Dispatch overwrites the
    /// physical prefix and complete command suffix before renderer admission.
    pub(crate) static RAW_DPC_STAGING_SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    /// The single registered audio backend, if the shell/harness has called
    /// `set_audio_backend`. Finished samples enter it at
    /// `osAiSetNextBuffer_recomp`, the real AI DMA boundary.
    pub(crate) static AUDIO_BACKEND: RefCell<Option<Box<dyn AudioBackend>>> = const { RefCell::new(None) };
    /// The most recent `AudioBackend::queue_samples` error, if any,
    /// stringified. Mirrors `RENDER_LAST_ERROR`.
    pub(crate) static AUDIO_LAST_ERROR: RefCell<Option<String>> = const { RefCell::new(None) };
    pub(crate) static AUDIO_PCM_STREAM_DUMP: RefCell<Option<AudioStreamDump>> = const { RefCell::new(None) };
    pub(crate) static AUDIO_DIGEST_CAPTURE: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
    /// Reused guest-order PCM decode storage. AI DMA delivery is synchronous,
    /// so no backend can retain this slice after `queue_samples` returns.
    pub(crate) static AUDIO_SAMPLE_SCRATCH: RefCell<Vec<i16>> = const { RefCell::new(Vec::new()) };
}

#[derive(Clone, Copy, Default)]
struct WorkerPhaseTotals {
    wall_ns: u64,
    cpu_ns: u64,
    missing_cpu_batches: u64,
    batches: u64,
}

impl WorkerPhaseTotals {
    fn record(&mut self, span: crate::render_observation::RenderWorkerSpan) {
        self.wall_ns += span.finished_at.duration_since(span.started_at).as_nanos() as u64;
        if let Some(cpu) = span.cpu_time {
            self.cpu_ns += cpu.as_nanos() as u64;
        } else {
            self.missing_cpu_batches += 1;
        }
        self.batches += 1;
    }
}

thread_local! {
    // Each emulation thread shares its own cumulative receipt with its worker.
    static WORKER_PHASE_TOTALS: std::sync::Arc<std::sync::Mutex<WorkerPhaseTotals>> =
        Default::default();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HleRenderContinuationPhase {
    Running,
    Suspended,
}

/// RCP cycles one chunk of a high-level graphics task takes; the first also
/// takes its rspboot's. A model choice, see "Chunks of a high-level graphics
/// task" in docs/HARDWARE-AMBIGUITY.md.
const HLE_CHUNK_RSP_CYCLES: u64 = 1;

#[derive(Debug)]
pub(crate) struct HleRenderContinuation {
    pub(crate) phase: HleRenderContinuationPhase,
    pub(crate) token: fn64_render::RenderTaskContinuation,
    pub(crate) task_addr: RdramAddr,
    pub(crate) task: OsTaskHeader,
    pub(crate) rdram: usize,
    pub(crate) output_addr: u32,
    pub(crate) dp_full_sync: fn64_render::DpFullSyncStatus,
    pub(crate) dp_full_sync_scheduled: bool,
    /// RCP cycles the last committed chunk takes.
    pub(crate) completion_latency: u64,
    /// Issue clock only: when that chunk ends and the next one starts.
    pub(crate) next_chunk_at: u64,
    /// Master cycle before which the started task's microcode cannot end.
    pub(crate) microcode_ends_at: u64,
    pub(crate) rspboot_state: Option<fn64_audio::rsp::runtime::RspMachineState>,
    pub(crate) admission_generation: RspTaskAdmissionGeneration,
    pub(crate) guest_task_observation:
        Option<crate::render_observation::PendingGuestTaskObservation>,
}

fn guest_task_outcome_from_sp_status(status: u32) -> crate::GuestTaskOutcome {
    if status & fn64_runtime::SP_STATUS_YIELDED == 0 {
        crate::GuestTaskOutcome::Completed
    } else {
        crate::GuestTaskOutcome::Yielded
    }
}

pub(super) fn complete_emulation_thread_guest_task(
    observation: Option<crate::render_observation::PendingGuestTaskObservation>,
    rsp_dispatch_lane: crate::GuestRspDispatchLane,
    rdp_execution: crate::GuestTaskRdpExecution,
    outcome: crate::GuestTaskOutcome,
) {
    if let Some(observation) = observation {
        crate::render_observation::record_completed_guest_task(observation.complete(
            outcome,
            crate::emulated_now(),
            rsp_dispatch_lane,
            rdp_execution,
            crate::GuestTaskQueueIdentity::NotApplicable,
            crate::RenderBatchHostThread::Emulation,
            None,
        ));
    }
}

pub(crate) fn merge_dp_full_sync(
    prior: fn64_render::DpFullSyncStatus,
    next: fn64_render::DpFullSyncStatus,
    operation: &'static str,
) -> fn64_render::DpFullSyncStatus {
    match (prior, next) {
        (_, fn64_render::DpFullSyncStatus::Unidentified) => {
            panic!("{operation}: resumable renderer chunk did not identify DP FullSync state")
        }
        (fn64_render::DpFullSyncStatus::Reached, _)
        | (_, fn64_render::DpFullSyncStatus::Reached) => fn64_render::DpFullSyncStatus::Reached,
        _ => fn64_render::DpFullSyncStatus::NotReached,
    }
}

pub(crate) fn retain_running_hle_continuation(
    mut pending: HleRenderContinuation,
    result: RenderChunkDispatchResult,
    operation: &'static str,
) {
    let fn64_render::RenderTaskChunkStatus::Continue(token) = result.status else {
        panic!("{operation}: internal continuation retention requires Continue")
    };
    assert_eq!(
        result.chunking,
        fn64_render::RenderTaskChunking::Resumable,
        "{operation}: atomic backend returned a resumable continuation"
    );
    pending.token = token;
    pending.phase = HleRenderContinuationPhase::Running;
    pending.next_chunk_at = with_host(|host| host.device_fabric.now().get()).saturating_add(
        fn64_audio::rsp::rsp_cycles_to_master(pending.completion_latency),
    );
    pending.dp_full_sync = merge_dp_full_sync(pending.dp_full_sync, result.dp_full_sync, operation);
    HLE_RENDER_CONTINUATION.with(|cell| {
        assert!(
            cell.borrow().is_none(),
            "{operation}: renderer continuation ownership is already occupied"
        );
        cell.replace(Some(pending));
    });
}

/// Advance at most one committed HLE renderer chunk at a host scheduling
/// boundary. Returning to the host after each `Continue` is what gives guest
/// code a real interval in which to issue SIG0.
///
/// Block clock only. The issue clock runs each chunk at its own deadline.
pub(crate) fn advance_hle_render_task() {
    crate::guest_crash::panic_on_crash(try_advance_hle_render_task());
}

pub(crate) fn try_advance_hle_render_task() -> Result<(), crate::GuestCrashReport> {
    try_advance_lle_poll()?;
    step_hle_render_chunk();
    Ok(())
}

/// The RCP cycles the last chunk of a task takes: its own, and whatever is left
/// of the microcode floor. `rsp_cycles_to_master` of the result is the first
/// representable wait that reaches the floor.
fn last_hle_chunk_rsp_cycles(microcode_ends_at: u64) -> u64 {
    let left = microcode_ends_at.saturating_sub(with_host(|host| host.device_fabric.now().get()));
    (left.saturating_sub(1) * 2 / 3 + 1).max(HLE_CHUNK_RSP_CYCLES)
}

/// When the running HLE task's next chunk starts, on the issue clock.
pub(crate) fn next_hle_chunk_at() -> Option<u64> {
    HLE_RENDER_CONTINUATION.with(|cell| {
        cell.borrow()
            .as_ref()
            .filter(|pending| pending.phase == HleRenderContinuationPhase::Running)
            .map(|pending| pending.next_chunk_at)
    })
}

pub(crate) fn step_hle_render_chunk() {
    // Exact interleaving: a raw-DPC worker may complete immediately before or
    // immediately after this generic host boundary. Neither case consumes its
    // result here; VI visibility or a later graphics/DMEM dependency joins it,
    // so wall readiness cannot select the guest-visible DP completion cycle.
    let Some(mut pending) = HLE_RENDER_CONTINUATION.with(|cell| cell.borrow_mut().take()) else {
        return;
    };
    if pending.phase == HleRenderContinuationPhase::Suspended {
        HLE_RENDER_CONTINUATION.with(|cell| cell.replace(Some(pending)));
        return;
    }

    // Interleaving closed here: renderer chunk A has committed and returned
    // its owned continuation; guest CPU execution may then set SIG0 before
    // host boundary B. B must observe SIG0 before consuming the token, or the
    // next chunk would run past the sole representable yield boundary.
    if crate::pi::live_sp_status() & fn64_runtime::SP_STATUS_YIELD != 0 {
        pending.phase = HleRenderContinuationPhase::Suspended;
        // The issue clock already spent the last chunk's cycles on the way here.
        let completion_latency = if crate::pi::issue_clock() {
            HLE_CHUNK_RSP_CYCLES
        } else {
            pending.completion_latency
        };
        let task_addr = pending.task_addr;
        let rspboot_state = pending.rspboot_state.clone();
        let dp_full_sync = unscheduled_hle_dp_full_sync(pending.dp_full_sync, pending.dp_full_sync_scheduled);
        pending.dp_full_sync_scheduled |= dp_full_sync == fn64_render::DpFullSyncStatus::Reached;
        let observation = pending.guest_task_observation.take();
        HLE_RENDER_CONTINUATION.with(|cell| cell.replace(Some(pending)));
        crate::pi::write_live_sp_status(fn64_runtime::SP_SET_YIELDED);
        crate::pi::finish_live_rcp_task(
            rcp_completion_plan(dp_full_sync, "chunk-boundary HLE yield"),
            completion_latency,
        )
        .unwrap_or_else(|error| panic!("chunk-boundary HLE yield completion: {error}"));
        commit_rsp_hle_compatibility(task_addr, rspboot_state);
        complete_emulation_thread_guest_task(
            observation,
            crate::GuestRspDispatchLane::Translated,
            crate::GuestTaskRdpExecution::Unavailable,
            crate::GuestTaskOutcome::Yielded,
        );
        return;
    }

    let result = unsafe {
        dispatch_gfx_task_chunk(
            pending.rdram as *mut u8,
            &pending.task,
            fn64_render::RenderTaskStep::Resume(pending.token),
            pending.output_addr,
        )
    };
    match result.status {
        fn64_render::RenderTaskChunkStatus::Continue(_) => {
            pending.completion_latency = HLE_CHUNK_RSP_CYCLES;
            retain_running_hle_continuation(pending, result, "resume HLE chunk")
        }
        fn64_render::RenderTaskChunkStatus::Complete => {
            let full_sync = unscheduled_hle_dp_full_sync(
                merge_dp_full_sync(pending.dp_full_sync, result.dp_full_sync, "complete HLE chunk"),
                pending.dp_full_sync_scheduled,
            );
            crate::pi::finish_live_rcp_task(
                rcp_completion_plan(full_sync, "complete HLE chunk"),
                last_hle_chunk_rsp_cycles(pending.microcode_ends_at),
            )
            .unwrap_or_else(|error| panic!("complete HLE chunk completion: {error}"));
            commit_rsp_hle_compatibility(pending.task_addr, pending.rspboot_state);
            retire_running_rsp_task_lineage(pending.task_addr, "complete HLE chunk");
            complete_emulation_thread_guest_task(
                pending.guest_task_observation.take(),
                crate::GuestRspDispatchLane::Translated,
                crate::GuestTaskRdpExecution::Unavailable,
                crate::GuestTaskOutcome::Completed,
            );
        }
        fn64_render::RenderTaskChunkStatus::Yielded => {
            assert_ne!(
                result.dp_full_sync,
                fn64_render::DpFullSyncStatus::Reached,
                "cooperatively yielded HLE chunk cannot also complete DP FullSync"
            );
            crate::pi::write_live_sp_status(fn64_runtime::SP_SET_YIELDED);
            crate::pi::finish_live_rcp_task(
                fn64_runtime::RcpTaskCompletionPlan::SpOnly,
                last_hle_chunk_rsp_cycles(pending.microcode_ends_at),
            )
                .unwrap_or_else(|error| panic!("cooperative HLE chunk completion: {error}"));
            commit_rsp_hle_compatibility(pending.task_addr, pending.rspboot_state);
            complete_emulation_thread_guest_task(
                pending.guest_task_observation.take(),
                crate::GuestRspDispatchLane::Translated,
                crate::GuestTaskRdpExecution::Unavailable,
                crate::GuestTaskOutcome::Yielded,
            );
        }
        fn64_render::RenderTaskChunkStatus::NeedsLle { .. } => {
            panic!("resumed HLE continuation requested LLE after committing an earlier chunk")
        }
    }
}

/// One graphics task's raw-DPC batch running on the renderer worker, with
/// the device-fabric retirement it must redeem before that deadline.
enum ScheduledRawDpcStage {
    Running {
        pending: Box<PendingRawDpcTaskBatch>,
        early_groups: Vec<ScheduledEarlyRunGroup>,
    },
    /// Worker execution has returned the backend to `RENDER_BACKEND`, while
    /// RDRAM publication and DPC retirement remain parked until their
    /// deterministic deadline or a later graphics join.
    CompletedWorker {
        pending: Box<PendingRawDpcTaskBatch>,
        early_groups: Vec<ScheduledEarlyRunGroup>,
        prepared: ThreadedRawDpcBatchExecution,
    },
    Joined(Box<JoinedRawDpcTaskBatch>),
}

pub(crate) struct ScheduledRawDpcTaskBatch {
    stage: Option<ScheduledRawDpcStage>,
    retirement: Option<fn64_runtime::DpcRetirementTicket>,
    /// Device-fabric instant of the handoff, when the deadline was committed.
    scheduled_at: fn64_runtime::EmulatedInstant,
}

impl ScheduledRawDpcTaskBatch {
    fn deadline(&self) -> fn64_runtime::EmulatedInstant {
        self.retirement
            .as_ref()
            .expect("scheduled raw-DPC batch missing retirement ticket")
            .deadline()
    }

    #[cfg(feature = "recomp-rs")]
    fn rdram_ptr(&self) -> Option<usize> {
        match self.stage.as_ref()? {
            ScheduledRawDpcStage::Running { pending, .. }
            | ScheduledRawDpcStage::CompletedWorker { pending, .. } => Some(pending.rdram_ptr()),
            ScheduledRawDpcStage::Joined(joined) => Some(joined.rdram_ptr()),
        }
    }

    fn next_early_publish_deadline(&self) -> Option<fn64_runtime::EmulatedInstant> {
        match self.stage.as_ref()? {
            ScheduledRawDpcStage::Running { early_groups, .. }
            | ScheduledRawDpcStage::CompletedWorker { early_groups, .. } => {
                early_groups.first().map(|group| group.deadline)
            }
            ScheduledRawDpcStage::Joined(joined) => joined.next_early_publish_deadline(),
        }
    }

    fn census_command_words(&self) -> &[u32] {
        match self.stage.as_ref() {
            Some(
                ScheduledRawDpcStage::Running { pending, .. }
                | ScheduledRawDpcStage::CompletedWorker { pending, .. },
            ) => pending.census_command_words(),
            Some(ScheduledRawDpcStage::Joined(joined)) => joined.census_command_words(),
            None => &[],
        }
    }

    fn take_render_observation(
        &mut self,
    ) -> Option<crate::render_observation::PendingRenderBatchObservation> {
        match self.stage.as_mut()? {
            ScheduledRawDpcStage::Running { pending, .. }
            | ScheduledRawDpcStage::CompletedWorker { pending, .. } => {
                pending.render_observation.take()
            }
            ScheduledRawDpcStage::Joined(joined) => joined.render_observation.take(),
        }
    }

    fn take_process_exit_guest_task_observation(&mut self) -> Option<crate::GuestTaskObservation> {
        match self.stage.as_mut()? {
            ScheduledRawDpcStage::Running { pending, .. }
            | ScheduledRawDpcStage::CompletedWorker { pending, .. } => {
                pending.take_process_exit_guest_task_observation()
            }
            ScheduledRawDpcStage::Joined(joined) => {
                joined.take_process_exit_guest_task_observation()
            }
        }
    }

    fn into_parts(
        mut self,
    ) -> (
        ScheduledRawDpcStage,
        fn64_runtime::DpcRetirementTicket,
        fn64_runtime::EmulatedInstant,
    ) {
        let stage = self
            .stage
            .take()
            .expect("scheduled raw-DPC batch missing stage");
        let retirement = self
            .retirement
            .take()
            .expect("scheduled raw-DPC batch missing retirement ticket");
        (stage, retirement, self.scheduled_at)
    }
}

impl Drop for ScheduledRawDpcTaskBatch {
    fn drop(&mut self) {
        disarm_async_rdp_cpu_store_watch();
        // On process exit or test unwind, cancel the fabric retirement BEFORE
        // `pending`'s `LiveDpcTransaction` drops and calls `cancel_dpc_submission`
        // (which traps loudly if a retirement ticket is still outstanding).
        // `try_with`/`try_borrow_mut`: this can run during TLS destruction or
        // while an unwinding frame still holds the host borrow.
        if let Some(ticket) = self.retirement.take() {
            let _ = crate::HOST.try_with(|host| {
                host.try_borrow_mut()
                    .map(|mut host| host.device_fabric.cancel_dpc_retirement(ticket))
            });
        }
    }
}

/// Hand a just-dispatched graphics batch to the fabric and park it.
///
/// Called right after the task's SP completion is scheduled at
/// `now + rsp_cycles_to_master(sp_rsp_cycles)`. The batch retires at
/// least one cycle after SP. V1–V3 cap their estimate at a configured
/// VI field, subject to that floor. V4 waits for the released work even
/// when it crosses a retrace. The handoff also completes
/// command fetch, so a following RSP boot never waits on this batch.
pub(crate) fn schedule_raw_dpc_task_batch(mut pending: PendingRawDpcTaskBatch, sp_rsp_cycles: u64) {
    let work = pending.work.take().map(|work| work.total());
    let released = rdp_retirement_policy() == fn64_render::RdpRetirementPolicyId::ReleasedV4;
    let estimate = match rdp_retirement_policy().model() {
        fn64_render::RdpRetirementModel::Structural(model) => {
            fn64_render::estimate_rdp_retirement_cycles(model, &pending.retirement_workload())
        }
        fn64_render::RdpRetirementModel::Work(_) if released => pending
            .released_cycles
            .expect("release-aware batch needs its command timeline"),
        fn64_render::RdpRetirementModel::Work(model) => model
            .terms(&work.expect("a policy that charges for work counts every batch"))
            .cpu_cycles(),
    };
    let floor = fn64_audio::rsp::rsp_cycles_to_master(sp_rsp_cycles)
        .checked_add(1)
        .expect("raw-DPC retirement floor overflow");
    let field =
        with_host(|host| host.device_fabric.vi_field_interval()).map(fn64_runtime::Cycles::get);
    let cap = if released {
        u64::MAX
    } else {
        field.unwrap_or(u64::MAX).max(floor)
    };
    let latency = estimate.get().clamp(floor, cap);
    let scheduled_at = with_host(|host| host.device_fabric.now());

    let mut early_groups = Vec::new();
    let mut early_latencies = Vec::new();
    if let Some(schedule) = pending.run_schedule.as_ref() {
        let runs = schedule.runs();
        if runs.len() >= 2 {
            // Early runs are all runs before the final run whose modeled
            // prefix finishes strictly before `latency`. Coalesce runs that
            // share the exact same cycle so each cycle holds at most one
            // unjoined DPC publication event.
            let mut idx = 0usize;
            while idx + 1 < runs.len() {
                let prefix = runs[idx].prefix_cycles.get();
                if prefix == 0 || prefix >= latency {
                    break;
                }
                let start = idx;
                while idx + 1 < runs.len() && runs[idx].prefix_cycles.get() == prefix {
                    idx += 1;
                }
                let run_index =
                    u32::try_from(early_groups.len()).expect("early run group index exceeds u32");
                let deadline = scheduled_at
                    .checked_add(fn64_runtime::Cycles::new(prefix))
                    .expect("early DPC publication deadline overflow");
                early_groups.push(ScheduledEarlyRunGroup {
                    run_index,
                    deadline,
                    run_range: start..idx,
                });
                early_latencies.push(fn64_runtime::Cycles::new(prefix));
            }
        }
    }

    let retirement = crate::pi::hand_off_live_dpc_batch_with_publications(
        pending.first_dpc_token(),
        fn64_runtime::Cycles::new(latency),
        pending.retirement_completion(),
        &early_latencies,
    )
    .unwrap_or_else(|error| panic!("handing off raw-DPC task batch: {error}"));
    if fn64_runtime::rcp_trace::active() {
        fn64_runtime::rcp_trace::record(fn64_runtime::rcp_trace::Event::Batch {
            token: retirement.token(),
            deadline: retirement.deadline().get(),
            estimate: estimate.get(),
            floor,
            cap,
            latency,
            completion: pending.retirement_completion(),
        });
    }
    if let Some(work) = work {
        rdp_cost_shadow::handed_off(
            work,
            scheduled_at.get(),
            rdp_cost_shadow::LiveDeadline {
                estimate: estimate.get(),
                floor,
                cap,
                charge: latency,
                field,
            },
        );
    }
    let watch_ranges = pending.take_declared_write_ranges();
    let scheduled = ScheduledRawDpcTaskBatch {
        stage: Some(ScheduledRawDpcStage::Running {
            pending: Box::new(pending),
            early_groups,
        }),
        retirement: Some(retirement),
        scheduled_at,
    };
    ASYNC_LLE_RENDER_CONTINUATION.with(|cell| {
        assert!(
            cell.borrow().is_none(),
            "a second threaded graphics task cannot overtake the outstanding RDP batch"
        );
        cell.replace(Some(scheduled));
    });
    arm_async_rdp_cpu_store_watch(&watch_ranges);
}

#[cfg(feature = "recomp-rs")]
fn arm_async_rdp_cpu_store_watch(ranges: &[(u32, u32)]) {
    if ranges.is_empty() {
        fn64_cpu_runtime::set_pre_store_watch(&[], None);
    } else {
        fn64_cpu_runtime::set_pre_store_watch(ranges, Some(flush_pending_async_rdp_for_cpu_store));
    }
}

#[cfg(not(feature = "recomp-rs"))]
fn arm_async_rdp_cpu_store_watch(_ranges: &[(u32, u32)]) {}

#[cfg(feature = "recomp-rs")]
fn disarm_async_rdp_cpu_store_watch() {
    fn64_cpu_runtime::set_pre_store_watch(&[], None);
}

#[cfg(not(feature = "recomp-rs"))]
fn disarm_async_rdp_cpu_store_watch() {}

/// Materialize any overlapping pending async RDP render-target writes into
/// `real` BEFORE a guest CPU store writes into that target range, keeping
/// `DpcPublish`, `DpcRetire`, `DPC_STATUS`, and `MI_INTR_DP` deadlines intact.
#[cfg(feature = "recomp-rs")]
fn flush_pending_async_rdp_for_cpu_store(real: &mut [u8], physical: u32, len: u32) {
    let Some(mut scheduled) = ASYNC_LLE_RENDER_CONTINUATION.with(|cell| cell.borrow_mut().take())
    else {
        disarm_async_rdp_cpu_store_watch();
        return;
    };
    if scheduled.rdram_ptr() != Some(real.as_ptr() as usize) {
        ASYNC_LLE_RENDER_CONTINUATION.with(|cell| {
            cell.replace(Some(scheduled));
        });
        return;
    }
    disarm_async_rdp_cpu_store_watch();
    let stage = scheduled
        .stage
        .take()
        // host-invariant: a parked ScheduledRawDpcTaskBatch always owns a stage until joined or dropped
        .expect("scheduled raw-DPC batch missing stage");
    let mut joined = match stage {
        ScheduledRawDpcStage::Running {
            mut pending,
            early_groups,
        } => {
            pending.note_join(crate::RenderBatchJoinCause::RdpDeadline);
            let started = std::time::Instant::now();
            #[cfg(feature = "field-costs")]
            let joining = fn64_runtime::field_costs::sound(fn64_runtime::field_costs::Sound::Join);
            // host-invariant: Running stage guarantees an active raw-DPC worker; blocking poll returns its result
            let prepared = poll_raw_dpc_worker(true)
                .expect("a blocking raw-DPC worker poll must return completed execution");
            #[cfg(feature = "field-costs")]
            drop(joining);
            let elapsed = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
            RDP_DEADLINE_STALLS.with(|cell| cell.set(cell.get().saturating_add(1)));
            RDP_DEADLINE_STALL_NS.with(|cell| cell.set(cell.get().saturating_add(elapsed)));
            if time_pump_stages() {
                note_nested_stage(elapsed);
                note_render_join_wait(crate::RenderBatchJoinCause::RdpDeadline, elapsed);
            }
            rdp_cost_shadow::joined(
                crate::RenderBatchJoinCause::RdpDeadline,
                std::time::Duration::from_nanos(elapsed),
            );
            Box::new(prepare_joined_raw_dpc_task_batch(
                *pending,
                prepared,
                early_groups,
                Some(real.len()),
            ))
        }
        ScheduledRawDpcStage::CompletedWorker {
            mut pending,
            early_groups,
            prepared,
        } => {
            pending.note_join(crate::RenderBatchJoinCause::RdpDeadline);
            Box::new(prepare_joined_raw_dpc_task_batch(
                *pending,
                prepared,
                early_groups,
                Some(real.len()),
            ))
        }
        ScheduledRawDpcStage::Joined(joined) => joined,
    };
    let remaining = joined.flush_overlapping_for_cpu_store(real, physical, len);
    scheduled.stage = Some(ScheduledRawDpcStage::Joined(joined));
    ASYNC_LLE_RENDER_CONTINUATION.with(|cell| {
        // host-invariant: ASYNC_LLE_RENDER_CONTINUATION was taken above and cannot be repopulated during single-threaded flush
        assert!(
            cell.borrow().is_none(),
            "re-parking joined raw-DPC batch collided with another batch"
        );
        cell.replace(Some(scheduled));
    });
    arm_async_rdp_cpu_store_watch(&remaining);
}

/// The outstanding batch's deterministic retirement deadline, if any.
pub(crate) fn async_retirement_deadline() -> Option<fn64_runtime::EmulatedInstant> {
    ASYNC_LLE_RENDER_CONTINUATION.with(|cell| {
        cell.borrow()
            .as_ref()
            .map(ScheduledRawDpcTaskBatch::deadline)
    })
}

/// Publish any early target-run groups whose deterministic `DpcPublish`
/// deadline is due at or before `boundary`.
///
/// On the first due early group, privately joins the worker thread (with guest
/// time stopped), validates and buffers every run's writes, writes the due
/// group to RDRAM, and redeems its `DpcPublish` event while keeping the batch
/// parked (`async_lle_render_pending() == true`, save-state `Busy`,
/// `DPC_STATUS_CMD_BUSY` set) until `DpcRetire`.
pub(crate) fn publish_due_async_lle_render_runs(boundary: u64) {
    let due = ASYNC_LLE_RENDER_CONTINUATION.with(|cell| {
        cell.borrow()
            .as_ref()
            .and_then(ScheduledRawDpcTaskBatch::next_early_publish_deadline)
            .is_some_and(|deadline| deadline.get() <= boundary)
    });
    if !due {
        return;
    }
    let Some(mut scheduled) = ASYNC_LLE_RENDER_CONTINUATION.with(|cell| cell.borrow_mut().take())
    else {
        return;
    };
    let stage = scheduled
        .stage
        .take()
        .expect("scheduled raw-DPC batch missing stage");
    let mut joined = match stage {
        ScheduledRawDpcStage::Running {
            mut pending,
            early_groups,
        } => {
            pending.note_join(crate::RenderBatchJoinCause::RdpDeadline);
            let started = std::time::Instant::now();
            #[cfg(feature = "field-costs")]
            let joining = fn64_runtime::field_costs::sound(fn64_runtime::field_costs::Sound::Join);
            let prepared = poll_raw_dpc_worker(true)
                .expect("a blocking raw-DPC worker poll must return completed execution");
            #[cfg(feature = "field-costs")]
            drop(joining);
            let elapsed = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
            RDP_DEADLINE_STALLS.with(|cell| cell.set(cell.get().saturating_add(1)));
            RDP_DEADLINE_STALL_NS.with(|cell| cell.set(cell.get().saturating_add(elapsed)));
            if time_pump_stages() {
                note_nested_stage(elapsed);
                note_render_join_wait(crate::RenderBatchJoinCause::RdpDeadline, elapsed);
            }
            rdp_cost_shadow::joined(
                crate::RenderBatchJoinCause::RdpDeadline,
                std::time::Duration::from_nanos(elapsed),
            );
            Box::new(prepare_joined_raw_dpc_task_batch(
                *pending,
                prepared,
                early_groups,
                None,
            ))
        }
        ScheduledRawDpcStage::CompletedWorker {
            pending,
            early_groups,
            prepared,
        } => Box::new(prepare_joined_raw_dpc_task_batch(
            *pending,
            prepared,
            early_groups,
            None,
        )),
        ScheduledRawDpcStage::Joined(joined) => joined,
    };
    let retirement = scheduled
        .retirement
        .as_ref()
        .expect("scheduled raw-DPC batch missing retirement ticket");
    while joined
        .next_early_publish_deadline()
        .is_some_and(|deadline| deadline.get() <= boundary)
    {
        let run_index = joined.publish_next_early_group();
        with_host(|host| {
            host.device_fabric
                .redeem_dpc_publication(retirement, run_index)
        })
        .unwrap_or_else(|error| panic!("redeeming early raw-DPC publication: {error}"));
    }
    scheduled.stage = Some(ScheduledRawDpcStage::Joined(joined));
    ASYNC_LLE_RENDER_CONTINUATION.with(|cell| {
        assert!(
            cell.borrow().is_none(),
            "re-parking joined raw-DPC batch collided with another batch"
        );
        cell.replace(Some(scheduled));
    });
}

/// Blocking join of the outstanding batch, then redemption of its retirement.
///
/// Renderer execution owns no live guest borrow; only this emulation-thread
/// path validates payloads, mutates RDRAM, publishes DPC state, and redeems
/// the fabric retirement. A `LaterGraphics` join first pulls the retirement
/// in to the next cycle, because the later task's own handoff must queue
/// behind it.
///
/// Interleaving closed here: the renderer worker finishes at an arbitrary
/// host time while the emulation thread approaches the retirement deadline.
/// The old VI-edge poll (`recv_timeout` with a wall-clock budget) let that
/// race choose the guest cycle of DP completion -- two identical runs
/// published FullSync for raw batch 37 at 175,008,727 or 175,517,175
/// depending only on whether the worker beat the budget. Now the DP instant
/// is fixed at handoff, joins happen only at that deadline or at a guest
/// event (a later graphics task), and the join always blocks; worker speed
/// changes host wall time, never guest time. Forced by the gated-worker tests
/// in `xbus_fetch_fence` and `audio_priority_join` (worker finished early,
/// finished 40,000 cycles later, and released only after this join began
/// waiting).
pub(crate) fn join_async_lle_render_task(cause: crate::RenderBatchJoinCause) {
    let Some(scheduled) = ASYNC_LLE_RENDER_CONTINUATION.with(|cell| cell.borrow_mut().take())
    else {
        return;
    };
    disarm_async_rdp_cpu_store_watch();
    let (stage, mut retirement, scheduled_at) = scheduled.into_parts();
    assert_ne!(
        cause,
        crate::RenderBatchJoinCause::ViVisibility,
        "a VI edge before the retirement deadline presents the previous field instead of joining"
    );
    let (full_sync, render_observation) = match stage {
        ScheduledRawDpcStage::Running { mut pending, .. } => {
            pending.note_join(cause);
            let started = (cause == crate::RenderBatchJoinCause::RdpDeadline
                || time_pump_stages()
                || rdp_cost_shadow::armed())
            .then(std::time::Instant::now);
            #[cfg(feature = "field-costs")]
            let joining = fn64_runtime::field_costs::sound(fn64_runtime::field_costs::Sound::Join);
            let result = poll_pending_raw_dpc_task_batch(*pending, true);
            #[cfg(feature = "field-costs")]
            drop(joining);
            if let Some(started) = started {
                let elapsed = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
                if cause == crate::RenderBatchJoinCause::RdpDeadline {
                    RDP_DEADLINE_STALLS.with(|cell| cell.set(cell.get().saturating_add(1)));
                    RDP_DEADLINE_STALL_NS.with(|cell| cell.set(cell.get().saturating_add(elapsed)));
                }
                if time_pump_stages() {
                    note_nested_stage(elapsed);
                    note_render_join_wait(cause, elapsed);
                }
                rdp_cost_shadow::joined(cause, std::time::Duration::from_nanos(elapsed));
            }
            let Err((full_sync, render_observation)) = result else {
                unreachable!("a blocking raw-DPC join cannot leave the batch pending")
            };
            (full_sync, render_observation)
        }
        ScheduledRawDpcStage::CompletedWorker {
            mut pending,
            prepared,
            ..
        } => {
            pending.note_join(cause);
            match finish_prepared_raw_dpc_task_batch(*pending, prepared) {
                Err(done) => done,
                Ok(_) => (fn64_render::DpFullSyncStatus::NotReached, None),
            }
        }
        ScheduledRawDpcStage::Joined(joined) => joined.finalize(),
    };
    // Interleaving closed here: GPU range invalidations queued while this batch
    // was in flight or parked in `CompletedWorker`/`Joined` must NOT evict
    // predecessor color targets before `publish_raw_dpc` validates and installs
    // the batch's candidates. Drain them only now that publication is complete.
    super::rsp_commit::flush_pending_gpu_invalidations_after_publish();
    assert_eq!(
        full_sync == fn64_render::DpFullSyncStatus::Reached,
        retirement.completion() == fn64_runtime::DpcRetirementCompletion::FullSync,
        "raw-DPC batch FullSync disagrees with the retirement it reserved at handoff"
    );
    if cause == crate::RenderBatchJoinCause::LaterGraphics {
        if rdp_retirement_policy() == fn64_render::RdpRetirementPolicyId::ReleasedV4 {
            with_host(|host| host.device_fabric.finish_dpc_publications(&retirement))
                .unwrap_or_else(|error| panic!("finishing raw-DPC publications: {error}"));
        } else {
            with_host(|host| host.device_fabric.pull_in_dpc_retirement(&mut retirement))
                .unwrap_or_else(|error| panic!("pulling in raw-DPC retirement: {error}"));
        }
    }
    let deadline = retirement.deadline();
    with_host(|host| host.device_fabric.redeem_dpc_retirement(retirement))
        .unwrap_or_else(|error| panic!("redeeming raw-DPC retirement: {error}"));
    if full_sync == fn64_render::DpFullSyncStatus::Reached {
        if let Some(observation) = render_observation.as_ref() {
            crate::render_observation::install_render_batch_dp_deadline(
                observation.batch_id(),
                scheduled_at,
                deadline,
            );
        }
    }
    if let Some(observation) = render_observation {
        crate::render_observation::record_completed(
            observation.seal(Some(std::time::Instant::now())),
        );
    }
}



/// `(joins, nanoseconds)` spent blocking on the renderer at retirement
/// deadlines.
pub fn rdp_deadline_stall_stats() -> (u64, u64) {
    (
        RDP_DEADLINE_STALLS.with(Cell::get),
        RDP_DEADLINE_STALL_NS.with(Cell::get),
    )
}

/// Name retained for heartbeat/parser compatibility; counts retraces that
/// presented the previous field without joining (see [`VI_JOIN_SKIPS`]).
pub fn audio_priority_vi_join_skips() -> u64 {
    VI_JOIN_SKIPS.with(Cell::get)
}

pub(crate) fn note_vi_join_skip() {
    VI_JOIN_SKIPS.with(|cell| cell.set(cell.get().saturating_add(1)));
}

pub fn concurrent_vi_presentations() -> u64 {
    VI_CONCURRENT_PRESENTS.with(Cell::get)
}

pub(crate) fn note_concurrent_vi_presentation() {
    VI_CONCURRENT_PRESENTS.with(|cell| cell.set(cell.get().saturating_add(1)));
}

/// Task 6.2 Step 1: classify the join about to happen, without disturbing it.
///
/// Peeks at the still-pending batch (borrow, never take) so the observation
/// is of the exact stream the join is about to wait for. Gated on the census
/// knob before anything is read, so an unarmed run pays one cached branch.
fn note_render_join_census(
    header: &fn64_runtime::OsTaskHeader,
    cause: crate::RenderBatchJoinCause,
) {
    if !crate::task_dispatch::render_join_census::armed() {
        return;
    }
    // Console RDRAM, not the runtime allocation: `host.runtime_rdram_len` is
    // deliberately `>= DEFAULT_RDRAM_SIZE` (host.rs:379) and measured 82x
    // larger on the WM2000 lane, which would inflate every render-target
    // extent by the same factor.
    let rdram_bytes = u32::try_from(fn64_runtime::rdram::DEFAULT_RDRAM_SIZE).unwrap_or(u32::MAX);
    ASYNC_LLE_RENDER_CONTINUATION.with(|cell| {
        if let Some(scheduled) = cell.borrow().as_ref() {
            crate::task_dispatch::render_join_census::note_join(
                header,
                scheduled.census_command_words(),
                rdram_bytes,
                cause,
            );
        }
    });
}

pub(crate) fn async_lle_render_pending() -> bool {
    ASYNC_LLE_RENDER_CONTINUATION.with(|cell| cell.borrow().is_some())
}

/// Privately wait for an in-flight raw-DPC worker to return backend ownership
/// to `RENDER_BACKEND` without prematurely publishing its RDRAM writes or
/// redeeming its deterministic DP retirement.
///
/// Interleaving closed here: a host memory-rule predicate read or coherent
/// write can overlap an active GPU-resident range while the persistent raw-DPC
/// worker owns the backend (`ThreadedRenderBackend::ready == None`). Moving
/// the continuation to `ScheduledRawDpcStage::CompletedWorker` restores
/// emulation-thread backend access for readback/invalidation without shifting
/// guest time, RDRAM publication, or DPC retirement.
pub(crate) fn reclaim_async_raw_dpc_backend_if_running() {
    let is_running = ASYNC_LLE_RENDER_CONTINUATION.with(|cell| {
        matches!(
            cell.borrow().as_ref().and_then(|s| s.stage.as_ref()),
            Some(ScheduledRawDpcStage::Running { .. })
        )
    });
    if !is_running {
        return;
    }
    let Some(mut scheduled) = ASYNC_LLE_RENDER_CONTINUATION.with(|cell| cell.borrow_mut().take())
    else {
        return;
    };
    let Some(stage) = scheduled.stage.take() else {
        ASYNC_LLE_RENDER_CONTINUATION.with(|cell| {
            cell.replace(Some(scheduled));
        });
        return;
    };
    let next_stage = match stage {
        ScheduledRawDpcStage::Running {
            pending,
            early_groups,
        } => {
            if let Some(prepared) = poll_raw_dpc_worker(true) {
                ScheduledRawDpcStage::CompletedWorker {
                    pending,
                    early_groups,
                    prepared,
                }
            } else {
                ScheduledRawDpcStage::Running {
                    pending,
                    early_groups,
                }
            }
        }
        other => other,
    };
    scheduled.stage = Some(next_stage);
    ASYNC_LLE_RENDER_CONTINUATION.with(|cell| {
        cell.replace(Some(scheduled));
    });
}

pub(crate) fn rspboot_waits_for_live_dmem_dpc(status: u32) -> bool {
    status & (fn64_runtime::DPC_STATUS_XBUS_DMEM_DMA | fn64_runtime::DPC_STATUS_DMA_BUSY)
        == (fn64_runtime::DPC_STATUS_XBUS_DMEM_DMA | fn64_runtime::DPC_STATUS_DMA_BUSY)
}

fn live_rspboot_waits_for_async_dmem_dpc() -> bool {
    async_lle_render_pending()
        && with_host(|host| {
            rspboot_waits_for_live_dmem_dpc(host.device_fabric.snapshot().dpc_status)
        })
}

/// A chunk may run at any host boundary. Never on the issue clock, where
/// [`rsp_wait_deadline`] names the chunk's instant.
pub(crate) fn hle_render_needs_progress() -> bool {
    !crate::pi::issue_clock()
        && HLE_RENDER_CONTINUATION.with(|cell| {
        cell.borrow()
            .as_ref()
            .is_some_and(|pending| pending.phase == HleRenderContinuationPhase::Running)
    })
}

/// Aggregate evidence from real `osAiSetNextBuffer` submissions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioOutputStats {
    pub ai_buffers: u64,
    pub backend_buffers: u64,
    pub samples: u64,
    pub nonzero_samples: u64,
    pub min: Option<i16>,
    pub max: Option<i16>,
}

impl AudioOutputStats {
    pub(crate) const fn new() -> Self {
        Self {
            ai_buffers: 0,
            backend_buffers: 0,
            samples: 0,
            nonzero_samples: 0,
            min: None,
            max: None,
        }
    }
}

/// Frames currently buffered in the registered backend's output ring, or
/// `None` when no backend is registered (or it reports an error). This is
/// host-delivery telemetry only; the emulated `AI_LEN` register reports the
/// current DMA through `audio_remaining_guest_bytes` instead.
pub fn audio_frames_remaining() -> Option<u32> {
    AUDIO_BACKEND.with(|cell| {
        cell.borrow()
            .as_ref()
            .and_then(|backend| backend.frames_remaining().ok())
            .map(|frames| {
                u32::try_from(frames.get())
                    .expect("bounded host audio ring frame count must fit the ABI u32")
            })
    })
}

pub fn audio_output_stats() -> AudioOutputStats {
    AUDIO_OUTPUT_STATS.with(Cell::get)
}

/// Begin or end deterministic capture of guest PCM at the AI boundary.
/// Enabling clears an earlier capture; disabling releases its storage.
pub fn set_audio_digest_capture(enabled: bool) {
    AUDIO_DIGEST_CAPTURE.with(|cell| {
        *cell.borrow_mut() = enabled.then(Vec::new);
    });
}

/// Copy the pre-resample stereo s16le stream accumulated since capture began.
/// `None` distinguishes a host that did not request audio evidence from a
/// requested, exercised capture that legitimately contains zero bytes.
pub fn copy_audio_digest_bytes() -> Option<Vec<u8>> {
    AUDIO_DIGEST_CAPTURE.with(|cell| cell.borrow().clone())
}

/// The registered backend's cumulative host-stream delivery counters, or
/// `None` when no backend is registered or the backend does not track them.
///
/// `max_callback_gap_us` is measured on cpal's own realtime thread, which
/// makes it the one statistic reachable from here that observes the HOST
/// rather than the guest. That is what lets a frame-latency investigation
/// separate the two: if the emulation thread stalls for seconds while the
/// audio callback keeps its cadence, the stall is ours; if both stop together,
/// it is the machine's.
pub fn audio_stream_health() -> Option<fn64_audio::AudioStreamHealth> {
    AUDIO_BACKEND.with(|cell| {
        cell.borrow()
            .as_ref()
            .and_then(|backend| backend.stream_health())
    })
}

/// Move-only scope that restores the prior host activity sampled by the
/// realtime audio callback. This is diagnostic host telemetry only; it never
/// participates in guest scheduling or device time.
pub struct HostExecutionPhaseGuard {
    prior: Option<fn64_audio::HostExecutionPhase>,
    session_epoch: u64,
    _not_send: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl Drop for HostExecutionPhaseGuard {
    fn drop(&mut self) {
        let Some(prior) = self.prior.take() else {
            return;
        };
        if HOST_EXECUTION_PHASE_EPOCH.with(Cell::get) != self.session_epoch {
            return;
        }
        AUDIO_BACKEND.with(|cell| {
            let restored = cell
                .borrow()
                .as_ref()
                .and_then(|backend| backend.set_host_execution_phase(prior));
            assert!(
                restored.is_some() || std::thread::panicking(),
                "host execution probe disappeared while a phase guard was live"
            );
        });
    }
}

/// Name the exact host work active for the lifetime of the returned guard.
/// Nested scopes restore their caller's phase, so VI scanout reached during a
/// device advance is observed as scanout and then returns to device advance.
pub fn host_execution_phase(phase: fn64_audio::HostExecutionPhase) -> HostExecutionPhaseGuard {
    let session_epoch = HOST_EXECUTION_PHASE_EPOCH.with(Cell::get);
    if !HOST_EXECUTION_PROBE_ENABLED.with(Cell::get) {
        return HostExecutionPhaseGuard {
            prior: None,
            session_epoch,
            _not_send: std::marker::PhantomData,
        };
    }
    let prior = AUDIO_BACKEND.with(|cell| {
        cell.borrow()
            .as_ref()
            .and_then(|backend| backend.set_host_execution_phase(phase))
    });
    assert!(
        prior.is_some(),
        "audio backend advertised a host execution probe but refused a phase update"
    );
    HostExecutionPhaseGuard {
        prior,
        session_epoch,
        _not_send: std::marker::PhantomData,
    }
}

/// Drain the callback's bounded, allocation-free underrun transport.
///
/// The returned loss count is explicit evidence that phase attribution is
/// incomplete; callers must serialize it rather than interpreting absence of
/// retained records as absence of underruns.
pub fn drain_audio_underrun_observations(
    destination: &mut Vec<fn64_audio::AudioUnderrunObservation>,
) -> u64 {
    AUDIO_BACKEND.with(|cell| {
        cell.borrow().as_ref().map_or(0, |backend| {
            backend.drain_underrun_observations(destination)
        })
    })
}

/// Drain the producer/callback calibration transport. These content-free
/// observations are host telemetry and never participate in AI scheduling.
pub fn drain_audio_buffer_observations(
    destination: &mut Vec<fn64_audio::AudioBufferObservation>,
) -> u64 {
    AUDIO_BACKEND.with(|cell| {
        cell.borrow()
            .as_ref()
            .map_or(0, |backend| backend.drain_buffer_observations(destination))
    })
}

/// The opt-in end-to-end PCM landmark, when the registered backend supports
/// it. This is diagnostic telemetry and never feeds guest-visible AI state.
pub fn audio_sync_landmark() -> Option<fn64_audio::AudioSyncLandmark> {
    AUDIO_BACKEND.with(|cell| {
        cell.borrow()
            .as_ref()
            .and_then(|backend| backend.sync_landmark())
    })
}

/// Current host-audio presentation generation and its optional complete
/// correlation anchor. This is presentation telemetry and never drives guest
/// time. A generation without an anchor explicitly invalidates an older
/// correlation.
pub fn audio_presentation_state() -> Option<fn64_audio::AudioPresentationState> {
    AUDIO_BACKEND.with(|cell| {
        cell.borrow()
            .as_ref()
            .and_then(|backend| backend.presentation_state())
    })
}

/// Host-stream startup boundaries for the first active hardware AI DMA.
/// This is presentation telemetry and never drives guest time.
pub fn audio_stream_start_landmark() -> Option<fn64_audio::AudioStreamStartLandmark> {
    AUDIO_BACKEND.with(|cell| {
        cell.borrow()
            .as_ref()
            .and_then(|backend| backend.stream_start_landmark())
    })
}

pub fn audio_rates() -> Option<(u32, u32)> {
    let guest_rate = AUDIO_GUEST_RATE.with(Cell::get);
    AUDIO_BACKEND.with(|cell| {
        let borrowed = cell.borrow();
        let stream_rate = borrowed.as_ref()?.stream_rate_hz()?;
        Some((guest_rate, stream_rate.get()))
    })
}



// The desktop runs one emulation session per process. Charge completed batches
// to the interval of publication, independently of the census worker mutex.
static WORKER_BUSY_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn record_pump_stages(enabled: bool) {
    RECORD_PUMPS.set(enabled);
    #[cfg(feature = "dynamic-mapped-runtime")]
    fn64_cpu_runtime::fetch::measure_block_admissions(enabled);
}

#[cfg(feature = "recomp-rs")]
pub(crate) fn measure_native_image<T>(check: impl FnOnce() -> T) -> T {
    let started = RECORD_PUMPS.get().then(std::time::Instant::now);
    let result = check();
    if let Some(start) = started {
        NATIVE_IMAGE_NS.set(NATIVE_IMAGE_NS.get() + start.elapsed().as_nanos() as u64);
        #[cfg(test)]
        IMAGE_CHECKS.set(IMAGE_CHECKS.get() + 1);
    }
    result
}

pub(crate) fn time_pump_stages() -> bool {
    RECORD_PUMPS.get() || PHASE_TIMING.with(Cell::get)
}

// Paced RSP continuations and device deadlines can also run between steps.
// Only subtract spans that actually ran inside the executor.
pub(crate) fn note_nested_stage(ns: u64) {
    if INSIDE_RUN_ONE_STEP.get() {
        NESTED_STAGE_NS.set(NESTED_STAGE_NS.get().saturating_add(ns));
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SegmentTotals {
    pub segments: u64,
    pub wall_ns: u64,
    pub interpreter_ns: u64,
    pub steps: u64,
}

impl SegmentTotals {
    const ZERO: Self = Self {
        segments: 0,
        wall_ns: 0,
        interpreter_ns: 0,
        steps: 0,
    };
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SegmentExits {
    pub suspended: SegmentTotals,
    pub terminal: SegmentTotals,
}

impl SegmentExits {
    const ZERO: Self = Self {
        suspended: SegmentTotals::ZERO,
        terminal: SegmentTotals::ZERO,
    };
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RspSegments {
    pub paced_audio: SegmentExits,
    pub other_audio: SegmentExits,
    pub non_audio: SegmentExits,
}

impl RspSegments {
    const ZERO: Self = Self {
        paced_audio: SegmentExits::ZERO,
        other_audio: SegmentExits::ZERO,
        non_audio: SegmentExits::ZERO,
    };
}

pub(crate) enum SegmentKind {
    PacedAudio,
    OtherAudio,
    NonAudio,
}

pub(crate) fn note_rsp_segment(
    kind: SegmentKind,
    suspended: bool,
    wall_ns: u64,
    interpreter_ns: u64,
    steps: u64,
    image_ns: u64,
) {
    note_nested_stage(wall_ns);
    RSP_IMAGE_NS.set(RSP_IMAGE_NS.get() + image_ns);
    let mut totals = RSP_SEGMENTS.get();
    let owner = match kind {
        SegmentKind::PacedAudio => &mut totals.paced_audio,
        SegmentKind::OtherAudio => &mut totals.other_audio,
        SegmentKind::NonAudio => &mut totals.non_audio,
    };
    let exit = if suspended {
        &mut owner.suspended
    } else {
        &mut owner.terminal
    };
    exit.segments += 1;
    exit.wall_ns += wall_ns;
    exit.interpreter_ns += interpreter_ns;
    exit.steps += steps;
    RSP_SEGMENTS.set(totals);
}

#[derive(Clone, Copy, Debug, Default)]
pub struct PumpTotals {
    pub executor_ns: u64,
    pub nested_ns: u64,
    pub rsp: RspSegments,
    pub join_ns: u64,
    pub deadline_ns: u64,
    pub worker_ns: u64,
    pub new_blocks: u64,
    pub translation_ns: u64,
    pub native_image_ns: u64,
    pub rsp_image_ns: u64,
}

/// Non-destructive subset of phase_timing. No worker lock or max reset.
pub fn pump_totals() -> PumpTotals {
    #[cfg(feature = "dynamic-mapped-runtime")]
    let (new_blocks, translation_ns) =
        fn64_cpu_runtime::fetch::block_admissions().unwrap_or_default();
    #[cfg(not(feature = "dynamic-mapped-runtime"))]
    let (new_blocks, translation_ns) = (0, 0);
    PumpTotals {
        executor_ns: EXECUTOR_NS.get(),
        nested_ns: NESTED_STAGE_NS.get(),
        rsp: RSP_SEGMENTS.get(),
        join_ns: RENDER_JOIN_WAIT_NS.get(),
        deadline_ns: RENDER_JOIN_WAIT_RDP_DEADLINE_NS.get(),
        worker_ns: WORKER_BUSY_NS.load(std::sync::atomic::Ordering::Relaxed),
        native_image_ns: NATIVE_IMAGE_NS.get(),
        rsp_image_ns: RSP_IMAGE_NS.get(),
        new_blocks,
        translation_ns,
    }
}

/// Coarse host wall-time totals collected when `FN64_PHASE_TIMING` is set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PhaseTiming {
    pub executor_ns: u64,
    pub executor_calls: u64,
    pub gfx_ns: u64,
    pub gfx_calls: u64,
    pub gfx_lle_ns: u64,
    pub gfx_lle_calls: u64,
    pub gfx_lle_rsp_ns: u64,
    pub gfx_lle_rdp_ns: u64,
    pub render_join_wait_ns: u64,
    pub render_join_waits: u64,
    pub render_join_wait_later_graphics_ns: u64,
    pub render_join_later_graphics_waits: u64,
    pub render_join_wait_dmem_dependency_ns: u64,
    pub render_join_dmem_dependency_waits: u64,
    pub render_join_wait_later_graphics_and_dmem_dependency_ns: u64,
    pub render_join_later_graphics_and_dmem_dependency_waits: u64,
    pub render_join_wait_max_ns: u64,
    /// Retirement-deadline joins; outside `executor_ns` and excluded from the
    /// non-VI totals above.
    pub render_join_wait_rdp_deadline_ns: u64,
    pub render_join_rdp_deadline_waits: u64,
    /// Wall time on the worker thread; it overlaps pump wall time and is not
    /// part of the phase-counter closure tree.
    pub render_batch_worker_ns: u64,
    /// Scheduled host-thread CPU time for batches with both CPU clock readings.
    pub render_batch_worker_cpu_ns: u64,
    /// Completed batches whose CPU span could not be measured.
    pub render_batch_worker_cpu_missing: u64,
    pub render_batches: u64,
    pub audio_dispatch_ns: u64,
    pub audio_dispatch_calls: u64,
    /// VI retrace presentation: the reference backend's `vi::scanout` filter
    /// chain, once per emulated field. Not nested inside `gfx_ns`.
    pub vi_present_ns: u64,
    pub vi_present_calls: u64,
    /// Audio (non-graphics) LLE microcode interpretation. Not nested inside
    /// `gfx_ns`; disjoint from `audio_dispatch_ns`.
    pub audio_lle_ns: u64,
    pub audio_lle_calls: u64,
    pub audio_lle_rsp_ns: u64,

    // ---- `executor_ns` split, from `FN64_EXECUTOR_SPLIT`. Zero when unset.
    //
    // NESTING, stated here because reading an inclusive counter as a peer of
    // its parent is precisely how the 21.72 ms these exist to explain stayed
    // hidden (perf-method rule 2):
    //
    //   executor_ns                              (host::run_one_step, total)
    //     |- exec_resume_ns                      (the whole `with_executor`)
    //     |    |- exec_mirror_ns                 (scheduler-selection boundary)
    //     |    `- exec_guard_suspend_ns          (journal flush, per yield)
    //     `- exec_devtime_ns                     (pi::advance_device_time)
    //          `- exec_guard_device_ns           (journal device-write scan)
    //
    // `exec_mirror_ns` is nested INSIDE `exec_resume_ns`, not a peer of it:
    // the mirror runs within the `with_executor` closure, before the
    // coroutine resume. So the guest-plus-runtime figure is
    // `exec_resume_ns - exec_mirror_ns - exec_guard_suspend_ns`, and
    // `exec_resume_ns + exec_devtime_ns <= executor_ns`. The shortfall
    // against `executor_ns` is `host::run_one_step`'s own frame: the
    // `ReentrantCell` access, `peek_next_thread`, `with_rearmed_context`, and
    // the counter updates themselves. The census reports that shortfall as an
    // explicit residual rather than letting it hide -- an unnamed remainder is
    // how the 21.72 ms got lost in the first place.
    /// `mirror_guest_running_thread`: the scheduler-selection journal
    /// boundary, once per step, outside the resume. Nested inside
    /// `executor_ns`, disjoint from `exec_resume_ns`.
    pub exec_mirror_ns: u64,
    pub exec_mirror_calls: u64,
    /// `Executor::run_one_step` inclusive: scheduler pick + coroutine resume
    /// + yield handling. Nested inside `executor_ns`.
    pub exec_resume_ns: u64,
    /// `pi::advance_device_time` inclusive. Nested inside `executor_ns`,
    /// disjoint from `exec_resume_ns`.
    pub exec_devtime_ns: u64,
    /// Mutation-journal flush at coroutine suspend. Nested inside
    /// `exec_resume_ns` -- it runs on the guest's own stack.
    pub exec_guard_suspend_ns: u64,
    pub exec_guard_suspend_calls: u64,
    /// Mutation-journal reconciliation of device-originated writes. Nested
    /// inside `exec_devtime_ns`.
    pub exec_guard_device_ns: u64,
    pub exec_guard_device_calls: u64,

    // ---- `resume NET` split, from `FN64_RESUME_SPLIT`. Zero when unset.
    //
    // `resume NET` (= `exec_resume_ns - exec_mirror_ns -
    // exec_guard_suspend_ns`) measured 46.798 ms of a 56.23 ms render field
    // and had no sub-counters. These name it. NESTING, one level below the
    // diagram above:
    //
    //   resume NET                                (guest + runtime, 83.2%)
    //     |- resume_reconcile_ns                  (runners.rs:1033)
    //     |- resume_cop0_ns                       (runners.rs:1034-1052)
    //     |- resume_dispatch_ns                   (runners.rs:1054) <-- guest
    //     |    |- gfx_ns / gfx_lle_rsp / gfx_lle_rdp   (guest SP writes)
    //     |    `- audio_lle_ns                         (guest SP writes)
    //     |- resume_invalidate_ns                 (runners.rs:1064)
    //     |- resume_exit_ns                       (runners.rs:1066-1116)
    //     |- resume_suspend_ns                    (runners.rs:1117)
    //     |    `- exec_guard_suspend_ns           (already counted above)
    //     `- resume_resolve_ns                    (runners.rs:1122+)
    //
    // Two traps this layout is arranged to prevent. First, `resume_dispatch_ns`
    // is INCLUSIVE of graphics and audio: reading it as "translated guest code"
    // without subtracting them repeats rule 2 exactly one level lower than the
    // last time it was repeated. Second, `vi_present_ns` is NOT in this tree at
    // all -- presentation runs on the harness's `advance_virtual_time` arm,
    // outside `executor_ns`; see `VI_PRESENT_IN_EXECUTOR_CALLS`, which exists
    // to prove that by observation rather than by argument.
    /// `reconcile_before_dispatch` at `runners.rs:1033`, per step.
    pub resume_reconcile_ns: u64,
    pub resume_reconcile_calls: u64,
    /// COP0 timing sync + interrupt lines + pending-interrupt entry.
    pub resume_cop0_ns: u64,
    /// The translated guest code, INCLUSIVE of the host shims it calls
    /// synchronously (graphics and audio among them).
    pub resume_dispatch_ns: u64,
    pub resume_dispatch_calls: u64,
    /// `invalidate_pending_physical_writes`.
    pub resume_invalidate_ns: u64,
    /// Exit classification, checkpoint publication, COP0 write-back.
    pub resume_exit_ns: u64,
    /// `suspend_active_coroutine` inclusive of the journal flush already
    /// counted as `exec_guard_suspend_ns`.
    pub resume_suspend_ns: u64,
    /// Next-entry resolution only (host calls are their own row below).
    pub resume_resolve_ns: u64,
    /// Guest OS-call shims. `gfx_ns`, `audio_lle_ns`, and non-VI
    /// `render_join_wait_ns` are nested HERE.
    pub resume_hostcall_ns: u64,
    pub resume_hostcall_calls: u64,
    /// Presentations that ran INSIDE `run_one_step`. Expected zero; a nonzero
    /// value refutes "VI presentation is outside `executor_ns`".
    pub vi_present_in_executor_calls: u64,
    /// Presentations that ran outside `run_one_step`. Expected to equal
    /// `vi_present_calls`.
    pub vi_present_outside_executor_calls: u64,
}

pub fn phase_timing() -> PhaseTiming {
    let worker = if PHASE_TIMING.with(Cell::get) {
        WORKER_PHASE_TOTALS.with(|totals| *totals.lock().unwrap())
    } else {
        WorkerPhaseTotals::default()
    };
    PhaseTiming {
        executor_ns: EXECUTOR_NS.with(Cell::get),
        executor_calls: EXECUTOR_CALLS.with(Cell::get),
        gfx_ns: GFX_NS.with(Cell::get),
        gfx_calls: GFX_CALLS.with(Cell::get),
        gfx_lle_ns: GFX_LLE_NS.with(Cell::get),
        gfx_lle_calls: GFX_LLE_CALLS.with(Cell::get),
        gfx_lle_rsp_ns: GFX_LLE_RSP_NS.with(Cell::get),
        gfx_lle_rdp_ns: GFX_LLE_RDP_NS.with(Cell::get),
        render_join_wait_ns: RENDER_JOIN_WAIT_NS.with(Cell::get),
        render_join_waits: RENDER_JOIN_WAITS.with(Cell::get),
        render_join_wait_later_graphics_ns: RENDER_JOIN_WAIT_LATER_GRAPHICS_NS.with(Cell::get),
        render_join_later_graphics_waits: RENDER_JOIN_LATER_GRAPHICS_WAITS.with(Cell::get),
        render_join_wait_dmem_dependency_ns: RENDER_JOIN_WAIT_DMEM_DEPENDENCY_NS.with(Cell::get),
        render_join_dmem_dependency_waits: RENDER_JOIN_DMEM_DEPENDENCY_WAITS.with(Cell::get),
        render_join_wait_later_graphics_and_dmem_dependency_ns:
            RENDER_JOIN_WAIT_LATER_GRAPHICS_AND_DMEM_DEPENDENCY_NS.with(Cell::get),
        render_join_later_graphics_and_dmem_dependency_waits:
            RENDER_JOIN_LATER_GRAPHICS_AND_DMEM_DEPENDENCY_WAITS.with(Cell::get),
        render_join_wait_max_ns: RENDER_JOIN_WAIT_MAX_NS.with(|max| max.replace(0)),
        render_join_wait_rdp_deadline_ns: RENDER_JOIN_WAIT_RDP_DEADLINE_NS.with(Cell::get),
        render_join_rdp_deadline_waits: RENDER_JOIN_RDP_DEADLINE_WAITS.with(Cell::get),
        render_batch_worker_ns: worker.wall_ns,
        render_batch_worker_cpu_ns: worker.cpu_ns,
        render_batch_worker_cpu_missing: worker.missing_cpu_batches,
        render_batches: worker.batches,
        audio_dispatch_ns: AUDIO_DISPATCH_NS.with(Cell::get),
        audio_dispatch_calls: AUDIO_DISPATCH_CALLS.with(Cell::get),
        vi_present_ns: VI_PRESENT_NS.with(Cell::get),
        vi_present_calls: VI_PRESENT_CALLS.with(Cell::get),
        audio_lle_ns: AUDIO_LLE_NS.with(Cell::get),
        audio_lle_calls: AUDIO_LLE_CALLS.with(Cell::get),
        audio_lle_rsp_ns: AUDIO_LLE_RSP_NS.with(Cell::get),
        exec_mirror_ns: EXEC_MIRROR_NS.with(Cell::get),
        exec_mirror_calls: EXEC_MIRROR_CALLS.with(Cell::get),
        exec_resume_ns: EXEC_RESUME_NS.with(Cell::get),
        exec_devtime_ns: EXEC_DEVTIME_NS.with(Cell::get),
        exec_guard_suspend_ns: EXEC_GUARD_SUSPEND_NS.with(Cell::get),
        exec_guard_suspend_calls: EXEC_GUARD_SUSPEND_CALLS.with(Cell::get),
        exec_guard_device_ns: EXEC_GUARD_DEVICE_NS.with(Cell::get),
        exec_guard_device_calls: EXEC_GUARD_DEVICE_CALLS.with(Cell::get),
        resume_reconcile_ns: RESUME_RECONCILE_NS.with(Cell::get),
        resume_reconcile_calls: RESUME_RECONCILE_CALLS.with(Cell::get),
        resume_cop0_ns: RESUME_COP0_NS.with(Cell::get),
        resume_dispatch_ns: RESUME_DISPATCH_NS.with(Cell::get),
        resume_dispatch_calls: RESUME_DISPATCH_CALLS.with(Cell::get),
        resume_invalidate_ns: RESUME_INVALIDATE_NS.with(Cell::get),
        resume_exit_ns: RESUME_EXIT_NS.with(Cell::get),
        resume_suspend_ns: RESUME_SUSPEND_NS.with(Cell::get),
        resume_resolve_ns: RESUME_RESOLVE_NS.with(Cell::get),
        resume_hostcall_ns: RESUME_HOSTCALL_NS.with(Cell::get),
        resume_hostcall_calls: RESUME_HOSTCALL_CALLS.with(Cell::get),
        vi_present_in_executor_calls: VI_PRESENT_IN_EXECUTOR_CALLS.with(Cell::get),
        vi_present_outside_executor_calls: VI_PRESENT_OUTSIDE_EXECUTOR_CALLS.with(Cell::get),
    }
}

/// Accumulate `elapsed` ns and one call against an `FN64_EXECUTOR_SPLIT`
/// counter pair. Saturating: a counter that wrapped would read as a wildly
/// negative delta in the census's `saturating_sub`, which is worse than a
/// pinned maximum.
pub(crate) fn note_executor_split(
    ns: &'static LifecycleCell<u64>,
    calls: Option<&'static LifecycleCell<u64>>,
    elapsed: u64,
) {
    ns.with(|total| total.set(total.get().saturating_add(elapsed)));
    if let Some(calls) = calls {
        calls.with(|c| c.set(c.get().saturating_add(1)));
    }
}

/// Accumulate a non-VI guest-side render-worker join.
fn note_render_join_wait(cause: crate::RenderBatchJoinCause, elapsed: u64) {
    if cause == crate::RenderBatchJoinCause::RdpDeadline {
        RENDER_JOIN_WAIT_RDP_DEADLINE_NS.with(|total| total.set(total.get().saturating_add(elapsed)));
        RENDER_JOIN_RDP_DEADLINE_WAITS.with(|calls| calls.set(calls.get().saturating_add(1)));
        return;
    }
    RENDER_JOIN_WAIT_NS.with(|total| total.set(total.get().saturating_add(elapsed)));
    RENDER_JOIN_WAITS.with(|calls| calls.set(calls.get().saturating_add(1)));
    RENDER_JOIN_WAIT_MAX_NS.with(|max| max.set(max.get().max(elapsed)));
    let (ns, waits) = match cause {
        crate::RenderBatchJoinCause::ViVisibility => {
            unreachable!("VI joins are deliberately untimed")
        }
        crate::RenderBatchJoinCause::LaterGraphics => (
            &RENDER_JOIN_WAIT_LATER_GRAPHICS_NS,
            &RENDER_JOIN_LATER_GRAPHICS_WAITS,
        ),
        crate::RenderBatchJoinCause::DmemDependency => (
            &RENDER_JOIN_WAIT_DMEM_DEPENDENCY_NS,
            &RENDER_JOIN_DMEM_DEPENDENCY_WAITS,
        ),
        crate::RenderBatchJoinCause::LaterGraphicsAndDmemDependency => (
            &RENDER_JOIN_WAIT_LATER_GRAPHICS_AND_DMEM_DEPENDENCY_NS,
            &RENDER_JOIN_LATER_GRAPHICS_AND_DMEM_DEPENDENCY_WAITS,
        ),
        crate::RenderBatchJoinCause::RdpDeadline => {
            unreachable!("retirement-deadline joins are accounted above")
        }
    };
    ns.with(|total| total.set(total.get().saturating_add(elapsed)));
    waits.with(|calls| calls.set(calls.get().saturating_add(1)));
}

/// True when `FN64_EXECUTOR_SPLIT` armed the sub-counters. Callers use this to
/// skip `Instant::now` entirely on an unset run -- the split's timers sit in
/// the hottest loop in the program (274.9 `run_one_step` calls and ~991 guard
/// checkpoints per render field), so "arm the clock and discard the result"
/// is not an acceptable off state.
pub(crate) fn executor_split_enabled() -> bool {
    EXECUTOR_SPLIT.with(Cell::get)
}

/// True when `FN64_RESUME_SPLIT` armed the `resume NET` sub-counters.
///
/// A third level below `PHASE_TIMING` and `EXECUTOR_SPLIT`, gated separately
/// so this instrument's perturbation can be measured by running the level
/// above it alone -- the property that makes "did my instrument distort the
/// shares" an answerable question instead of an assumption.
pub(crate) fn resume_split_enabled() -> bool {
    RESUME_SPLIT.with(Cell::get)
}

/// A walking clock over the phases of one dispatch-loop iteration.
///
/// Reads the clock ONCE per phase boundary and attributes the interval since
/// the previous boundary. A start/stop pair per phase would double the reads
/// and leave an unattributed gap between each stop and the next start, into
/// which the arming cost vanishes -- distorting the SHARES, which perf-method
/// rule 17 identifies as the one quantity that usually survives perturbation.
/// Differencing adjacent boundaries makes the phases contiguous by
/// construction, so they sum to the whole arithmetically.
///
/// Disarmed (`None`) when the gate is unset: no clock is read at all, which is
/// the only acceptable off state for a per-step timer at 278.9 steps/field.
//
// False positive (dead_code): constructed and lapped only from
// recompiled::runners' resume paths, extern-"C"-linked ABI entry points
// reached only from a linked RecompiledFuncs build (same staticlib
// reachability blind spot as active_saved_rcp_interrupt_mask in lib.rs).
#[allow(dead_code)]
pub(crate) struct ResumePhaseClock {
    at: Option<std::time::Instant>,
    /// `SUSPENDED_NS` as of the last lap, so each phase can subtract the time
    /// this stack spent parked inside it.
    suspended_at_lap: u64,
}

// Same staticlib reachability blind spot as the struct definition above.
#[allow(dead_code)]
impl ResumePhaseClock {
    /// Start a walking clock, or a no-op one when the gate is unset.
    pub(crate) fn start() -> Self {
        Self {
            at: resume_split_enabled().then(std::time::Instant::now),
            suspended_at_lap: SUSPENDED_NS.with(Cell::get),
        }
    }

    /// Close the phase that ended here, charging it to `ns`, and open the next.
    ///
    /// **Subtracts time this stack spent suspended.** A phase can yield: guest
    /// code inside `dispatch` calls OS shims that suspend, and there are 16
    /// `suspend_active_coroutine` call sites across this crate reached from
    /// message queues, threads, SI and PFS. A raw wall-clock difference across
    /// any of them charges other threads' work to this phase -- measured as a
    /// `resolve` of 189.7 ms/field inside a 31.3 ms field, and a negative
    /// closure gap. Bracketing each call site was tried and is infeasible:
    /// they are reached from arbitrary guest code, not from a fixed set of
    /// seams. Correcting at the clock instead handles every path, including
    /// ones added later.
    ///
    /// `calls` is incremented only for phases whose per-call cost is wanted;
    /// most phases run exactly once per step, so their call count is the step
    /// count and a separate counter would be redundant.
    pub(crate) fn lap(
        &mut self,
        ns: &'static LifecycleCell<u64>,
        calls: Option<&'static LifecycleCell<u64>>,
    ) {
        let Some(previous) = self.at else {
            return;
        };
        let now = std::time::Instant::now();
        let wall = now.saturating_duration_since(previous).as_nanos() as u64;
        let suspended_now = SUSPENDED_NS.with(Cell::get);
        let parked = suspended_now.saturating_sub(self.suspended_at_lap);
        note_executor_split(ns, calls, wall.saturating_sub(parked));
        self.at = Some(now);
        self.suspended_at_lap = suspended_now;
    }
}

/// Total nanoseconds this thread has spent suspended inside
/// `suspend_active_coroutine`, accumulated only when `FN64_RESUME_SPLIT` is
/// armed. Read by [`ResumePhaseClock::lap`] to subtract parked time from the
/// phase that was running when the yield happened.
///
/// A running total rather than a flag because suspends nest and repeat: one
/// phase can yield many times, and only the SUM matters to the subtraction.
pub(crate) fn note_suspended_ns(elapsed: u64) {
    SUSPENDED_NS.with(|total| total.set(total.get().saturating_add(elapsed)));
}

/// Total accumulated recompiled-audio-ucode time (ns) and call count since
/// boot, for perf profiling. Only nonzero when `FN64_AUDIO_UCODE_TIMING` is set.
pub fn audio_ucode_timing() -> (u64, u64) {
    (
        AUDIO_UCODE_NS.with(|c| c.get()),
        AUDIO_UCODE_CALLS.with(|c| c.get()),
    )
}

/// Forward the exact device-owned AI DAC period to the registered backend so
/// its producer-side resample ratio does not discard the fractional rate.
/// The floored `osAiSetFrequency` return remains compatibility telemetry.
/// No-op when no backend is registered.
pub(crate) fn notify_audio_sample_period(period: fn64_runtime::device::AiSamplePeriod) {
    let sample_rate_hz = period.floor_hz();
    AUDIO_GUEST_RATE.with(|cell| cell.set(sample_rate_hz));
    let changed = AUDIO_SAMPLE_PERIOD.with(|cell| cell.replace(Some(period)) != Some(period));
    if changed {
        // The carried remainder uses denominator `CPU_CLOCK_HZ * dacrate_plus_one`,
        // so reset it only on an actual sample-rate discontinuity.
        AUDIO_IDLE_CYCLE_REMAINDER.with(|cell| cell.set(0));
    }
    AUDIO_BACKEND.with(|cell| {
        if let Some(backend) = cell.borrow_mut().as_mut() {
            backend.set_sample_period(period);
        }
    });
}

/// Clear only the active AI-idle start cursor across ordinary DMA boundaries,
/// preserving the exact fractional remainder so repeated short idle gaps do
/// not lose sub-sample audio time.
fn clear_audio_idle_cursor() {
    AUDIO_IDLE_SINCE_CYCLE.with(|cell| cell.set(None));
}

/// Clear host-only AI-idle silence pacing cursors and rational remainder on
/// timeline reset, save-state load, or backend replacement.
pub(crate) fn reset_audio_idle_silence_tracking() {
    AUDIO_IDLE_SINCE_CYCLE.with(|cell| cell.set(None));
    AUDIO_IDLE_CYCLE_REMAINDER.with(|cell| cell.set(0));
}

/// Record the emulated cycle at which the AI FIFO drained empty so host audio
/// playback receives digital silence matching hardware DAC output during
/// guest scene transitions instead of starving the output ring.
pub(crate) fn note_audio_dma_completed_idle(cycle: u64) {
    AUDIO_IDLE_SINCE_CYCLE.with(|cell| {
        if cell.get().is_none() {
            cell.set(Some(cycle));
        }
    });
}

/// Deliver host-only digital silence covering `[idle_since, until_cycle]`
/// whenever the guest AI FIFO has been idle. When `end_idle` is true (a new
/// AI DMA is about to be admitted), clears the idle cursor after flushing while
/// retaining the fractional remainder so chronological order remains
/// `[prior DMA] -> [idle silence] -> [new DMA]` without cumulative drift.
pub(crate) fn flush_audio_idle_silence_to(until_cycle: u64, end_idle: bool) {
    let Some(idle_since) = AUDIO_IDLE_SINCE_CYCLE.with(Cell::get) else {
        return;
    };
    let elapsed_cycles = until_cycle.saturating_sub(idle_since);
    let guest_frames = if elapsed_cycles == 0 {
        0
    } else if let Some(period) = AUDIO_SAMPLE_PERIOD.with(Cell::get) {
        let remainder = AUDIO_IDLE_CYCLE_REMAINDER.with(Cell::get);
        let num = u128::from(elapsed_cycles)
            .saturating_mul(u128::from(period.video_clock_hz()))
            .saturating_add(remainder);
        let den = u128::from(fn64_runtime::CPU_CLOCK_HZ)
            .saturating_mul(u128::from(period.dacrate_plus_one()));
        let frames = usize::try_from(num / den).unwrap_or(usize::MAX);
        let next_remainder = num % den;
        AUDIO_IDLE_CYCLE_REMAINDER.with(|cell| cell.set(next_remainder));
        frames
    } else {
        0
    };
    if end_idle {
        clear_audio_idle_cursor();
    } else if until_cycle > idle_since {
        AUDIO_IDLE_SINCE_CYCLE.with(|cell| cell.set(Some(until_cycle)));
    }
    if guest_frames > 0 {
        AUDIO_BACKEND.with(|cell| {
            if let Some(backend) = cell.borrow_mut().as_mut() {
                if let Err(error) = backend.queue_idle_silence(guest_frames) {
                    AUDIO_LAST_ERROR.with(|last| last.replace(Some(error.to_string())));
                }
            }
        });
    }
}

pub(crate) fn notify_audio_dma_started(start: fn64_runtime::AiDmaStart) {
    clear_audio_idle_cursor();
    AUDIO_BACKEND.with(|cell| {
        if let Some(backend) = cell.borrow_mut().as_mut() {
            backend.notify_dma_started(start).unwrap_or_else(|error| {
                panic!(
                    "AI DMA {} became active but host playback could not start: {error}",
                    start.id.get()
                )
            });
        }
    });
}

pub(crate) fn notify_audio_dma_retimed(id: fn64_runtime::AiDmaId) {
    AUDIO_BACKEND.with(|cell| {
        if let Some(backend) = cell.borrow_mut().as_mut() {
            backend.notify_dma_retimed(id);
        }
    });
}



/// Register the audio backend `osAiSetNextBuffer_recomp` delivers finished AI
/// PCM through, and the rdram buffer length it may safely read. This covers
/// sample delivery, not ucode execution.
pub fn set_audio_backend(backend: Box<dyn AudioBackend>, rdram_len: usize) {
    assert_eq!(
        backend.host_execution_probe_enabled(),
        backend.host_execution_probe().is_some(),
        "audio backend host-execution probe capability is internally inconsistent"
    );
    HOST_EXECUTION_PROBE_ENABLED.with(|enabled| {
        enabled.set(backend.host_execution_probe_enabled());
    });
    AUDIO_BACKEND.with(|cell| cell.replace(Some(backend)));
    reset_audio_idle_silence_tracking();
    set_audio_rdram_len(rdram_len);
}

/// Stop and drop the terminal host audio producer while retaining its
/// content-free diagnostic transport for one final consumer-side drain.
///
/// Exact interleaving closed: a realtime callback could previously publish
/// after the shell's final drain but before trace sealing. Taking and dropping
/// the backend first destroys the callback owner; only then may the shell
/// drain the returned probe and seal complete telemetry. This is terminal host
/// teardown, not guest-visible AI behavior; the process-exit caller must not
/// register or use another backend afterward.
#[derive(Clone, Debug, Default)]
pub struct TerminalAudioProbes {
    pub host_execution: Option<fn64_audio::HostExecutionProbe>,
    pub buffer: Option<fn64_audio::AudioBufferProbe>,
}

pub fn stop_audio_backend_for_process_exit() -> TerminalAudioProbes {
    HOST_EXECUTION_PROBE_ENABLED.with(|enabled| enabled.set(false));
    reset_audio_idle_silence_tracking();
    let backend = AUDIO_BACKEND.with(|cell| cell.borrow_mut().take());
    let probes = backend
        .as_ref()
        .map_or_else(TerminalAudioProbes::default, |backend| {
            TerminalAudioProbes {
                host_execution: backend.host_execution_probe(),
                buffer: backend.buffer_probe(),
            }
        });
    drop(backend);
    probes
}

/// Register the shared RDRAM bound for AI-buffer validation and live PCM
/// evidence even when no host output device is available.
pub fn set_audio_rdram_len(rdram_len: usize) {
    AUDIO_RDRAM_LEN.with(|cell| cell.set(rdram_len));
}

/// The most recent registered audio backend's `queue_samples` error from an AI
/// buffer submission. `None` if no AI buffer has been delivered yet, the last
/// one succeeded, or no backend is registered. Mirrors `last_render_error`.
pub fn last_audio_error() -> Option<String> {
    AUDIO_LAST_ERROR.with(|cell| cell.borrow().clone())
}

/// Register the graphics backend `osSpTaskStartGo_recomp` dispatches
/// `M_GFXTASK` submissions to, and the RDRAM buffer length it may safely
/// read. The host must separately call [`crate::register_process_rdram`] (or
/// [`crate::boot_thread0`], which performs that registration) before the
/// first VI retrace. `rdram_len` must match that allocation's size; a mismatch
/// is a caller bug. This compatibility entry point
/// intentionally selects [`GraphicsTaskExecutionPolicy::HleOptimized`]; a
/// caller making an accuracy claim must use [`set_render_backend_with_policy`]
/// and opt in explicitly.
pub fn set_render_backend(backend: Box<dyn FullBackend>, rdram_len: usize) {
    set_render_backend_with_policy(
        backend,
        rdram_len,
        GraphicsTaskExecutionPolicy::HleOptimized,
    );
}

/// Register a graphics backend and choose how graphics microcode executes.
///
/// Use [`GraphicsTaskExecutionPolicy::LleAccuracy`] for release/parity evidence
/// that must execute the ROM's loaded RSP program rather than an HLE model.
/// [`set_render_backend`] intentionally preserves the historical optimized
/// policy for interactive shells and callers whose performance contract has
/// not opted into LLE.
pub fn set_render_backend_with_policy(
    backend: Box<dyn FullBackend>,
    rdram_len: usize,
    policy: GraphicsTaskExecutionPolicy,
) {
    assert!(!lle_poll_pending(), "cannot replace the renderer while RSP microcode is polling");
    HLE_RENDER_CONTINUATION.with(|cell| {
        assert!(
            cell.borrow().is_none(),
            "set_render_backend_with_policy: cannot replace a backend that owns an HLE continuation"
        );
    });
    ASYNC_LLE_RENDER_CONTINUATION.with(|cell| {
        assert!(
            cell.borrow().is_none(),
            "set_render_backend_with_policy: cannot replace a backend with an outstanding raw-DPC worker"
        );
    });
    RENDER_BACKEND.with(|cell| cell.replace(Some(RegisteredRenderBackend::Local(backend))));
    PENDING_PRESENTED_SOURCE_FIELD.with(|cell| cell.borrow_mut().take());
    PENDING_PRESENTED_POST_VI_FIELD.with(|cell| cell.borrow_mut().take());
    RDRAM_LEN.with(|cell| cell.set(rdram_len));
    GRAPHICS_TASK_EXECUTION_POLICY.with(|cell| cell.set(policy));
}

/// Register a `Send` backend whose owned raw-DPC task batches may execute on
/// the dedicated renderer worker. Guest code, RDRAM publication, device
/// completion, and presentation remain on the emulation thread.
pub fn set_threaded_render_backend(backend: Box<dyn FullBackend + Send>, rdram_len: usize) {
    assert!(!lle_poll_pending(), "cannot replace the renderer while RSP microcode is polling");
    HLE_RENDER_CONTINUATION.with(|cell| {
        assert!(
            cell.borrow().is_none(),
            "set_threaded_render_backend: cannot replace a backend that owns an HLE continuation"
        );
    });
    ASYNC_LLE_RENDER_CONTINUATION.with(|cell| {
        assert!(
            cell.borrow().is_none(),
            "set_threaded_render_backend: cannot replace a backend with an outstanding raw-DPC worker"
        );
    });
    RENDER_BACKEND.with(|cell| {
        cell.replace(Some(RegisteredRenderBackend::Threaded(
            ThreadedRenderBackend::new(backend),
        )))
    });
    PENDING_PRESENTED_SOURCE_FIELD.with(|cell| cell.borrow_mut().take());
    PENDING_PRESENTED_POST_VI_FIELD.with(|cell| cell.borrow_mut().take());
    RDRAM_LEN.with(|cell| cell.set(rdram_len));
    GRAPHICS_TASK_EXECUTION_POLICY.with(|cell| cell.set(GraphicsTaskExecutionPolicy::HleOptimized));
}

/// The most recent registered backend's `process_task` error, if the last
/// `M_GFXTASK` dispatch failed. `None` if no gfx task has run yet, the last
/// one succeeded, or no backend is registered at all. A test/harness
/// observability hook -- see `set_render_backend`'s doc comment.
pub fn last_render_error() -> Option<String> {
    RENDER_LAST_ERROR.with(|cell| cell.borrow().clone())
}

/// Register the ABI-owned half of a T4 production raw-DPC session, paired at
/// construction (`fn64_render::new_raw_dpc_roles`) with the currently
/// registered `RENDER_BACKEND`'s own `RawDpcBackendAuthority`. The caller
/// (a shell or test harness, never `fn64-abi` itself) is responsible for
/// constructing both halves from the same role split and registering the
/// backend half through `set_render_backend`/`set_render_backend_with_policy`
/// first or in the same setup step; this crate has no way to check that the
/// two halves it holds actually came from the same split, because doing so
/// would require naming a concrete backend constructor here.
///
/// While a session is registered, `task_dispatch::dispatch_dpc_submission`/
/// `dispatch_captured_raw_rdp` route raw-DPC ingress through the
/// plan/execute/publish production seam (`RenderBackend::plan_raw_dpc` ->
/// `RawDpcAbiSession::finalize_and_submit` -> `RenderBackend::execute_raw_dpc`
/// -> `RawDpcAbiSession::commit_zero_guest_writes` ->
/// `RawDpcAbiSession::seal_publication` -> `RenderBackend::publish_raw_dpc`)
/// instead of the legacy atomic `process_rdp_commands` call. Registering
/// `None` (the default) or calling `clear_raw_dpc_session` restores the
/// legacy path unconditionally -- required for `Rt64Backend` and any other
/// backend that never implements the plan/execute/publish trio.
pub fn set_raw_dpc_session(session: fn64_render::RawDpcAbiSession) {
    rsp_commit::clear_gpu_resident_ranges();
    RAW_DPC_SESSION.with(|cell| cell.replace(Some(session)));
}

/// Drop a registered raw-DPC session, restoring the legacy atomic
/// `process_rdp_commands` routing for subsequent raw-DPC ingress. A no-op if
/// none is registered.
pub fn clear_raw_dpc_session() {
    rsp_commit::clear_gpu_resident_ranges();
    RAW_DPC_SESSION.with(|cell| cell.replace(None));
}

/// Apply one complete typed runtime-settings image to the registered renderer.
///
/// Interactive hosts call this only between guest/frame pumps. An HLE task
/// continuation proves the renderer is mid-operation, so changing its
/// resources at that boundary is rejected instead of racing continuation
/// state. The backend remains owned here; callers do not downcast it.
pub fn apply_render_runtime_settings(
    settings: &fn64_render::RenderRuntimeSettings,
) -> Result<fn64_render::RenderSettingsApply, fn64_render::RenderError> {
    if HLE_RENDER_CONTINUATION.with(|cell| cell.borrow().is_some()) {
        return Err(fn64_render::RenderError::Backend {
            backend: "render-runtime-settings",
            reason: "an HLE renderer continuation is still live".into(),
        });
    }
    if async_lle_render_pending() {
        return Err(fn64_render::RenderError::Backend {
            backend: "render-runtime-settings",
            reason: "a raw-DPC renderer worker is still live".into(),
        });
    }
    RENDER_BACKEND.with(|cell| {
        let mut registered = cell.borrow_mut();
        let backend = registered
            .as_mut()
            .ok_or(fn64_render::RenderError::NotReady(
                "apply_render_runtime_settings: no render backend registered",
            ))?;
        let result = backend
            .backend_mut("apply_render_runtime_settings")
            .apply_runtime_settings(settings);
        RENDER_LAST_ERROR.with(|last| {
            last.replace(result.as_ref().err().map(ToString::to_string));
        });
        result
    })
}

/// Consume the pending batch's diagnostic metadata at the terminal process
/// boundary without advancing renderer or guest work.
///
/// A bounded host run may stop at the committed boundary represented by an
/// HLE continuation. Process exit abandons that token before dropping the
/// renderer that owns its continuation state; it must not resume guest or
/// renderer work merely to reach a more convenient teardown point.
pub fn take_process_exit_render_batch_incomplete_observation(
) -> Option<crate::RenderBatchIncompleteObservation> {
    crate::render_observation::record_process_exit_pending_render_batch_dp(crate::emulated_now());
    ASYNC_LLE_RENDER_CONTINUATION.with(|cell| {
        let mut pending = cell.borrow_mut();
        let observation = pending.as_mut()?.take_render_observation()?;
        // Exact terminal interleaving: consume only the diagnostic metadata.
        // The continuation and renderer worker remain untouched; polling here
        // could publish guest writes or device completion solely for tracing.
        Some(
            observation
                .into_incomplete(crate::RenderBatchIncompleteReason::ProcessExitBeforeCompletion),
        )
    })
}

/// Consume only guest-task diagnostic ownership at process exit.
///
/// Neither renderer continuation is advanced. Each admission still receives
/// one explicit terminal envelope, but unavailable worker evidence remains
/// unavailable instead of being inferred from readiness or backend policy.
pub fn take_process_exit_guest_task_observations() -> Vec<crate::GuestTaskObservation> {
    let mut observations = Vec::with_capacity(2);
    if let Some(observation) = take_poll_observation() {
        observations.push(observation.complete(
            crate::GuestTaskOutcome::AbandonedAtProcessExit,
            crate::emulated_now(),
            crate::GuestRspDispatchLane::Interpreted,
            crate::GuestTaskRdpExecution::Unavailable,
            crate::GuestTaskQueueIdentity::NotApplicable,
            crate::RenderBatchHostThread::Emulation,
            None,
        ));
    }
    HLE_RENDER_CONTINUATION.with(|cell| {
        let mut pending = cell.borrow_mut();
        let Some(pending) = pending.as_mut() else {
            return;
        };
        let Some(observation) = pending.guest_task_observation.take() else {
            return;
        };
        observations.push(observation.complete(
            crate::GuestTaskOutcome::AbandonedAtProcessExit,
            crate::emulated_now(),
            crate::GuestRspDispatchLane::Translated,
            crate::GuestTaskRdpExecution::Unavailable,
            crate::GuestTaskQueueIdentity::NotApplicable,
            crate::RenderBatchHostThread::Emulation,
            None,
        ));
    });
    ASYNC_LLE_RENDER_CONTINUATION.with(|cell| {
        if let Some(observation) = cell
            .borrow_mut()
            .as_mut()
            .and_then(ScheduledRawDpcTaskBatch::take_process_exit_guest_task_observation)
        {
            observations.push(observation);
        }
    });
    observations
}

/// Stop and drop all registered host backends while the caller's RDRAM
/// allocation is still live, joining and terminating any `fn64-rdp` worker
/// thread. Shared by both process exit and in-process session teardown.
pub(crate) fn drop_backends() {
    abandon_lle_poll();
    HOST_EXECUTION_PHASE_EPOCH.with(|epoch| {
        let next = epoch
            .get()
            .checked_add(1)
            .expect("fn64 host execution phase epoch overflow");
        epoch.set(next);
    });
    let mut render_backend = RENDER_BACKEND.with(|cell| cell.borrow_mut().take());
    RAW_GFX_PRESENTATION_HEADER.with(|cell| cell.borrow_mut().take());
    let raw_dpc_session = RAW_DPC_SESSION.with(|cell| cell.borrow_mut().take());
    HOST_EXECUTION_PROBE_ENABLED.with(|enabled| enabled.set(false));
    let audio_backend = AUDIO_BACKEND.with(|cell| cell.borrow_mut().take());
    let audio_stream_dump = AUDIO_PCM_STREAM_DUMP.with(|cell| cell.borrow_mut().take());
    let hle_continuation = HLE_RENDER_CONTINUATION.with(|cell| cell.borrow_mut().take());
    let async_lle_continuation =
        ASYNC_LLE_RENDER_CONTINUATION.with(|cell| cell.borrow_mut().take());
    RDRAM_LEN.with(|cell| cell.set(0));
    AUDIO_RDRAM_LEN.with(|cell| cell.set(0));
    drop(hle_continuation);
    drop(async_lle_continuation);
    drop(audio_stream_dump);
    drop(audio_backend);
    drop(raw_dpc_session);
    if let Some(backend) = render_backend.as_mut() {
        backend.finish_worker_for_shutdown();
    }
    drop(render_backend);
}

/// Stop and drop all registered host backends, join the persistent `fn64-rdp`
/// worker thread (if any), and reset every task-dispatch TLS slot to its
/// pristine initial value for in-process session switching.
///
/// If a render worker panicked and `ThreadedRenderBackend::drop` re-raises it,
/// all task-dispatch TLS slots are still reset before propagating the panic.
pub(crate) fn reset_task_dispatch_for_session() {
    let drop_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(drop_backends));

    PENDING_PRESENTED_SOURCE_FIELD.with(|cell| cell.borrow_mut().take());
    NEXT_PRESENTED_SOURCE_FIELD_GENERATION.with(|cell| cell.set(0));
    PENDING_PRESENTED_POST_VI_FIELD.with(|cell| cell.borrow_mut().take());
    NEXT_PRESENTED_POST_VI_FIELD_GENERATION.with(|cell| cell.set(0));
    GRAPHICS_TASK_EXECUTION_POLICY.set(GraphicsTaskExecutionPolicy::HleOptimized);
    RENDER_LAST_ERROR.with(|cell| cell.borrow_mut().take());
    reset_unwind_refused_dpc_cancellations();
    reset_batch_requests();
    RAW_DPC_STAGING_SCRATCH.with(|cell| *cell.borrow_mut() = Vec::new());

    AUDIO_LAST_ERROR.with(|cell| cell.borrow_mut().take());
    AUDIO_UCODE_NS.with(|cell| cell.set(0));
    AUDIO_UCODE_CALLS.with(|cell| cell.set(0));
    AUDIO_TASK_DUMP.with(|cell| cell.set(AudioTaskDumpState { seen: 0, dumped: false }));
    AUDIO_PCM_DUMPED.with(|cell| cell.set(false));
    AUDIO_OUTPUT_STATS.with(|cell| cell.set(AudioOutputStats::new()));
    AUDIO_DIGEST_CAPTURE.with(|cell| cell.borrow_mut().take());
    AUDIO_SAMPLE_SCRATCH.with(|cell| *cell.borrow_mut() = Vec::new());
    AUDIO_GUEST_RATE.with(|cell| cell.set(0));
    AUDIO_SAMPLE_PERIOD.with(|cell| cell.set(None));
    reset_audio_idle_silence_tracking();
    AUDIO_UCODE_FN.with(|cell| cell.set(None));

    RSP_SEGMENTS.set(RspSegments::default());
    NESTED_STAGE_NS.set(0);
    NATIVE_IMAGE_NS.set(0);
    RSP_IMAGE_NS.set(0);
    EXECUTOR_NS.with(|cell| cell.set(0));
    EXECUTOR_CALLS.with(|cell| cell.set(0));
    EXEC_MIRROR_NS.with(|cell| cell.set(0));
    EXEC_MIRROR_CALLS.with(|cell| cell.set(0));
    EXEC_RESUME_NS.with(|cell| cell.set(0));
    EXEC_DEVTIME_NS.with(|cell| cell.set(0));
    EXEC_GUARD_SUSPEND_NS.with(|cell| cell.set(0));
    EXEC_GUARD_SUSPEND_CALLS.with(|cell| cell.set(0));
    EXEC_GUARD_DEVICE_NS.with(|cell| cell.set(0));
    EXEC_GUARD_DEVICE_CALLS.with(|cell| cell.set(0));
    RESUME_RECONCILE_NS.with(|cell| cell.set(0));
    RESUME_RECONCILE_CALLS.with(|cell| cell.set(0));
    RESUME_COP0_NS.with(|cell| cell.set(0));
    RESUME_DISPATCH_NS.with(|cell| cell.set(0));
    RESUME_DISPATCH_CALLS.with(|cell| cell.set(0));
    RESUME_INVALIDATE_NS.with(|cell| cell.set(0));
    RESUME_EXIT_NS.with(|cell| cell.set(0));
    RESUME_SUSPEND_NS.with(|cell| cell.set(0));
    RESUME_RESOLVE_NS.with(|cell| cell.set(0));
    RESUME_HOSTCALL_NS.with(|cell| cell.set(0));
    RESUME_HOSTCALL_CALLS.with(|cell| cell.set(0));
    SUSPENDED_NS.with(|cell| cell.set(0));
    INSIDE_RUN_ONE_STEP.with(|cell| cell.set(false));
    VI_PRESENT_IN_EXECUTOR_CALLS.with(|cell| cell.set(0));
    VI_PRESENT_OUTSIDE_EXECUTOR_CALLS.with(|cell| cell.set(0));
    GFX_NS.with(|cell| cell.set(0));
    GFX_CALLS.with(|cell| cell.set(0));
    GFX_LLE_NS.with(|cell| cell.set(0));
    GFX_LLE_CALLS.with(|cell| cell.set(0));
    GFX_LLE_RSP_NS.with(|cell| cell.set(0));
    GFX_LLE_RDP_NS.with(|cell| cell.set(0));
    RENDER_JOIN_WAIT_NS.with(|cell| cell.set(0));
    RENDER_JOIN_WAITS.with(|cell| cell.set(0));
    RENDER_JOIN_WAIT_LATER_GRAPHICS_NS.with(|cell| cell.set(0));
    RENDER_JOIN_LATER_GRAPHICS_WAITS.with(|cell| cell.set(0));
    RENDER_JOIN_WAIT_DMEM_DEPENDENCY_NS.with(|cell| cell.set(0));
    RENDER_JOIN_DMEM_DEPENDENCY_WAITS.with(|cell| cell.set(0));
    RENDER_JOIN_WAIT_LATER_GRAPHICS_AND_DMEM_DEPENDENCY_NS.with(|cell| cell.set(0));
    RENDER_JOIN_LATER_GRAPHICS_AND_DMEM_DEPENDENCY_WAITS.with(|cell| cell.set(0));
    RENDER_JOIN_WAIT_RDP_DEADLINE_NS.with(|cell| cell.set(0));
    RENDER_JOIN_RDP_DEADLINE_WAITS.with(|cell| cell.set(0));
    RENDER_JOIN_WAIT_MAX_NS.with(|cell| cell.set(0));
    AUDIO_DISPATCH_NS.with(|cell| cell.set(0));
    AUDIO_DISPATCH_CALLS.with(|cell| cell.set(0));
    VI_PRESENT_NS.with(|cell| cell.set(0));
    VI_PRESENT_CALLS.with(|cell| cell.set(0));
    AUDIO_LLE_NS.with(|cell| cell.set(0));
    AUDIO_LLE_CALLS.with(|cell| cell.set(0));
    AUDIO_LLE_RSP_NS.with(|cell| cell.set(0));

    WORKER_PHASE_TOTALS.with(|totals| {
        *totals
            .lock()
            .expect("worker phase totals mutex poisoned during session teardown") =
            WorkerPhaseTotals::default();
    });
    RDP_DEADLINE_STALLS.with(|cell| cell.set(0));
    RDP_DEADLINE_STALL_NS.with(|cell| cell.set(0));
    VI_JOIN_SKIPS.with(|cell| cell.set(0));
    VI_CONCURRENT_PRESENTS.with(|cell| cell.set(0));

    #[cfg(feature = "render-test-support")]
    {
        let _ = clear_before_blocking_render_join_hook();
    }

    super::reset_rsp_writer_trace_for_session();
    super::reset_rsp_commit_diagnostics_for_session();
    super::reset_xbus_dump_index_for_session();
    rdp_cost_shadow::end_session();
    rdp_work::forget_drawing_state();

    if let Err(payload) = drop_result {
        std::panic::resume_unwind(payload);
    }
}

/// Capture the registered backend's most recent completed presentation for a
/// fixed-cycle release report. This deliberately goes through the owned
/// `RenderBackend` seam: a host neither downcasts the backend nor reaches into
/// RT64 after registration. Unsupported capture and a missing presentation
/// remain typed errors.
pub fn capture_render_release_frame(
) -> Result<fn64_render::RenderReleaseCapture, fn64_render::RenderError> {
    capture_render_release_frame_into(&mut Vec::new())
}

/// Capture through the registered backend while offering an allocation from
/// an earlier capture for reuse. A successful result owns the allocation;
/// callers recover it with `RenderReleaseCapture::pixels.into_bytes()` after
/// presenting or hashing the image. Errors leave `reuse` owned by the caller.
pub fn capture_render_release_frame_into(
    reuse: &mut Vec<u8>,
) -> Result<fn64_render::RenderReleaseCapture, fn64_render::RenderError> {
    if HLE_RENDER_CONTINUATION.with(|cell| cell.borrow().is_some()) {
        return Err(fn64_render::RenderError::Backend {
            backend: "render-release-capture",
            reason: "an HLE renderer continuation is still live".into(),
        });
    }
    if async_lle_render_pending() {
        return Err(fn64_render::RenderError::Backend {
            backend: "render-release-capture",
            reason: "a raw-DPC renderer worker is still live".into(),
        });
    }
    RENDER_BACKEND.with(|cell| {
        let mut registered = cell.borrow_mut();
        let backend = registered
            .as_mut()
            .ok_or(fn64_render::RenderError::NotReady(
                "capture_render_release_frame: no render backend registered",
            ))?;
        let result = backend
            .backend_mut("capture_render_release_frame")
            .release_capture_into(reuse);
        RENDER_LAST_ERROR.with(|last| {
            last.replace(result.as_ref().err().map(ToString::to_string));
        });
        result
    })
}

/// Inspect the registered renderer's effective managed target geometry.
/// Unlike release capture, this diagnostic may wait renderer workers idle and
/// therefore belongs in explicit probes rather than an interactive frame loop.
pub fn render_target_diagnostic(
) -> Result<fn64_render::RenderTargetDiagnostic, fn64_render::RenderError> {
    if HLE_RENDER_CONTINUATION.with(|cell| cell.borrow().is_some()) {
        return Err(fn64_render::RenderError::Backend {
            backend: "render-target-diagnostic",
            reason: "an HLE renderer continuation is still live".into(),
        });
    }
    if async_lle_render_pending() {
        return Err(fn64_render::RenderError::Backend {
            backend: "render-target-diagnostic",
            reason: "a raw-DPC renderer worker is still live".into(),
        });
    }
    RENDER_BACKEND.with(|cell| {
        let mut registered = cell.borrow_mut();
        registered
            .as_mut()
            .ok_or(fn64_render::RenderError::NotReady(
                "render_target_diagnostic: no render backend registered",
            ))?
            .backend_mut("render_target_diagnostic")
            .render_target_diagnostic()
    })
}

/// Snapshot the concrete registered backend and graphics execution policy.
/// The backend self-reports through the trait object; callers cannot attach a
/// separate label after registration.
pub fn render_environment_evidence_snapshot() -> RenderEnvironmentEvidenceSnapshot {
    assert!(
        HLE_RENDER_CONTINUATION.with(|cell| cell.borrow().is_none()),
        "render environment evidence cannot omit a live HLE renderer continuation"
    );
    assert!(
        !async_lle_render_pending(),
        "render environment evidence cannot omit a live raw-DPC renderer worker"
    );
    let backend = RENDER_BACKEND.with(|cell| {
        cell.borrow().as_ref().map_or(
            fn64_render::RenderBackendEvidence::Unidentified,
            |backend| {
                backend
                    .backend("render_environment_evidence_snapshot")
                    .release_environment()
            },
        )
    });
    RenderEnvironmentEvidenceSnapshot {
        backend,
        execution_policy: GRAPHICS_TASK_EXECUTION_POLICY.with(Cell::get),
    }
}

/// Real translated audio-ucode function signature. Matches RSPRecomp's
/// generated `RspExitReason <name>(uint8_t* rdram, uint32_t)` shape, but the
/// second `u32` carries the **OSTask rdram offset** (`osSpTaskYielded_recomp`
/// passes `o`), not the ucode-text address: a recompiled ucode bakes its own
/// IMEM text in and instead needs the task structure to seed its RSP DMEM
/// (rspboot loads the 64-byte OSTask into DMEM 0xFC0; the audio ucode reads
/// `ucode_data`@0x18 from there). `RspExitReason` is an RSPRecomp-defined enum
/// this crate accepts only at the public BREAK discriminant (`0`) -- a plain
/// `u32` return keeps the generated module's enum out of this ABI.
pub type AudioUcodeFn = unsafe extern "C" fn(*mut u8, u32) -> u32;



pub(crate) fn reset_audio_task_execution_for_rom(
    boot: Option<fn64_audio::rsp::runtime::RspArchitecturalState>,
) {
    with_host(|host| {
        host.rsp_interpreter_state = boot.map_or(
            RspInterpreterStateEvidenceSnapshot::Reset,
            RspInterpreterStateEvidenceSnapshot::Exact,
        );
        host.audio_task_execution = AudioTaskExecutionPolicy::Unconfigured;
        host.audio_task_execution_admitted = false;
        host.audio_task_execution_started = false;
    });
    AUDIO_UCODE_FN.with(|cell| cell.set(None));
}

pub(crate) fn install_audio_task_execution(
    policy: AudioTaskExecutionPolicy,
    callback: Option<AudioUcodeFn>,
) {
    assert_no_legacy_env_vars();
    assert_ne!(policy, AudioTaskExecutionPolicy::Unconfigured);
    assert_eq!(
        matches!(policy, AudioTaskExecutionPolicy::Translated { .. }),
        callback.is_some(),
        "translated audio execution must own exactly one callback"
    );
    with_host(|host| {
        assert!(
            host.rom_installed,
            "audio task execution policy requires an installed ROM"
        );
        assert_eq!(
            host.audio_task_execution,
            AudioTaskExecutionPolicy::Unconfigured,
            "audio task execution policy was already installed for this ROM as {:?}",
            host.audio_task_execution
        );
        assert!(
            !host.audio_task_execution_admitted && !host.audio_task_execution_started,
            "audio task execution policy cannot be installed after an audio task was admitted"
        );
        host.audio_task_execution = policy;
    });
    AUDIO_UCODE_FN.with(|cell| cell.set(callback));
}

/// Atomically register a translated audio ucode and its exact host artifact
/// identity. The identity distinguishes executable configurations but does not
/// prove a correspondence with arbitrary live IMEM; release evidence uses LLE.
///
/// # Safety
/// `f` must have the real `RspExitReason(uint8_t*, uint32_t)` signature
/// RSPRecomp generates and must remain valid for the process's lifetime
/// (true for a file-scope C function with static storage duration, which is
/// what RSPRecomp emits). `artifact_sha256` must identify the exact translated
/// module containing `f`.
pub unsafe fn set_translated_audio_ucode(f: AudioUcodeFn, artifact_sha256: [u8; 32]) {
    assert_ne!(
        artifact_sha256, [0; 32],
        "translated audio artifact identity cannot be all zero"
    );
    install_audio_task_execution(
        AudioTaskExecutionPolicy::Translated { artifact_sha256 },
        Some(f),
    );
}

/// Execute every admitted audio microcode instruction through the clean-room
/// RSP interpreter.
pub fn set_audio_task_lle_accuracy() {
    install_audio_task_execution(AudioTaskExecutionPolicy::LleAccuracy, None);
}

/// Explicitly skip audio synthesis for render-only diagnostic probes.
/// Fixed-cycle release evidence rejects this policy.
pub fn set_audio_task_diagnostic_skip() {
    install_audio_task_execution(AudioTaskExecutionPolicy::DiagnosticSkip, None);
}

pub(crate) fn require_audio_task_execution_policy(
    task_addr: RdramAddr,
    header: &OsTaskHeader,
) -> AudioTaskExecutionPolicy {
    debug_assert_eq!(header.task_type, M_AUDTASK);
    let policy = with_host(|host| {
        host.audio_task_execution_started = true;
        host.audio_task_execution
    });
    if policy == AudioTaskExecutionPolicy::Unconfigured {
        let context = format!(
            "task={:#010x} type={} ucode={:#010x}/size={:#x}",
            task_addr.offset(),
            header.task_type,
            header.ucode,
            header.ucode_size
        );
        fn64_runtime::record_unsupported_event(
            fn64_runtime::UnsupportedSubsystem::Audio,
            "audio.task.missing-execution-policy",
            context.clone(),
            Some(fn64_runtime::Cycles::new(crate::sim_time())),
            fn64_runtime::UnsupportedDisposition::LoudTrap,
        );
        panic!("audio.task.missing-execution-policy: {context}")
    }
    policy
}

/// Read the public libultra manual's documented `OSTask_t` field layout
/// (see `osSpTaskYielded_recomp`'s doc comment for the byte offsets) out of
/// `rdram` at `base` (already an rdram-relative offset, not a raw vram/gpr
/// value -- callers translate first via `RdramAddr`).
///
/// # Safety
/// `rdram` must be valid for at least `base + 0x40` bytes.
pub(crate) unsafe fn read_os_task_header(rdram: *mut u8, base: usize) -> OsTaskHeader {
    // Native byte order, matching MEM_W's real semantics -- see
    // `read_stack_word`'s doc comment for the full correction this wave made.
    let w = |off: usize| -> u32 {
        let mut b = [0u8; 4];
        unsafe { std::ptr::copy_nonoverlapping(rdram.add(base + off), b.as_mut_ptr(), 4) };
        u32::from_ne_bytes(b)
    };
    os_task_header_from_words(w)
}

pub(crate) fn os_task_header_from_words(mut w: impl FnMut(usize) -> u32) -> OsTaskHeader {
    OsTaskHeader {
        task_type: w(0x0),
        flags: w(0x4),
        ucode_boot: w(0x8),
        ucode_boot_size: w(0xC),
        ucode: w(0x10),
        ucode_size: w(0x14),
        ucode_data: w(0x18),
        ucode_data_size: w(0x1C),
        dram_stack: w(0x20),
        dram_stack_size: w(0x24),
        output_buff: w(0x28),
        output_buff_size: w(0x2C),
        data_ptr: w(0x30),
        data_size: w(0x34),
        yield_data_ptr: w(0x38),
        yield_data_size: w(0x3C),
    }
}

/// Store one native-word `OSTask_t` field in the same backing layout used by
/// generated `MEM_W` accesses.
///
/// # Safety
/// `rdram` must be valid for `base + field + 4` bytes.
pub(crate) unsafe fn write_os_task_word(rdram: *mut u8, base: usize, field: usize, value: u32) {
    unsafe {
        std::ptr::copy_nonoverlapping(value.to_ne_bytes().as_ptr(), rdram.add(base + field), 4)
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PendingLoadedRspTask {
    pub(crate) task_addr: RdramAddr,
    pub(crate) header: OsTaskHeader,
    pub(crate) resumed_data_identity: Option<TaskMicrocodeDataIdentity>,
}

pub(crate) fn loaded_rsp_task_from_header(
    task_addr: RdramAddr,
    header: OsTaskHeader,
) -> PendingLoadedRspTask {
    let resumed_data_identity = if header.flags & fn64_runtime::OS_TASK_YIELDED != 0 {
        let lineage = with_host(|host| host.rsp_task_lineages.get(&task_addr.offset()).copied())
            .unwrap_or_else(|| {
                panic!(
                    "osSpTaskLoad_recomp: yielded RSP task {:#010x} has no retained task lineage",
                    task_addr.offset()
                )
            });
        assert_eq!(
            lineage.phase,
            RspTaskLineagePhase::ResumeAuthorized,
            "osSpTaskLoad_recomp: yielded RSP task {:#010x} has no unused resume authorization (phase {:?})",
            task_addr.offset(),
            lineage.phase,
        );
        assert_eq!(
            header,
            lineage.yielded_header(),
            "osSpTaskLoad_recomp: yielded RSP task {:#010x} does not match its retained task lineage",
            task_addr.offset()
        );
        lineage.data_identity
    } else {
        None
    };
    PendingLoadedRspTask {
        task_addr,
        header,
        resumed_data_identity,
    }
}

pub(crate) fn retain_loaded_rsp_task(pending: PendingLoadedRspTask) {
    with_host(|host| {
        let loaded = LoadedRspTask {
            task_addr: pending.task_addr,
            admission_generation: host.next_rsp_task_admission_generation.advance(),
            header: pending.header,
            resumed_data_identity: pending.resumed_data_identity,
        };
        if loaded.header.task_type == M_AUDTASK {
            host.audio_task_execution_admitted = true;
        }
        if let Some(replaced) = host.loaded_rsp_task.take() {
            let remove_replaced_lineage = host
                .rsp_task_lineages
                .get(&replaced.task_addr.offset())
                .is_some_and(|lineage| lineage.phase == RspTaskLineagePhase::ResumeLoaded);
            if remove_replaced_lineage {
                host.rsp_task_lineages.remove(&replaced.task_addr.offset());
            }
        }
        if loaded.header.flags & fn64_runtime::OS_TASK_YIELDED == 0 {
            host.rsp_task_lineages.remove(&loaded.task_addr.offset());
        } else {
            let lineage = host
                .rsp_task_lineages
                .get_mut(&loaded.task_addr.offset())
                .expect("yielded loaded task lineage was validated before SP admission");
            assert_eq!(
                lineage.phase,
                RspTaskLineagePhase::ResumeAuthorized,
                "osSpTaskLoad_recomp: yielded RSP task {:#010x} consumed a stale resume authorization",
                loaded.task_addr.offset()
            );
            lineage.admission_generation = loaded.admission_generation;
            lineage.phase = RspTaskLineagePhase::ResumeLoaded;
        }
        // RSP has one admitted task image. A later successful Load replaces
        // that image and therefore replaces the sole unconsumed token too.
        host.loaded_rsp_task = Some(loaded);
    });
}

pub(crate) fn take_loaded_rsp_task(task_addr: RdramAddr) -> LoadedRspTask {
    with_host(|host| {
        let loaded = host.loaded_rsp_task.as_ref().unwrap_or_else(|| {
            panic!(
                "osSpTaskStartGo_recomp: task {:#010x} has no unconsumed osSpTaskLoad admission",
                task_addr.offset()
            )
        });
        assert_eq!(
            loaded.task_addr,
            task_addr,
            "osSpTaskStartGo_recomp: task {:#010x} does not own the loaded RSP task token for {:#010x}",
            task_addr.offset(),
            loaded.task_addr.offset()
        );
        host.loaded_rsp_task
            .take()
            .expect("loaded RSP task was present above")
    })
}

pub(crate) fn retain_started_rsp_task_lineage(
    loaded: LoadedRspTask,
    data_identity: Option<TaskMicrocodeDataIdentity>,
) {
    with_host(|host| {
        let running = host
            .rsp_task_lineages
            .iter()
            .find_map(|(&task_offset, lineage)| {
                (lineage.phase == RspTaskLineagePhase::Running).then_some(task_offset)
            });
        assert!(
            running.is_none(),
            "osSpTaskStartGo_recomp: task {:#010x} cannot start while task {:#010x} owns the Running RSP lineage",
            loaded.task_addr.offset(),
            running.unwrap_or_default(),
        );
        // The other direction of the same exclusion: a raw SP kick owns the
        // interpreter without any lineage, so the Running scan above cannot see
        // it. Without this a task would start on top of a live raw kick and
        // inherit its scalar/VU state as if it were its own.
        if let RspInterpreterStateEvidenceSnapshot::InFlight {
            owner: owner @ RspInterpreterOwner::RawKick { .. },
        } = host.rsp_interpreter_state
        {
            panic!(
                "osSpTaskStartGo_recomp: task {:#010x} cannot start while {} owns the interpreter",
                loaded.task_addr.offset(),
                owner.describe()
            );
        }
        if loaded.header.flags & fn64_runtime::OS_TASK_YIELDED != 0 {
            let lineage = host
                .rsp_task_lineages
                .get_mut(&loaded.task_addr.offset())
                .unwrap_or_else(|| {
                    panic!(
                        "osSpTaskStartGo_recomp: yielded RSP task {:#010x} lost its retained task lineage",
                        loaded.task_addr.offset()
                    )
                });
            assert_eq!(
                lineage.data_identity,
                data_identity,
                "osSpTaskStartGo_recomp: yielded RSP task {:#010x} changed its original microcode-data identity",
                loaded.task_addr.offset()
            );
            assert_eq!(
                lineage.phase,
                RspTaskLineagePhase::ResumeLoaded,
                "osSpTaskStartGo_recomp: yielded RSP task {:#010x} does not own a loaded resume token",
                loaded.task_addr.offset()
            );
            lineage.phase = RspTaskLineagePhase::Running;
        } else {
            let previous = host.rsp_task_lineages.insert(
                loaded.task_addr.offset(),
                RspTaskLineage {
                    admission_generation: loaded.admission_generation,
                    original_header: loaded.header,
                    data_identity,
                    phase: RspTaskLineagePhase::Running,
                },
            );
            assert!(
                previous.is_none(),
                "osSpTaskStartGo_recomp: fresh RSP task {:#010x} unexpectedly retained an older lineage",
                loaded.task_addr.offset()
            );
        }
    });
}

pub(crate) fn retire_running_rsp_task_lineage(task_addr: RdramAddr, operation: &'static str) {
    with_host(|host| {
        let lineage = host
            .rsp_task_lineages
            .get(&task_addr.offset())
            .unwrap_or_else(|| {
                panic!(
                    "{operation}: task {:#010x} has no Running RSP lineage to retire",
                    task_addr.offset()
                )
            });
        assert_eq!(
            lineage.phase,
            RspTaskLineagePhase::Running,
            "{operation}: task {:#010x} cannot retire RSP lineage phase {:?}",
            task_addr.offset(),
            lineage.phase,
        );
        host.rsp_task_lineages.remove(&task_addr.offset());
    });
}

pub(crate) fn retire_rsp_task_lineage_after_synchronous_result(
    task_addr: RdramAddr,
    operation: &'static str,
) {
    if crate::pi::live_sp_status() & fn64_runtime::SP_STATUS_YIELDED == 0 {
        retire_running_rsp_task_lineage(task_addr, operation);
    }
}

/// Guest cycles one `SP_STATUS` poll iteration spends while a chunked HLE
/// task runs with no completion scheduled; each iteration then steps that
/// task's next chunk.
const SP_HALT_POLL_CYCLES: u64 = 4096;

/// The HALT poll that opens `osSpTaskLoad`: a CPU that loads a task while the
/// previous one still runs spins on `SP_STATUS` until the RSP halts. Guest
/// time passes in that loop, so the in-flight task's SP completion -- its MI
/// interrupt and the `OS_EVENT_SP` message the kernel posts for it -- happens
/// before the load proceeds. Each charge stops at the first event that could
/// preempt the poll (see [`crate::charge_guest_poll_wait`]), so a higher-priority
/// thread woken during the wait runs before the poll resumes, as it would on
/// hardware. A chunked HLE task advances only at a host boundary, which a
/// runnable poller never yields to, so the poll steps that task itself.
/// This runs before any status write so the in-flight task's SIG0/SIG1 yield
/// handshake is still intact when it completes. It needs a running guest
/// coroutine: a host-side load of a busy RSP traps, since no guest time can
/// pass.
fn wait_for_sp_halt() {
    loop {
        let wait = crate::pi::live_sp_halt_wait();
        let until = match wait {
            fn64_runtime::SpHaltWait::Halted => return,
            fn64_runtime::SpHaltWait::CompletesAt(at) => at.get(),
            fn64_runtime::SpHaltWait::RunningUnscheduled if crate::pi::issue_clock() => {
                rsp_wait_deadline().expect(
                    "osSpTaskLoad_recomp: an RSP task is in flight with no completion scheduled \
                     and no wait left; the load's HALT poll can never finish",
                )
            }
            fn64_runtime::SpHaltWait::RunningUnscheduled => {
                assert!(
                    hle_render_needs_progress() || lle_poll_pending(),
                    "osSpTaskLoad_recomp: an RSP task is in flight with no completion \
                     scheduled and no continuation left to step; the load's HALT poll can \
                     never finish"
                );
                crate::sim_time() + SP_HALT_POLL_CYCLES
            }
            fn64_runtime::SpHaltWait::NoTaskInFlight { status } => panic!(
                "osSpTaskLoad_recomp: SP_STATUS {status:#010x} has HALT clear with no RSP \
                 task in flight; the load's HALT poll can never finish"
            ),
        };
        if crate::diag_env::diag_env_present("RSP_TRACE_TASK") {
            eprintln!(
                "[fn64-rsp-task] load polls for HALT: {wait:?} at {} -> until {until}",
                crate::sim_time()
            );
        }
        assert!(
            crate::charge_guest_poll_wait(until),
            "osSpTaskLoad_recomp: RSP busy ({wait:?}) with no guest coroutine running, \
             so no guest time can pass for the HALT poll"
        );
        if wait == fn64_runtime::SpHaltWait::RunningUnscheduled && !crate::pi::issue_clock() {
            advance_hle_render_task();
        }
    }
}

/// When the DP FullSync of a task that the CPU halted completes. The renderer
/// had already drawn that task, so the halt leaves the completion scheduled. A
/// task that ran to its end leaves its own one cycle away, never further. The
/// accuracy path has no microcode floor and keeps its own timing.
fn halted_task_full_sync_at() -> Option<u64> {
    if GRAPHICS_TASK_EXECUTION_POLICY.with(Cell::get) != GraphicsTaskExecutionPolicy::HleOptimized {
        return None;
    }
    with_host(|host| {
        let fabric = &host.device_fabric;
        fabric
            .scheduled_events()
            .find(|event| event.kind == fn64_runtime::ScheduledDeviceEventKind::Dp)
            .map(|event| event.at.get())
            .filter(|&at| at > fabric.now().get() + 1)
    })
}

/// `osSpTaskLoad(OSSpTask *sptask)` -- performs the public RSP guide's
/// CPU-side admission algorithm: wait for SP to halt (see
/// [`wait_for_sp_halt`]), then copy the complete 64-byte
/// `OSTask` to DMEM `0xfc0`, copy aligned rspboot bytes to IMEM `0`, and set
/// PC to zero. The raw SP DMA registers use timed active/pending slots; this
/// synchronous OS call represents its documented DMA-and-poll loops as
/// complete when it returns. It also records the header through the same task
/// log used by the HLE dispatcher.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osSpTaskLoad_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osSpTaskLoad_recomp", || {
        let ctx = unsafe { &*ctx };
        let task_addr = RdramAddr::from_gpr(ctx.r4);
        let o = task_addr.offset() as usize;
        let mut full_sync_at = 0;
        let header = loop {
            wait_for_sp_halt();
            // Another thread may run during a wait, so read the task after it.
            let header = unsafe { read_os_task_header(rdram, o) };
            full_sync_at = halted_task_full_sync_at().unwrap_or(full_sync_at);
            if header.task_type != M_GFXTASK || crate::sim_time() >= full_sync_at {
                break header;
            }
            // The DP has one completion slot. With it taken, the new task could
            // not schedule its own FullSync. See "Microcode time of a high-level
            // graphics task" in docs/HARDWARE-AMBIGUITY.md.
            // host-invariant: guest code runs on a coroutine; only a host-side call has none.
            assert!(
                crate::charge_guest_poll_wait(full_sync_at),
                "osSpTaskLoad_recomp: a halted task's DP FullSync is due at {full_sync_at} with no \
                 guest coroutine running, so no guest time can pass for it"
            );
        };
        let loaded = loaded_rsp_task_from_header(task_addr, header);
        // A newly admitted task must not inherit either half of the preceding
        // task's yield handshake. In particular, stale SIG1 would make the next
        // `osSpTaskYielded` rewrite a task that actually completed normally.
        crate::pi::write_live_sp_status(fn64_runtime::SP_CLR_YIELD | fn64_runtime::SP_CLR_YIELDED);
        let boot_size = aligned_sp_image_size(header.ucode_boot_size).unwrap_or_else(|| {
            panic!(
                "osSpTaskLoad_recomp: invalid rspboot size {:#x}",
                header.ucode_boot_size
            )
        }) as usize;
        let boot_addr = (header.ucode_boot & 0x1fff_ffff) & !7;
        let memory = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram) };
        let boot = RspBootImage::take(boot_addr, boot_size, |image| {
            for offset in image.len()..boot_size {
                image.push(unsafe {
                    memory.read_u8(RdramAddr::from_offset(
                        boot_addr
                            .checked_add(offset as u32)
                            .expect("rspboot cache address overflow"),
                    ))
                });
            }
        });
        unsafe { crate::pi::admit_live_sp_task(rdram, task_addr, header, &boot) }
            .unwrap_or_else(|error| panic!("osSpTaskLoad_recomp: {error}"));
        // Restore the cache before exposing the loaded task.
        drop(boot);
        retain_loaded_rsp_task(loaded);
        if crate::diag_env::diag_env_present("RSP_TRACE_TASK") {
            let memory = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram) };
            let boot_word = unsafe {
                memory.read_u32(fn64_runtime::RdramAddr::from_gpr(u64::from(
                    header.ucode_boot,
                )))
            };
            let ucode_word =
                unsafe { memory.read_u32(fn64_runtime::RdramAddr::from_gpr(u64::from(header.ucode))) };
            let imem_words = with_host(|host| {
                let imem = host
                    .device_fabric
                    .rsp_memory()
                    .bank(fn64_runtime::RspMemoryBank::Imem);
                [
                    u32::from_be_bytes(imem[0..4].try_into().expect("one IMEM word")),
                    u32::from_be_bytes(imem[4..8].try_into().expect("one IMEM word")),
                ]
            });
            eprintln!(
                "[fn64-rsp-task] admit task={:#010x} type={} boot={:#010x}/size={:#x} \
             word={boot_word:#010x} ucode={:#010x}/size={:#x} word={ucode_word:#010x} \
             IMEM[0..8]={imem_words:08x?}",
                task_addr.offset(),
                header.task_type,
                header.ucode_boot,
                header.ucode_boot_size,
                header.ucode,
                header.ucode_size,
            );
        }
        with_executor(|exec| exec.admit_task(header));
    })
}

/// `osSpTaskStartGo(OSSpTask *sptask)` -- the actual RSP-kickoff half of
/// the pair `osSpTaskLoad_recomp` above bookkeeps. `a0` = `ctx->r4` is the
/// `OSTask*` (same pointer shape `osSpTaskLoad`/`osSpTaskYielded` read).
///
/// This crate classifies boot-overlay versus direct-IMEM admission. It either
/// executes rspboot through its IMEM-DMA handoff or enters the already-loaded
/// image at PC zero, then runs the selected task effect (audio translated/LLE
/// execution, or the graphics policy's HLE/LLE ucode phase) synchronously
/// while the shim owns the guest. Its externally visible completion is
/// scheduled separately, with measured pre-ucode work included in SP latency.
/// What a real
/// `osSpTaskStartGo` DOES have that this stub was missing: kicking the RSP
/// eventually raises the SP-done interrupt (and, for a task that drives the
/// RDP to a `DPFullSync`, the DP-done interrupt), which libultra delivers
/// as `OS_EVENT_SP` (=4) / `OS_EVENT_DP` (=9) to whatever queue the game
/// registered via `osSetEventMesg`.
///
/// OoT's Scheduler registers exactly those (`sched.c:704-705`:
/// `osSetEventMesg(OS_EVENT_SP, &sc->interruptQueue, RSP_DONE_MSG=667)` and
/// `osSetEventMesg(OS_EVENT_DP, &sc->interruptQueue, RDP_DONE_MSG=668)`),
/// kicks the task here from `Sched_RunTask` (`sched.c:459`), and its
/// `Sched_ThreadEntry` loop (`sched.c:648`) blocks on `interruptQueue`
/// waiting for those done-messages. Without them the scheduler thread never
/// wakes, so `Sched_TaskComplete` (`sched.c:393`) never posts to the gfx
/// task's `msgQueue` (= `gfxCtx->queue`), so `Graph_ExecuteAndDraw`'s
/// `osRecvMesg(&gfxCtx->queue, ...)` (`graph.c:234`) blocks forever and
/// `osViSwapBuffer` (`graph.c:76/78`, via `Sched_SwapFrameBuffer`) is never
/// reached. Scheduling the completion events in `DeviceFabric` closes that
/// gap without making them visible inside the kickoff call.
///
/// We schedule SP-done for every task, and DP-done
/// additionally for a graphics task (`M_GFXTASK`) -- OoT's gfx task sets
/// `OS_SC_NEEDS_RDP` (`graph.c:309`) and its scheduler blocks on BOTH
/// `Sched_TaskComplete`'s `!(state & (OS_SC_DP | OS_SC_SP))` (`sched.c:397`)
/// before posting the wake. Both events are guarded by
/// `event_table_contains` so a task submitted before the game registered
/// the event (or a game/test that never registers it) is a silent skip, not
/// a panic -- matching `osContStartQuery_recomp`'s `OS_EVENT_SI` guard.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osSpTaskStartGo_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osSpTaskStartGo_recomp", || {
        let ctx = unsafe { &*ctx };
        let task_addr = RdramAddr::from_gpr(ctx.r4);
        let loaded = take_loaded_rsp_task(task_addr);
        let admission_generation = loaded.admission_generation;
        let o = task_addr.offset() as usize;
        let header = loaded.header;
        let is_gfx = header.task_type == M_GFXTASK;
        if is_gfx && async_lle_render_pending() {
            // Interleaving closed here: a later graphics task cannot overtake the
            // prior batch's sole renderer authority. The join pulls that batch's
            // retirement in to the next cycle so this task's own handoff queues
            // behind it.
            let cause = crate::RenderBatchJoinCause::LaterGraphics;
            // Task 6.2 Step 1 (instrumentation only): record whether this join's
            // next-task inputs share a byte with the in-flight batch's declared
            // ranges. Zero cost unless `FN64_RENDER_JOIN_CENSUS=1`.
            note_render_join_census(&header, cause);
            join_async_lle_render_task(cause);
        }
        // Handoff clears DMA_BUSY for every batch, so an RSP boot polling the
        // XBUS fetch fence never waits on graphics. A set fence here means a
        // regression would make audio wait on the renderer: trap instead.
        assert!(
            !live_rspboot_waits_for_async_dmem_dpc(),
            "osSpTaskStartGo_recomp: an RSP boot would wait on an in-flight graphics batch's DMEM fetch"
        );
        let audio_policy = (header.task_type == M_AUDTASK)
            .then(|| require_audio_task_execution_policy(task_addr, &header));
        if header.task_type == M_AUDTASK {
            unsafe { maybe_dump_audio_task_input(rdram, o) };
        }
        let recognition_header = if header.flags & fn64_runtime::OS_TASK_YIELDED != 0 {
            with_host(|host| {
                host.rsp_task_lineages
                    .get(&task_addr.offset())
                    .unwrap_or_else(|| {
                        panic!(
                            "osSpTaskStartGo_recomp: yielded RSP task {:#010x} lost its original microcode identity header",
                            task_addr.offset()
                        )
                    })
                    .original_header
            })
        } else {
            header
        };
        let authoritative_microcode_family = if is_gfx {
            unsafe { classify_task_microcode_family(rdram, &recognition_header) }
        } else {
            None
        };
        // Hash fresh task data at the actual kickoff boundary using only the
        // address/size admitted by Load. A yielded token owns the original
        // identity directly and never hashes its rewritten yield buffer.
        let initial_microcode_data = if is_gfx {
            Some(loaded.resumed_data_identity.unwrap_or_else(|| unsafe {
                task_microcode_data_identity(
                    rdram,
                    task_addr,
                    header.ucode_data,
                    header.ucode_data_size,
                )
            }))
        } else {
            None
        };
        retain_started_rsp_task_lineage(loaded, initial_microcode_data);
        let resumed_from_admission_generation = HLE_RENDER_CONTINUATION.with(|cell| {
            let retained = cell.borrow();
            retained.as_ref().and_then(|pending| {
                (header.flags & fn64_runtime::OS_TASK_YIELDED != 0)
                    .then_some(pending.admission_generation.get())
            })
        });
        let task_kind = if is_gfx {
            crate::GuestTaskKind::Graphics
        } else if header.task_type == M_AUDTASK {
            crate::GuestTaskKind::Audio
        } else {
            crate::GuestTaskKind::Other
        };
        let mut guest_task_observation = crate::render_observation::begin_guest_task(
            task_addr.offset(),
            admission_generation.get(),
            resumed_from_admission_generation,
            task_kind,
            crate::emulated_now(),
        );
        if header.task_type != M_AUDTASK {
            with_executor(|exec| exec.start_task(header));
        }
        let _count_on_success = CountShimStartOnSuccess::arm(
            header.task_type != M_AUDTASK
                && shim_start_runs_non_audio_task(
                    is_gfx,
                    GRAPHICS_TASK_EXECUTION_POLICY.with(Cell::get),
                ),
            header,
        );

        // Kicking the RSP is where the selected task effect runs, so the work
        // happens here -- this is the path OoT uses (Load then
        // StartGo, never the yield path) for BOTH its gfx and its audio tasks.
        // Dispatch before scheduling completion so the work is done by the time
        // the scheduler is woken. A graphics task rasterizes; an audio task
        // runs its registered ucode + forwards samples (previously dispatched only
        // from the never-taken yield path -- same latent bug the gfx path hit).
        let resumes_hle_continuation = HLE_RENDER_CONTINUATION.with(|cell| {
            let retained = cell.borrow();
            retained.as_ref().is_some_and(|pending| {
                assert_eq!(
                    pending.phase,
                    HleRenderContinuationPhase::Suspended,
                    "osSpTaskStartGo_recomp: cannot start while an HLE continuation is running"
                );
                assert_eq!(
                    pending.task_addr, task_addr,
                    "osSpTaskStartGo_recomp: task does not own the retained renderer continuation"
                );
                true
            })
        });
        let mut hle_entry = if is_gfx || header.task_type == M_AUDTASK {
            Some(match admitted_task_image_shape(&header) {
                AdmittedTaskImageShape::BootOverlay => {
                    let boot = unsafe { dispatch_hle_rspboot(rdram, task_addr) };
                    assert_eq!(
                        boot.task.task_type, header.task_type,
                        "RSP rspboot changed OSTask type from {} to {}; HLE selection is no longer valid",
                        header.task_type, boot.task.task_type
                    );
                    AdmittedHleEntry::BootOverlay(Box::new(boot))
                }
                // osSpTaskLoad has already installed this complete image at IMEM
                // zero and reset PC to zero. Executing it as rspboot would consume
                // the ucode's legitimate terminal BREAK while waiting for an IMEM
                // DMA generation that this admission shape does not require.
                AdmittedTaskImageShape::DirectImem => {
                    let lle_machine_state = if resumes_hle_continuation {
                        resume_direct_hle_phase(task_addr);
                        None
                    } else {
                        Some(Box::new(unsafe {
                            begin_direct_hle_phase(rdram, task_addr)
                        }))
                    };
                    AdmittedHleEntry::DirectImem {
                        task: header,
                        lle_machine_state,
                    }
                }
            })
        } else {
            None
        };
        let hle_header = hle_entry.as_ref().map_or(header, AdmittedHleEntry::task);
        let hle_compatibility_state = hle_entry
            .as_ref()
            .and_then(AdmittedHleEntry::hle_compatibility_state);
        let graphics_policy = GRAPHICS_TASK_EXECUTION_POLICY.with(Cell::get);
        let diagnostic_full_sync = is_gfx
            .then(|| diagnostic_graphics_dp_full_sync(graphics_policy))
            .flatten();
        let dp_full_sync = if let Some(full_sync) = diagnostic_full_sync {
            full_sync
        } else if is_gfx && graphics_policy == GraphicsTaskExecutionPolicy::LleAccuracy {
            let entry = hle_entry
                .take()
                .expect("gfx accuracy LLE requires an admitted HLE entry");
            let pre_ucode_rsp_cycles = entry.pre_ucode_rsp_cycles();
            let microcode_data = initial_microcode_data
                .expect("gfx accuracy LLE requires admitted microcode-data identity");
            let Some(mut lle) = (unsafe {
                start_pollable_lle(
                    rdram,
                    pre_ucode_rsp_cycles,
                    Some(task_addr),
                    entry.into_lle_machine_state(),
                    Some(microcode_data),
                    authoritative_microcode_family,
                    guest_task_observation.take(),
                )
            }) else { return };
            let plan = lle.completion_plan("gfx accuracy LLE");
            if let Some(pending) = lle.pending_raw_dpc_task_batch.take() {
                let sp_rsp_cycles = pre_ucode_rsp_cycles.saturating_add(lle.rsp_cycles);
                crate::pi::start_live_rcp_task_with_latency(plan, sp_rsp_cycles).unwrap_or_else(
                    |error| panic!("osSpTaskStartGo_recomp threaded gfx SP completion: {error}"),
                );
                schedule_raw_dpc_task_batch(pending, sp_rsp_cycles);
                retire_rsp_task_lineage_after_synchronous_result(
                    task_addr,
                    "threaded gfx RSP completion",
                );
                return;
            }
            crate::pi::start_live_rcp_task_with_latency(
                plan,
                pre_ucode_rsp_cycles.saturating_add(lle.rsp_cycles),
            )
            .unwrap_or_else(|error| {
                panic!("osSpTaskStartGo_recomp gfx accuracy LLE completion: {error}")
            });
            retire_rsp_task_lineage_after_synchronous_result(task_addr, "gfx accuracy LLE");
            return;
        } else if is_gfx {
            let retained = HLE_RENDER_CONTINUATION.with(|cell| cell.borrow_mut().take());
            let (step, output_addr, prior_full_sync, prior_full_sync_scheduled, resumed_internal, resumed_observation) =
                match retained {
                    Some(mut pending) => {
                        assert_eq!(
                            pending.phase,
                            HleRenderContinuationPhase::Suspended,
                            "osSpTaskStartGo_recomp: cannot start while an HLE continuation is running"
                        );
                        assert_eq!(
                            pending.task_addr, task_addr,
                            "osSpTaskStartGo_recomp: yielded task address does not own the retained renderer continuation"
                        );
                        assert_ne!(
                            hle_header.flags & fn64_runtime::OS_TASK_YIELDED,
                            0,
                            "osSpTaskStartGo_recomp: retained renderer continuation requires OS_TASK_YIELDED"
                        );
                        assert_eq!(
                            (hle_header.ucode_data, hle_header.ucode_data_size),
                            (pending.task.yield_data_ptr, pending.task.yield_data_size),
                            "osSpTaskStartGo_recomp: yielded task buffer does not match retained continuation owner"
                        );
                        assert!(
                            pending.guest_task_observation.is_none(),
                            "osSpTaskStartGo_recomp: yielded HLE continuation retained its terminal admission observation"
                        );
                        assert!(
                            pending.admission_generation.get() < admission_generation.get(),
                            "osSpTaskStartGo_recomp: resumed HLE continuation did not advance admission generation"
                        );
                        pending.admission_generation = admission_generation;
                        pending.guest_task_observation = guest_task_observation.take();
                        (
                            fn64_render::RenderTaskStep::Resume(pending.token),
                            pending.output_addr,
                            pending.dp_full_sync,
                            pending.dp_full_sync_scheduled,
                            true,
                            pending.guest_task_observation.take(),
                        )
                    }
                    None => (
                        fn64_render::RenderTaskStep::Start,
                        render_output_addr(),
                        fn64_render::DpFullSyncStatus::NotReached,
                        false,
                        false,
                        guest_task_observation.take(),
                    ),
                };
            guest_task_observation = resumed_observation;
            let rspboot_rsp_cycles = hle_entry
                .as_ref()
                .expect("gfx HLE chunk requires an admitted entry")
                .pre_ucode_rsp_cycles();
            let result = unsafe { dispatch_gfx_task_chunk(rdram, &hle_header, step, output_addr) };
            match result.status {
                fn64_render::RenderTaskChunkStatus::Complete => unscheduled_hle_dp_full_sync(
                    merge_dp_full_sync(prior_full_sync, result.dp_full_sync, "complete HLE task"),
                    prior_full_sync_scheduled,
                ),
                fn64_render::RenderTaskChunkStatus::Continue(token) => {
                    crate::pi::begin_live_rcp_task().unwrap_or_else(|error| {
                        panic!("osSpTaskStartGo_recomp chunked HLE admission: {error}")
                    });
                    retain_running_hle_continuation(
                        HleRenderContinuation {
                            phase: HleRenderContinuationPhase::Running,
                            token,
                            task_addr,
                            task: hle_header,
                            rdram: rdram as usize,
                            output_addr,
                            dp_full_sync: prior_full_sync,
                            dp_full_sync_scheduled: prior_full_sync_scheduled,
                            completion_latency: rspboot_rsp_cycles.saturating_add(HLE_CHUNK_RSP_CYCLES),
                            next_chunk_at: 0,
                            microcode_ends_at: with_host(|host| host.device_fabric.now().get())
                                .saturating_add(fn64_audio::rsp::rsp_cycles_to_master(
                                    rspboot_rsp_cycles.saturating_add(HLE_GFX_UCODE_RSP_CYCLES),
                                )),
                            rspboot_state: hle_compatibility_state.clone(),
                            admission_generation,
                            guest_task_observation: guest_task_observation.take(),
                        },
                        result,
                        if resumed_internal {
                            "resume HLE task"
                        } else {
                            "start HLE task"
                        },
                    );
                    return;
                }
                fn64_render::RenderTaskChunkStatus::Yielded => {
                    assert_ne!(
                        result.dp_full_sync,
                        fn64_render::DpFullSyncStatus::Reached,
                        "yielded HLE graphics task cannot also report completed DP FullSync"
                    );
                    crate::pi::write_live_sp_status(fn64_runtime::SP_SET_YIELDED);
                    fn64_render::DpFullSyncStatus::NotReached
                }
                fn64_render::RenderTaskChunkStatus::NeedsLle { ucode_sha256 } => {
                    assert!(
                        !resumed_internal,
                        "resumed HLE continuation requested LLE after committing an earlier chunk"
                    );
                    let mut digest = String::with_capacity(64);
                    for byte in ucode_sha256 {
                        use std::fmt::Write as _;
                        write!(&mut digest, "{byte:02x}").expect("writing to String cannot fail");
                    }
                    fn64_runtime::record_unsupported_event(
                        fn64_runtime::UnsupportedSubsystem::Render,
                        "render.hle-ucode.needs-lle",
                        format!("microcode_sha256={digest}"),
                        Some(fn64_runtime::Cycles::new(crate::sim_time())),
                        fn64_runtime::UnsupportedDisposition::NeedsLle,
                    );
                    // The renderer's preflight is transactional, so persistent
                    // state is still exactly the classified ucode entry. Run the
                    // complete phase through LLE with the boot snapshot or the
                    // untouched direct PC-zero state; this is task-entry
                    // continuation, not a fabricated mid-HLE transplant.
                    let entry = hle_entry
                        .take()
                        .expect("gfx LLE fallback requires an admitted HLE entry");
                    let pre_ucode_rsp_cycles = entry.pre_ucode_rsp_cycles();
                    let microcode_data = initial_microcode_data
                        .expect("gfx LLE fallback requires admitted microcode-data identity");
                    let Some(mut lle) = (unsafe {
                        start_pollable_lle(
                            rdram,
                            pre_ucode_rsp_cycles,
                            Some(task_addr),
                            entry.into_lle_machine_state(),
                            Some(microcode_data),
                            authoritative_microcode_family,
                            guest_task_observation.take(),
                        )
                    }) else { return };
                    let plan = lle.completion_plan("gfx LLE fallback");
                    if let Some(pending) = lle.pending_raw_dpc_task_batch.take() {
                        let sp_rsp_cycles = pre_ucode_rsp_cycles.saturating_add(lle.rsp_cycles);
                        crate::pi::start_live_rcp_task_with_latency(
                            plan,
                            sp_rsp_cycles,
                        )
                        .unwrap_or_else(|error| {
                            panic!(
                                "osSpTaskStartGo_recomp threaded gfx fallback SP completion: {error}"
                            )
                        });
                        schedule_raw_dpc_task_batch(pending, sp_rsp_cycles);
                        retire_rsp_task_lineage_after_synchronous_result(
                            task_addr,
                            "threaded gfx fallback RSP completion",
                        );
                        return;
                    }
                    crate::pi::start_live_rcp_task_with_latency(
                        plan,
                        pre_ucode_rsp_cycles.saturating_add(lle.rsp_cycles),
                    )
                    .unwrap_or_else(|error| {
                        panic!("osSpTaskStartGo_recomp gfx LLE completion: {error}")
                    });
                    retire_rsp_task_lineage_after_synchronous_result(task_addr, "gfx LLE fallback");
                    return;
                }
            }
        } else if header.task_type == M_AUDTASK {
            match audio_policy.expect("audio task must preflight its execution policy") {
                AudioTaskExecutionPolicy::Unconfigured => {
                    unreachable!("audio execution policy preflight rejects unconfigured tasks")
                }
                AudioTaskExecutionPolicy::Translated { .. } => {
                    let callback = AUDIO_UCODE_FN
                        .with(Cell::get)
                        .expect("translated audio execution lost its atomically registered callback");
                    unsafe { dispatch_audio_task(rdram, o, &hle_header, callback) };
                    with_executor(|exec| {
                        exec.start_task(header);
                        exec.count_shim_start(header);
                    });
                    fn64_render::DpFullSyncStatus::NotReached
                }
                AudioTaskExecutionPolicy::LleAccuracy => {
                    let entry = hle_entry
                        .take()
                        .expect("audio accuracy LLE requires an admitted task entry");
                    let pre_ucode_rsp_cycles = entry.pre_ucode_rsp_cycles();
                    let audio_task_index = audio_task_diagnostic_index();
                    unsafe { audio_task_diagnostic_dump(audio_task_index, rdram, header, "pre") };
                    let lle = unsafe {
                        dispatch_lle_task(
                            rdram,
                            Some(task_addr),
                            false,
                            entry.into_lle_machine_state(),
                            None,
                            None,
                            guest_task_observation.take(),
                        )
                    };
                    assert!(
                        lle.pending_raw_dpc_task_batch.is_none(),
                        "an audio RSP task cannot produce a graphics raw-DPC worker batch"
                    );
                    unsafe { audio_task_diagnostic_dump(audio_task_index, rdram, header, "post") };
                    crate::pi::start_live_rcp_task_with_latency(
                        lle.completion_plan("audio accuracy LLE"),
                        pre_ucode_rsp_cycles.saturating_add(lle.rsp_cycles),
                    )
                    .unwrap_or_else(|error| {
                        panic!("osSpTaskStartGo_recomp audio accuracy LLE completion: {error}")
                    });
                    with_executor(|exec| {
                        exec.start_task(header);
                        exec.count_shim_start(header);
                    });
                    retire_rsp_task_lineage_after_synchronous_result(task_addr, "audio accuracy LLE");
                    return;
                }
                AudioTaskExecutionPolicy::DiagnosticSkip => fn64_render::DpFullSyncStatus::NotReached,
            }
        } else {
            let lle = unsafe {
                dispatch_lle_task(
                    rdram,
                    Some(task_addr),
                    false,
                    None,
                    None,
                    None,
                    guest_task_observation.take(),
                )
            };
            assert!(
                lle.pending_raw_dpc_task_batch.is_none(),
                "a custom non-graphics RSP task cannot produce a graphics raw-DPC worker batch"
            );
            crate::pi::start_live_rcp_task_with_latency(
                lle.completion_plan("custom-task LLE"),
                lle.rsp_cycles,
            )
            .unwrap_or_else(|error| panic!("osSpTaskStartGo_recomp LLE completion: {error}"));
            retire_rsp_task_lineage_after_synchronous_result(task_addr, "custom-task LLE");
            return;
        };

        let pre_ucode_rsp_cycles = hle_entry
            .expect("known HLE task must have an admitted entry")
            .pre_ucode_rsp_cycles();
        let ucode_rsp_cycles = if is_gfx { HLE_GFX_UCODE_RSP_CYCLES } else { 1 };
        crate::pi::start_live_rcp_task_with_latency(
            rcp_completion_plan(dp_full_sync, "known HLE task"),
            pre_ucode_rsp_cycles.saturating_add(ucode_rsp_cycles),
        )
        .unwrap_or_else(|error| panic!("osSpTaskStartGo_recomp: {error}"));
        // LLEAccuracy commits an exact terminal image inside dispatch_lle_task.
        // Optimized HLE has no post-ucode scalar/VU result, so only a successful
        // backend + device scheduling path may publish its explicitly labeled
        // rspboot-entry compatibility image. A backend panic leaves InFlight and
        // the next task traps rather than disguising a partial renderer effect.
        commit_rsp_hle_compatibility(task_addr, hle_compatibility_state);
        retire_rsp_task_lineage_after_synchronous_result(task_addr, "known HLE task");
        let rsp_dispatch_lane = if diagnostic_full_sync.is_some()
            || matches!(audio_policy, Some(AudioTaskExecutionPolicy::DiagnosticSkip))
        {
            crate::GuestRspDispatchLane::Unavailable
        } else {
            crate::GuestRspDispatchLane::Translated
        };
        let rdp_execution = if header.task_type == M_AUDTASK {
            crate::GuestTaskRdpExecution::NotApplicable
        } else {
            crate::GuestTaskRdpExecution::Unavailable
        };
        complete_emulation_thread_guest_task(
            guest_task_observation,
            rsp_dispatch_lane,
            rdp_execution,
            guest_task_outcome_from_sp_status(crate::pi::live_sp_status()),
        );
    })
}

/// RCP cycles (32 us) a high-level graphics task's microcode takes after its
/// rspboot, whatever it drew and in however many chunks. A floor, not a measured cost: see "Microcode time
/// of a high-level graphics task" in docs/HARDWARE-AMBIGUITY.md.
pub(crate) const HLE_GFX_UCODE_RSP_CYCLES: u64 = 2_000;

pub(crate) fn rcp_completion_plan(
    dp_full_sync: fn64_render::DpFullSyncStatus,
    operation: &'static str,
) -> fn64_runtime::RcpTaskCompletionPlan {
    match dp_full_sync {
        fn64_render::DpFullSyncStatus::Reached => {
            fn64_runtime::RcpTaskCompletionPlan::SpThenDpFullSync
        }
        fn64_render::DpFullSyncStatus::NotReached => fn64_runtime::RcpTaskCompletionPlan::SpOnly,
        fn64_render::DpFullSyncStatus::Unidentified => {
            panic!("{operation}: renderer completed without identifying DP FullSync state")
        }
    }
}

#[cfg(test)]
mod threaded_render_backend_tests {
    use super::*;
    use std::sync::{Arc, Barrier, Mutex};

    #[test]
    fn worker_phase_totals_distinguish_unavailable_cpu_from_zero_cpu() {
        use std::time::{Duration, Instant};
        let mut totals = WorkerPhaseTotals::default();
        let start = Instant::now();
        for (wall, cpu) in [(15, Some(3)), (12, None), (9, Some(0))] {
            totals.record(crate::render_observation::RenderWorkerSpan {
                started_at: start,
                finished_at: start + Duration::from_nanos(wall),
                cpu_time: cpu.map(Duration::from_nanos),
            });
        }
        assert_eq!(totals.wall_ns, 36);
        assert_eq!(totals.cpu_ns, 3);
        assert_eq!(totals.batches, 3);
        assert_eq!(totals.missing_cpu_batches, 1);
    }

    struct DeferredWriteBackend {
        entered: Arc<Barrier>,
        release: Arc<Barrier>,
        events: Arc<Mutex<Vec<(&'static str, std::thread::ThreadId)>>>,
    }

    impl RenderBackend for DeferredWriteBackend {
        fn create(
            &mut self,
            _cfg: &fn64_render::RenderConfig,
        ) -> Result<(), fn64_render::RenderError> {
            Ok(())
        }

        fn observe_non_rdp_write16(
            &mut self,
            _write: fn64_render::NonRdpWrite16,
        ) -> fn64_render::NonRdpWrite16Disposition {
            self.events
                .lock()
                .unwrap()
                .push(("write", std::thread::current().id()));
            fn64_render::NonRdpWrite16Disposition::NoRustHiddenSidecar
        }

        fn deferred_non_rdp_write16_disposition(
            &self,
        ) -> Option<fn64_render::NonRdpWrite16Disposition> {
            Some(fn64_render::NonRdpWrite16Disposition::NoRustHiddenSidecar)
        }

        fn process_task(
            &mut self,
            _rdram: &mut [u8],
            _rsp_memory: &mut fn64_runtime::RspMemory,
            _task: &fn64_render::OsTask,
            _output_addr: u32,
        ) -> Result<fn64_render::FrameStatus, fn64_render::RenderError> {
            Ok(fn64_render::FrameStatus::Complete)
        }

        fn present(
            &mut self,
            _request: fn64_render::PresentRequest<'_>,
        ) -> Result<(), fn64_render::RenderError> {
            Ok(())
        }

        fn resize(&mut self, _w: u32, _h: u32) {}

        fn supported_ucodes(&self) -> &[fn64_render::UcodeId] {
            &[]
        }
    }

    impl RawDpcBackend for DeferredWriteBackend {
        fn renderer_state_format(&self) -> Option<u32> {
            Some(0x1087)
        }

        fn execute_raw_dpc_task_batch(
            &mut self,
            bounds: Vec<fn64_render::BoundSubmittedRawDpc>,
        ) -> Result<Vec<fn64_render::BackendPreparedRawDpc>, fn64_render::RenderError> {
            assert!(bounds.is_empty());
            self.events
                .lock()
                .unwrap()
                .push(("execute", std::thread::current().id()));
            self.entered.wait();
            self.release.wait();
            Ok(Vec::new())
        }
    }

    impl SettingsSink for DeferredWriteBackend {}

    #[test]
    fn worker_execution_overlaps_guest_write_and_replays_it_before_reuse() {
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let events = Arc::new(Mutex::new(Vec::new()));
        let backend = DeferredWriteBackend {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
            events: Arc::clone(&events),
        };
        let mut registered =
            RegisteredRenderBackend::Threaded(ThreadedRenderBackend::new(Box::new(backend)));
        let emulation_thread = std::thread::current().id();

        assert!(registered
            .start_raw_dpc_task_batch(Vec::new(), true)
            .is_none());
        entered.wait();
        assert_eq!(
            registered.observe_non_rdp_write16(fn64_render::NonRdpWrite16::new(0x20, 0x1234)),
            fn64_render::NonRdpWrite16Disposition::NoRustHiddenSidecar
        );
        assert_eq!(events.lock().unwrap().len(), 1);
        assert!(registered.poll_raw_dpc_task_batch(false).is_none());
        #[cfg(feature = "recomp-rs")]
        assert_eq!(registered.state_format(), Some(0x1087));

        release.wait();
        let execution = registered
            .poll_raw_dpc_task_batch(true)
            .expect("the joined worker returns one result");
        assert!(execution.result.is_ok());
        let worker_span = execution
            .worker_span
            .expect("enabled observation returns a complete worker span");
        assert!(worker_span.finished_at >= worker_span.started_at);
        #[cfg(unix)]
        assert!(worker_span
            .cpu_time
            .is_some_and(|cpu| cpu <= worker_span.finished_at - worker_span.started_at));
        let events = events.lock().unwrap();
        assert_eq!(events[0].0, "execute");
        assert_ne!(events[0].1, emulation_thread);
        assert_eq!(events[1], ("write", emulation_thread));
    }

    #[test]
    fn worker_phase_publishes_one_complete_batch_with_or_without_presentation_trace() {
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let mut backend = ThreadedRenderBackend::new(Box::new(DeferredWriteBackend {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
            events: Default::default(),
        }));
        let was_enabled = PHASE_TIMING.with(|enabled| enabled.replace(true));
        for observe in [false, true] {
            let before = phase_timing();
            backend.start_raw_dpc_task_batch(Vec::new(), observe);
            entered.wait();
            let running = phase_timing();
            release.wait();
            let finished = backend.poll_raw_dpc_task_batch(true).unwrap();
            let after = phase_timing();
            assert_eq!(running.render_batches, before.render_batches);
            assert_eq!(running.render_batch_worker_ns, before.render_batch_worker_ns);
            assert_eq!(running.render_batch_worker_cpu_ns, before.render_batch_worker_cpu_ns);
            assert_eq!(running.render_batch_worker_cpu_missing, before.render_batch_worker_cpu_missing);
            assert_eq!(after.render_batches - before.render_batches, 1);
            let wall = after.render_batch_worker_ns - before.render_batch_worker_ns;
            let cpu = after.render_batch_worker_cpu_ns - before.render_batch_worker_cpu_ns;
            let missing = after.render_batch_worker_cpu_missing - before.render_batch_worker_cpu_missing;
            assert!(wall > 0);
            assert!(missing <= 1);
            if missing == 1 {
                assert_eq!(cpu, 0);
            }
            assert_eq!(finished.worker_span.is_some(), observe);
            if let Some(span) = finished.worker_span {
                assert_eq!(wall, span.finished_at.duration_since(span.started_at).as_nanos() as u64);
                assert_eq!(missing, u64::from(span.cpu_time.is_none()));
                assert_eq!(cpu, span.cpu_time.unwrap_or_default().as_nanos() as u64);
            }
        }
        PHASE_TIMING.with(|enabled| enabled.set(was_enabled));
    }

    #[test]
    fn sequential_batches_reuse_one_renderer_worker_thread() {
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let events = Arc::new(Mutex::new(Vec::new()));
        let backend = DeferredWriteBackend {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
            events: Arc::clone(&events),
        };
        let mut registered =
            RegisteredRenderBackend::Threaded(ThreadedRenderBackend::new(Box::new(backend)));

        for _ in 0..2 {
            assert!(registered
                .start_raw_dpc_task_batch(Vec::new(), false)
                .is_none());
            entered.wait();
            assert!(registered.poll_raw_dpc_task_batch(false).is_none());
            release.wait();
            assert!(registered
                .poll_raw_dpc_task_batch(true)
                .expect("the persistent worker returns one result")
                .result
                .is_ok());
        }

        let events = events.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].0, "execute");
        assert_eq!(events[1].0, "execute");
        assert_eq!(events[0].1, events[1].1);
        assert_ne!(events[0].1, std::thread::current().id());
    }
}

#[cfg(test)]
mod host_execution_phase_tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    struct ProbeAudioBackend {
        probe: fn64_audio::HostExecutionProbe,
        buffer_probe: fn64_audio::AudioBufferProbe,
        dropped: Arc<AtomicBool>,
    }

    impl Drop for ProbeAudioBackend {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::Release);
        }
    }

    impl fn64_audio::AudioBackend for ProbeAudioBackend {
        fn create(&mut self, _cfg: &fn64_audio::AudioConfig) -> Result<(), fn64_audio::AudioError> {
            Ok(())
        }

        fn queue_samples(
            &mut self,
            _pcm: fn64_audio::GuestPcm16<'_>,
        ) -> Result<(), fn64_audio::AudioError> {
            Ok(())
        }

        fn frames_remaining(&self) -> Result<fn64_audio::HostFrameCount, fn64_audio::AudioError> {
            Ok(fn64_audio::HostFrameCount::new(0))
        }

        fn set_frequency(&mut self, _sample_rate_hz: fn64_audio::GuestSampleRateHz) {}

        fn set_host_execution_phase(
            &self,
            phase: fn64_audio::HostExecutionPhase,
        ) -> Option<fn64_audio::HostExecutionPhase> {
            Some(self.probe.set_phase(phase))
        }

        fn host_execution_probe_enabled(&self) -> bool {
            true
        }

        fn host_execution_probe(&self) -> Option<fn64_audio::HostExecutionProbe> {
            Some(self.probe.clone())
        }

        fn buffer_probe(&self) -> Option<fn64_audio::AudioBufferProbe> {
            Some(self.buffer_probe.clone())
        }
    }

    #[test]
    fn nested_host_phases_restore_after_normal_and_unwinding_exits() {
        let probe = fn64_audio::HostExecutionProbe::new();
        set_audio_backend(
            Box::new(ProbeAudioBackend {
                probe: probe.clone(),
                buffer_probe: fn64_audio::AudioBufferProbe::new(),
                dropped: Arc::new(AtomicBool::new(false)),
            }),
            8,
        );
        assert_eq!(probe.phase(), fn64_audio::HostExecutionPhase::Waiting);
        let outer = host_execution_phase(fn64_audio::HostExecutionPhase::DeviceAdvance);
        assert_eq!(probe.phase(), fn64_audio::HostExecutionPhase::DeviceAdvance);
        let unwind = std::panic::catch_unwind(|| {
            let _inner = host_execution_phase(fn64_audio::HostExecutionPhase::ViScanout);
            assert_eq!(probe.phase(), fn64_audio::HostExecutionPhase::ViScanout);
            panic!("exercise phase-guard unwind");
        });
        assert!(unwind.is_err());
        assert_eq!(probe.phase(), fn64_audio::HostExecutionPhase::DeviceAdvance);
        drop(outer);
        assert_eq!(probe.phase(), fn64_audio::HostExecutionPhase::Waiting);
    }

    #[test]
    fn terminal_audio_stop_drops_the_producer_before_returning_its_probe() {
        let probe = fn64_audio::HostExecutionProbe::new();
        let buffer_probe = fn64_audio::AudioBufferProbe::new();
        let dropped = Arc::new(AtomicBool::new(false));
        set_audio_backend(
            Box::new(ProbeAudioBackend {
                probe: probe.clone(),
                buffer_probe: buffer_probe.clone(),
                dropped: dropped.clone(),
            }),
            8,
        );

        let retained = stop_audio_backend_for_process_exit();
        let retained_host = retained
            .host_execution
            .expect("enabled backend must return its diagnostic transport");
        let retained_buffer = retained
            .buffer
            .expect("enabled backend must return its buffer transport");
        assert!(dropped.load(Ordering::Acquire));
        assert_eq!(
            retained_host.phase(),
            fn64_audio::HostExecutionPhase::Waiting
        );
        let mut buffer_observations = Vec::new();
        assert_eq!(retained_buffer.drain(&mut buffer_observations), 0);
        assert!(buffer_observations.is_empty());
        assert_eq!(buffer_probe.drain(&mut buffer_observations), 0);

        let _inert = host_execution_phase(fn64_audio::HostExecutionPhase::WindowPresent);
        assert_eq!(
            retained_host.phase(),
            fn64_audio::HostExecutionPhase::Waiting
        );
    }

    #[test]
    fn stale_host_execution_phase_guard_across_session_teardown_does_not_panic_or_clobber() {
        let probe_a = fn64_audio::HostExecutionProbe::new();
        set_audio_backend(
            Box::new(ProbeAudioBackend {
                probe: probe_a.clone(),
                buffer_probe: fn64_audio::AudioBufferProbe::new(),
                dropped: Arc::new(AtomicBool::new(false)),
            }),
            8,
        );
        let stale_guard = host_execution_phase(fn64_audio::HostExecutionPhase::DeviceAdvance);
        assert_eq!(
            probe_a.phase(),
            fn64_audio::HostExecutionPhase::DeviceAdvance
        );

        let _ = crate::teardown_and_reset_session();

        let probe_b = fn64_audio::HostExecutionProbe::new();
        set_audio_backend(
            Box::new(ProbeAudioBackend {
                probe: probe_b.clone(),
                buffer_probe: fn64_audio::AudioBufferProbe::new(),
                dropped: Arc::new(AtomicBool::new(false)),
            }),
            8,
        );
        let live_b_guard = host_execution_phase(fn64_audio::HostExecutionPhase::ViScanout);
        assert_eq!(probe_b.phase(), fn64_audio::HostExecutionPhase::ViScanout);

        // Dropping Session A's stale guard must neither panic nor restore
        // Session B's phase back to Waiting.
        drop(stale_guard);
        assert_eq!(probe_b.phase(), fn64_audio::HostExecutionPhase::ViScanout);

        drop(live_b_guard);
        assert_eq!(probe_b.phase(), fn64_audio::HostExecutionPhase::Waiting);
        let _ = crate::teardown_and_reset_session();
    }
}

/// Counts a non-audio shim start when `osSpTaskStartGo_recomp` leaves by any
/// of its returns. A start the interpreter rejects panics into the guest crash
/// boundary instead, and is not counted.
///
/// Dropping the guard is the count, so a guard must never exist for a start
/// that should not count: `arm` is the only constructor. An eagerly built
/// guard (`then_some(Self(..))`) was dropped on the spot and double-counted
/// every audio start.
pub(crate) struct CountShimStartOnSuccess(OsTaskHeader);

impl CountShimStartOnSuccess {
    pub(crate) fn arm(counts: bool, header: OsTaskHeader) -> Option<Self> {
        counts.then(|| Self(header))
    }
}

impl Drop for CountShimStartOnSuccess {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            with_executor(|exec| exec.count_shim_start(self.0));
        }
    }
}

/// A graphics diagnostic skip synthesizes completion without running the
/// microcode, so it must not count as an executed RSP start.
pub(crate) fn shim_start_runs_non_audio_task(
    is_gfx: bool,
    policy: GraphicsTaskExecutionPolicy,
) -> bool {
    !is_gfx || diagnostic_graphics_dp_full_sync(policy).is_none()
}

pub(crate) fn diagnostic_graphics_dp_full_sync(
    policy: GraphicsTaskExecutionPolicy,
) -> Option<fn64_render::DpFullSyncStatus> {
    (policy == GraphicsTaskExecutionPolicy::DiagnosticSkip)
        .then_some(fn64_render::DpFullSyncStatus::Reached)
}

/// `osSpTaskYield(void)` -- signals the RSP to yield its current task back
/// to the CPU, returning immediately (asynchronous request, not a
/// blocking wait -- `osSpTaskYielded` is the separate poll/wait-for-
/// completion call, already implemented above). Verified real call site:
/// `funcs_41.c:32`, a bare `jal` with no register setup. This crate's
/// SIG0 is still recorded in the live SP status register even though the
/// current HLE task path executes atomically. That makes raw MMIO, custom LLE
/// microcode, and the OS shim share one observable handshake instead of
/// silently discarding the request. Mid-HLE-task preemption remains a separate
/// scheduler/timing frontier.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osSpTaskYield_recomp(_rdram: *mut u8, _ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osSpTaskYield_recomp", || {
        crate::pi::write_live_sp_status(fn64_runtime::SP_SET_YIELD);
    })
}

thread_local! {
    /// Stashed `OSTask_t` header for a raw MMIO-kicked `M_GFXTASK` so
    /// `settle_rsp_dp_submissions` can offer a read-only Presentation-only
    /// observation to `RENDER_BACKEND` immediately before LLE raw-DPC planning.
    pub(crate) static RAW_GFX_PRESENTATION_HEADER: RefCell<Option<fn64_runtime::OsTaskHeader>> =
        const { RefCell::new(None) };
}

/// A guest started the RSP by clearing HALT through raw `SP_STATUS` MMIO
/// rather than through the libultra task shim.
///
/// This runs the same LLE interpreter the task lane runs; the only difference
/// is that interpreter ownership is a [`RspInterpreterOwner::RawKick`] rather
/// than a task lineage, because there is no `OSTask` to key on. SP_PC and IMEM
/// are already latched in the fabric, so `pc` is diagnostic only.
///
/// This is what makes an unknown ROM able to drive the RSP at all: a guest
/// running its own libultra kicks the RSP itself, so `osSpTaskStartGo` never
/// needs to be identified for the RSP to run.
pub(crate) unsafe fn dispatch_raw_rsp_start(rdram: *mut u8, pc: u32) {
    assert!(
        !rdram.is_null(),
        "raw SP_STATUS clear-halt at SP_PC {pc:#06x} has no registered process RDRAM"
    );
    // Read before the run: the program may overwrite DMEM 0xfc0. The
    // osSpTaskLoad shim already counted this task only if its unconsumed token
    // still describes the image in DMEM; a raw DMA may have replaced it.
    let (header, admission) = with_host(|host| {
        let header = fn64_runtime::OsTaskHeader::from_dmem(
            host.device_fabric
                .rsp_memory()
                .bank(fn64_runtime::RspMemoryBank::Dmem),
        );
        let admission = match host.loaded_rsp_task.as_ref() {
            Some(loaded) if loaded.header == header => {
                fn64_runtime::RawKickAdmission::ShimAdmissionPending {
                    generation: loaded.admission_generation.get(),
                }
            }
            _ => fn64_runtime::RawKickAdmission::Unadmitted,
        };
        (header, admission)
    });
    let raw_gfx_header = (header.task_type == fn64_runtime::M_GFXTASK
        && (header.flags & fn64_runtime::OS_TASK_YIELDED) == 0
        && GRAPHICS_TASK_EXECUTION_POLICY.with(Cell::get)
            == GraphicsTaskExecutionPolicy::HleOptimized)
        .then_some(header);
    RAW_GFX_PRESENTATION_HEADER.with(|cell| cell.replace(raw_gfx_header));
    let result = unsafe { start_pollable_lle(rdram, 0, None, None, None, None, None) };
    RAW_GFX_PRESENTATION_HEADER.with(|cell| cell.replace(None));
    // Counted only once the interpreter accepted and ran the kick.
    with_executor(|exec| exec.start_raw_kick(header, admission));
    let Some(mut lle) = result else { return };
    let plan = lle.raw_completion_plan("raw SP kick");
    let latency = fn64_runtime::Cycles::new(fn64_audio::rsp::rsp_cycles_to_master(lle.rsp_cycles));
    with_host(|host| {
        host.device_fabric
            .start_whole_run_rcp_task(plan, latency, &lle.signal_writes, lle.yield_response)
    })
    .unwrap_or_else(|error| {
        panic!("raw SP_STATUS clear-halt at SP_PC {pc:#06x} completion: {error}")
    });
    if let Some(pending) = lle.pending_raw_dpc_task_batch.take() {
        schedule_raw_dpc_task_batch(pending, lle.rsp_cycles);
    }
    // No lineage to retire: a raw kick never entered `rsp_task_lineages`.
}

/// Monotonic index of LleAccuracy audio task executions in this process,
/// for the diagnostic dump window below.
fn audio_task_diagnostic_index() -> u64 {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Diagnostic-only pre/post RDRAM dump of audio tasks, for off-line replay
/// through a reference RSP (root-causing the WM2000 intro crackle).
/// `FN64_AUDIO_TASK_DUMP_DIR` enables it; `FN64_AUDIO_TASK_DUMP_SKIP` /
/// `FN64_AUDIO_TASK_DUMP_COUNT` (defaults 0 / 8) bound the window.
/// `FN64_AUDIO_TASK_LOG=1` logs every audio task index instead.
/// # Safety
/// `rdram` must point at the registered RDRAM allocation (>= 8 MiB).
unsafe fn audio_task_diagnostic_dump(
    index: u64,
    rdram: *mut u8,
    header: OsTaskHeader,
    phase: &str,
) {
    if crate::diag_env::diag_env_present("FN64_AUDIO_TASK_LOG") && phase == "pre" {
        eprintln!("[fn64-abi] audio task #{index}");
    }
    let Some(dir) = crate::diag_env::diag_env("FN64_AUDIO_TASK_DUMP_DIR") else {
        return;
    };
    let env_u64 = |name: &'static str, default: u64| {
        crate::diag_env::diag_env(name)
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    let skip = env_u64("FN64_AUDIO_TASK_DUMP_SKIP", 0);
    let count = env_u64("FN64_AUDIO_TASK_DUMP_COUNT", 8);
    if index < skip || index >= skip + count {
        return;
    }
    let dir = std::path::PathBuf::from(dir);
    // SAFETY: this diagnostic runs at a task boundary on the registered
    // process allocation, which covers physical RDRAM; the guard rejects a
    // null base and does not outlive this call.
    let rdram_guard = unsafe {
        crate::rdram_view::ProcessRdram::new(rdram, fn64_runtime::rdram::DEFAULT_RDRAM_SIZE)
    };
    let rdram_bytes = rdram_guard.storage();
    let write = |name: String, bytes: &[u8]| {
        if let Err(error) = std::fs::write(dir.join(&name), bytes) {
            eprintln!("[fn64-abi] audio task dump {name} failed: {error}");
        }
    };
    write(format!("task_{index:05}.{phase}.rdram"), rdram_bytes);
    let dmem = with_host(|host| {
        *fn64_runtime::rsp::RspMemory::from_snapshot(host.device_fabric.rsp_memory().snapshot())
            .bank(fn64_runtime::RspMemoryBank::Dmem)
    });
    write(format!("task_{index:05}.{phase}.dmem"), &dmem);
    if phase == "pre" {
        let words: [u32; 16] = [
            header.task_type,
            header.flags,
            header.ucode_boot,
            header.ucode_boot_size,
            header.ucode,
            header.ucode_size,
            header.ucode_data,
            header.ucode_data_size,
            header.dram_stack,
            header.dram_stack_size,
            header.output_buff,
            header.output_buff_size,
            header.data_ptr,
            header.data_size,
            header.yield_data_ptr,
            header.yield_data_size,
        ];
        let mut meta = Vec::with_capacity(64);
        for word in words {
            meta.extend_from_slice(&word.to_be_bytes());
        }
        write(format!("task_{index:05}.meta"), &meta);
        eprintln!("[fn64-abi] dumped audio task #{index}");
    }
}

impl ThreadedRenderBackend {
    fn record_busy(begin: Option<std::time::Instant>) {
        if let Some(begin) = begin {
            WORKER_BUSY_NS.fetch_add(
                begin.elapsed().as_nanos() as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
    }

    pub(super) fn start_private_prefix(
        &mut self,
        capture: fn64_render::OwnedRawDpcCapture,
        storage: &[u8],
        started: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> bool {
        let Some(backend) = self.ready.as_mut() else {
            return false;
        };
        let on_raster_start = started.map(|flag| {
            Box::new(move || flag.store(true, std::sync::atomic::Ordering::Release))
                as Box<dyn FnOnce() + Send>
        });
        let Some(job) = backend.prepare_raw_dpc_prefix(capture, storage, on_raster_start) else {
            return false;
        };
        // The worker may finish before the next END or after BREAK. FIFO
        // ordering puts both cases before Execute while the live backend
        // stays here for DMA invalidation and canonical planning.
        let record_busy = RECORD_PUMPS.get();
        let job: Box<dyn FnOnce() + Send> = if record_busy {
            Box::new(move || {
                let begin = std::time::Instant::now();
                job();
                Self::record_busy(Some(begin));
            })
        } else {
            job
        };
        if self
            .command_tx
            .send(ThreadedRenderWorkerCommand::Prefix(job))
            .is_err()
        {
            self.resume_worker_panic("queuing a private RDP prefix");
        }
        true
    }
}

// Admission re-enters with_host for the fabric. Move the cached allocation
// across that borrow and return the full image even on an admission error.
struct RspBootImage {
    address: u32,
    size: usize,
    bytes: Vec<u8>,
}

impl RspBootImage {
    fn take(address: u32, size: usize, extend: impl FnOnce(&mut Vec<u8>)) -> Self {
        let bytes = with_host(|host| {
            let image = host.rsp_boot_images.entry(address).or_default();
            extend(image);
            std::mem::take(image)
        });
        Self {
            address,
            size,
            bytes,
        }
    }
}

impl std::ops::Deref for RspBootImage {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.bytes[..self.size]
    }
}

impl Drop for RspBootImage {
    fn drop(&mut self) {
        with_host(|host| {
            host.rsp_boot_images
                .insert(self.address, std::mem::take(&mut self.bytes));
        });
    }
}

#[test]
fn steady_state_boot_admission_borrows_the_full_cached_image() {
    let addr = 0x80;
    let image = RspBootImage::take(addr, 512, |bytes| {
        bytes.extend((0..512).map(|i| i as u8));
    });
    let expected = (image.as_ptr(), image.bytes.capacity());
    drop(image);
    for task in 0..128 {
        let size = if task % 2 == 0 { 8 } else { 512 };
        let image = RspBootImage::take(addr, size, |_| {});
        assert_eq!((image.as_ptr(), image.bytes.capacity()), expected);
        assert_eq!(image.len(), size);
        assert!(image.iter().enumerate().all(|(i, &byte)| byte == i as u8));
    }
    with_host(|host| {
        let cached = host.rsp_boot_images.remove(&addr).unwrap();
        assert_eq!((cached.as_ptr(), cached.len()), (expected.0, 512));
    });
}

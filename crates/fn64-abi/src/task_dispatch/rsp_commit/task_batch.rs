use super::*;

pub(super) fn raw_dpc_task_batch_enabled() -> bool {
    !crate::diag_env::diag_env("FN64_RAW_DPC_TASK_BATCH").is_some_and(|value| value == "0")
}

fn task_guest_read_arena_enabled() -> bool {
    !crate::diag_env::diag_env("FN64_TASK_GUEST_READ_ARENA").is_some_and(|value| value == "0")
}

pub(super) fn renderer_copyback_batch_enabled() -> bool {
    !crate::diag_env::diag_env("FN64_RENDER_COPYBACK_BATCH").is_some_and(|value| value == "0")
}

pub(super) mod renderer_copyback_census {
    use std::sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        OnceLock,
    };

    static CALLS: AtomicU64 = AtomicU64::new(0);
    static WRITES: AtomicU64 = AtomicU64::new(0);
    static BYTES: AtomicU64 = AtomicU64::new(0);
    static ELAPSED_NS: AtomicU64 = AtomicU64::new(0);

    fn enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            crate::diag_env::diag_env("FN64_RENDER_COPYBACK_CENSUS")
                .is_some_and(|value| value == "1")
        })
    }

    pub(in crate::task_dispatch::rsp_commit) fn started() -> Option<std::time::Instant> {
        enabled().then(std::time::Instant::now)
    }

    pub(in crate::task_dispatch::rsp_commit) fn record(
        started: Option<std::time::Instant>,
        writes: usize,
        bytes: usize,
    ) {
        let Some(started) = started else {
            return;
        };
        WRITES.fetch_add(u64::try_from(writes).unwrap_or(u64::MAX), Relaxed);
        BYTES.fetch_add(u64::try_from(bytes).unwrap_or(u64::MAX), Relaxed);
        ELAPSED_NS.fetch_add(
            u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
            Relaxed,
        );
        let calls = CALLS.fetch_add(1, Relaxed) + 1;
        if calls % 100 == 0 {
            let elapsed_ns = ELAPSED_NS.load(Relaxed);
            eprintln!(
                "[renderer-copyback-census] calls={calls} writes={} bytes={} total_ms={:.3} ms/call={:.3}",
                WRITES.load(Relaxed),
                BYTES.load(Relaxed),
                elapsed_ns as f64 / 1_000_000.0,
                elapsed_ns as f64 / 1_000_000.0 / calls as f64,
            );
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TaskBatchPhaseRunningTotals {
    pub tasks: u64,
    pub members: u64,
    pub total_ns: u64,
    pub setup_ns: u64,
    pub plan_bind_ns: u64,
    pub guest_reads_ns: u64,
    pub staged_writes_ns: u64,
    pub copyback_ns: u64,
    pub publication_ns: u64,
}

/// Existing task-batch clocks, exposed without adding a read or timing site.
pub fn task_batch_phase_running_totals() -> Option<TaskBatchPhaseRunningTotals> {
    task_batch_phase_census::running_totals()
}

mod task_batch_phase_census {
    use super::TaskBatchPhaseRunningTotals;
    use std::sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        OnceLock,
    };

    #[derive(Clone, Copy)]
    pub(super) enum Phase {
        Setup,
        PlanBind,
        GuestReads,
        WorkerWait,
        StagedWrites,
        Copyback,
        Publication,
    }

    impl Phase {
        const fn index(self) -> usize {
            match self {
                Self::Setup => 0,
                Self::PlanBind => 1,
                Self::GuestReads => 2,
                Self::WorkerWait => 3,
                Self::StagedWrites => 4,
                Self::Copyback => 5,
                Self::Publication => 6,
            }
        }
    }

    const PHASE_COUNT: usize = 7;
    const LABELS: [&str; PHASE_COUNT] = [
        "setup",
        "plan-bind",
        "guest-reads",
        "worker-wait",
        "staged-writes",
        "copyback",
        "publication",
    ];
    static TASKS: AtomicU64 = AtomicU64::new(0);
    static MEMBERS: AtomicU64 = AtomicU64::new(0);
    static TOTAL_NS: AtomicU64 = AtomicU64::new(0);
    static GUEST_READS: AtomicU64 = AtomicU64::new(0);
    static GUEST_READ_BYTES: AtomicU64 = AtomicU64::new(0);
    static UNIQUE_GUEST_RANGES: AtomicU64 = AtomicU64::new(0);
    static UNIQUE_GUEST_BYTES: AtomicU64 = AtomicU64::new(0);
    static PHASE_NS: [AtomicU64; PHASE_COUNT] = [const { AtomicU64::new(0) }; PHASE_COUNT];

    pub(super) fn enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            crate::diag_env::diag_env("FN64_TASK_BATCH_PHASE_CENSUS")
                .is_some_and(|value| value == "1")
        })
    }

    pub(super) fn running_totals() -> Option<TaskBatchPhaseRunningTotals> {
        if !enabled() {
            return None;
        }
        Some(TaskBatchPhaseRunningTotals {
            tasks: TASKS.load(Relaxed),
            members: MEMBERS.load(Relaxed),
            total_ns: TOTAL_NS.load(Relaxed),
            setup_ns: PHASE_NS[Phase::Setup.index()].load(Relaxed),
            plan_bind_ns: PHASE_NS[Phase::PlanBind.index()].load(Relaxed),
            guest_reads_ns: PHASE_NS[Phase::GuestReads.index()].load(Relaxed),
            staged_writes_ns: PHASE_NS[Phase::StagedWrites.index()].load(Relaxed),
            copyback_ns: PHASE_NS[Phase::Copyback.index()].load(Relaxed),
            publication_ns: PHASE_NS[Phase::Publication.index()].load(Relaxed),
        })
    }

    pub(super) fn started() -> Option<std::time::Instant> {
        enabled().then(std::time::Instant::now)
    }

    pub(super) fn timed<R>(phase: Phase, operation: impl FnOnce() -> R) -> R {
        let started = started();
        let result = operation();
        finish_phase(phase, started);
        result
    }

    pub(super) fn finish_phase(phase: Phase, started: Option<std::time::Instant>) {
        if let Some(started) = started {
            PHASE_NS[phase.index()].fetch_add(elapsed_ns(started), Relaxed);
        }
    }

    pub(super) fn note_guest_read_shape(
        reads: usize,
        bytes: u64,
        unique_ranges: usize,
        unique_bytes: u64,
    ) {
        if !enabled() {
            return;
        }
        GUEST_READS.fetch_add(
            u64::try_from(reads).expect("task-batch guest-read count exceeds u64"),
            Relaxed,
        );
        GUEST_READ_BYTES.fetch_add(bytes, Relaxed);
        UNIQUE_GUEST_RANGES.fetch_add(
            u64::try_from(unique_ranges).expect("task-batch unique guest-range count exceeds u64"),
            Relaxed,
        );
        UNIQUE_GUEST_BYTES.fetch_add(unique_bytes, Relaxed);
    }

    pub(super) fn finish(started: Option<std::time::Instant>, member_count: usize) {
        let Some(started) = started else {
            return;
        };
        TOTAL_NS.fetch_add(elapsed_ns(started), Relaxed);
        MEMBERS.fetch_add(
            u64::try_from(member_count).expect("task-batch member count exceeds u64"),
            Relaxed,
        );
        let tasks = TASKS.fetch_add(1, Relaxed) + 1;
        if tasks % 30 != 0 {
            return;
        }
        let members = MEMBERS.load(Relaxed);
        let total_ns = TOTAL_NS.load(Relaxed);
        eprintln!(
            "[task-batch-phase] tasks={tasks} members={members} total_ms={:.3} ms/task={:.3} ms/member={:.3}",
            millis(total_ns),
            millis(total_ns) / tasks as f64,
            millis(total_ns) / members as f64,
        );
        eprintln!(
            "[task-batch-phase] guest_reads={} bytes={} unique_ranges={} unique_bytes={} exact_duplicate_bytes={:.1}%",
            GUEST_READS.load(Relaxed),
            GUEST_READ_BYTES.load(Relaxed),
            UNIQUE_GUEST_RANGES.load(Relaxed),
            UNIQUE_GUEST_BYTES.load(Relaxed),
            duplicate_percentage(
                GUEST_READ_BYTES.load(Relaxed),
                UNIQUE_GUEST_BYTES.load(Relaxed),
            ),
        );
        for (label, elapsed) in LABELS.iter().zip(PHASE_NS.iter()) {
            let elapsed_ns = elapsed.load(Relaxed);
            eprintln!(
                "[task-batch-phase]   {label:<13} {:>9.3} ms  {:>7.3} ms/task",
                millis(elapsed_ns),
                millis(elapsed_ns) / tasks as f64,
            );
        }
        let measured_ns = PHASE_NS
            .iter()
            .map(|elapsed| elapsed.load(Relaxed))
            .sum::<u64>();
        let other_ns = total_ns.saturating_sub(measured_ns);
        eprintln!(
            "[task-batch-phase]   session+other {:>9.3} ms  {:>7.3} ms/task",
            millis(other_ns),
            millis(other_ns) / tasks as f64,
        );
    }

    fn elapsed_ns(started: std::time::Instant) -> u64 {
        u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    fn millis(nanos: u64) -> f64 {
        nanos as f64 / 1_000_000.0
    }

    fn duplicate_percentage(total: u64, unique: u64) -> f64 {
        if total == 0 {
            return 0.0;
        }
        total.saturating_sub(unique) as f64 * 100.0 / total as f64
    }
}

type BatchRequest = (fn64_runtime::DpcSubmissionSource, u32, u32, u64);
const MAX_CACHED_BATCH_REQUESTS: usize = 4096;

thread_local! {
    static BATCH_REQUESTS: Cell<Vec<BatchRequest>> = const { Cell::new(Vec::new()) };
}

pub(in crate::task_dispatch) fn reset_batch_requests() {
    BATCH_REQUESTS.set(Vec::new());
}

fn with_batch_requests<T>(
    streams: &[ClosedDpStream],
    reserve: impl FnOnce(&[BatchRequest]) -> T,
) -> (fn64_render::RawRdpStructuralWorkload, T) {
    let mut requests = BATCH_REQUESTS.take();
    let mut structural = fn64_render::RawRdpStructuralWorkload::default();
    requests.extend(streams.iter().map(|stream| {
        structural = structural.merge(stream.workload);
        let (start, end) = stream.final_segment_range();
        (stream.dpc_source(), start, end, stream.temporal_span())
    }));
    let result = reserve(&requests);
    if requests.capacity() <= MAX_CACHED_BATCH_REQUESTS {
        requests.clear();
        BATCH_REQUESTS.set(requests);
    }
    (structural, result)
}

pub(crate) struct PendingRawDpcTaskBatch {
    rdram: usize,
    reservation: fn64_runtime::device::ReservedDpcSubmissionBatch,
    /// The already-opened transaction for this batch's first member, carried
    /// with the single [`DpcAckGuard`] its `new` minted. The guard travels
    /// with the transaction so the eventual `validate_atomic_completion` can
    /// consume it -- there is no way to reconstruct one here.
    active: Option<(LiveDpcTransaction, DpcAckGuard)>,
    pub(super) observations: Vec<RspRdpObservationKind>,
    full_sync_count: usize,
    member_count: usize,
    task_census_started: Option<std::time::Instant>,
    pub(crate) render_observation: Option<crate::render_observation::PendingRenderBatchObservation>,
    guest_task_observation: Option<(
        crate::render_observation::PendingGuestTaskObservation,
        crate::GuestTaskOutcome,
    )>,
    execution_mechanism: Option<fn64_render::RawDpcTaskBatchExecutionMechanism>,
    worker_span: Option<crate::render_observation::RenderWorkerSpan>,
    join_cause: Option<crate::RenderBatchJoinCause>,
    visual_evidence: Option<PendingRawDpcVisualBatchEvidence>,
    /// The batch's raw RDP command words, retained ONLY while
    /// `FN64_RENDER_JOIN_CENSUS` is armed (Task 6.2 Step 1). The join site in
    /// `osSpTaskStartGo_recomp` needs the in-flight stream to derive the
    /// batch's `SetColorImage`/`LoadBlock`/`LoadTile` ranges, and nothing else
    /// on this struct survives the worker handoff carrying them. `None` in
    /// every unarmed run, so the clone is not paid for by default.
    census_command_words: Option<Vec<u32>>,
    /// Exact structural plus declared TMEM/color footprint of every member,
    /// the sole input to the batch's deterministic retirement deadline.
    retirement_workload: fn64_render::RawDpcWorkloadInputs,
    /// The drawing work, while the retirement policy or the cost shadow uses it.
    pub(crate) work: Option<crate::task_dispatch::rdp_work::TaskWork>,
    pub(crate) released_cycles: Option<fn64_render::RdpCpuCycles>,
    /// Ordered per-target-run publication schedule under `WorkV3` when the
    /// batch contains at least two write-bearing target runs.
    pub(crate) run_schedule: Option<fn64_render::BatchRunSchedule>,
    /// Physical RDRAM write ranges declared at plan time, watched so a CPU
    /// store into an active render target flushes pending RDP writes first.
    declared_write_ranges: Vec<(u32, u32)>,
}

struct PendingRawDpcVisualMemberEvidence {
    capture: fn64_render::OwnedRawDpcCapture,
    guest_read_plan: fn64_render::ir::DeferredGuestReadPlan,
    guest_reads: Vec<fn64_render::RawDpcVisualGuestReadV1>,
}

struct PendingRawDpcVisualBatchEvidence {
    identity: [u8; 32],
    members: Vec<PendingRawDpcVisualMemberEvidence>,
}

fn capture_raw_dpc_visual_vi_registers() -> fn64_render::ViScanoutRegisters {
    with_host(|host| crate::pi::read_vi_scanout_registers(&mut host.device_fabric))
}

impl PendingRawDpcTaskBatch {
    /// The batch's raw RDP command words, present only while the Task 6.2
    /// join census is armed. Empty slice otherwise, which the census
    /// classifies as indeterminate rather than as a false disjoint.
    pub(crate) fn census_command_words(&self) -> &[u32] {
        self.census_command_words.as_deref().unwrap_or(&[])
    }

    /// Token of the member activated at handoff; the fabric retirement is
    /// bound to it.
    pub(crate) fn first_dpc_token(&self) -> u64 {
        self.reservation.submissions()[0].token
    }

    #[cfg(feature = "recomp-rs")]
    pub(crate) fn rdram_ptr(&self) -> usize {
        self.rdram
    }

    pub(crate) fn take_declared_write_ranges(&mut self) -> Vec<(u32, u32)> {
        std::mem::take(&mut self.declared_write_ranges)
    }

    pub(crate) fn retirement_workload(&self) -> fn64_render::RawDpcWorkloadInputs {
        self.retirement_workload
    }

    pub(crate) fn retirement_completion(&self) -> fn64_runtime::DpcRetirementCompletion {
        if self.full_sync_count == 0 {
            fn64_runtime::DpcRetirementCompletion::NoInterrupt
        } else {
            fn64_runtime::DpcRetirementCompletion::FullSync
        }
    }

    pub(crate) fn note_join(&mut self, cause: crate::RenderBatchJoinCause) {
        assert!(
            self.join_cause.replace(cause).is_none(),
            "raw-DPC guest task joined twice"
        );
        if let Some(observation) = self.render_observation.as_mut() {
            observation.note_join(cause);
        }
    }

    pub(crate) fn take_process_exit_guest_task_observation(
        &mut self,
    ) -> Option<crate::GuestTaskObservation> {
        let (observation, _) = self.guest_task_observation.take()?;
        let batch_id = self
            .render_observation
            .as_ref()
            .expect("guest task raw-DPC queue lost its paired batch observation")
            .batch_id();
        Some(observation.complete(
            crate::GuestTaskOutcome::AbandonedAtProcessExit,
            crate::emulated_now(),
            crate::GuestRspDispatchLane::Interpreted,
            crate::GuestTaskRdpExecution::Unavailable,
            crate::GuestTaskQueueIdentity::RawDpcTaskBatch { batch_id },
            crate::RenderBatchHostThread::RdpWorker,
            None,
        ))
    }
}

pub(crate) enum RawDpcTaskBatchDispatch {
    Complete(
        fn64_render::DpFullSyncStatus,
        Vec<RspRdpObservationKind>,
        Option<crate::render_observation::CompletedRenderBatchObservation>,
        Option<crate::GuestTaskObservation>,
    ),
    Pending(PendingRawDpcTaskBatch),
}

pub(crate) fn dispatch_raw_dpc_task_batch_via_session(
    rdram: *mut u8,
    runs: Vec<CoalescedDpRun>,
    deferred_dpc_history: &fn64_audio::rsp::runtime::RspDeferredDpcHistory,
    guest_task_observation: Option<(
        crate::render_observation::PendingGuestTaskObservation,
        crate::GuestTaskOutcome,
    )>,
) -> Result<RawDpcTaskBatchDispatch, crate::GuestCrashReport> {
    assert!(
        !runs.is_empty(),
        "a task batch must contain at least one DPC run"
    );
    let task_census_started = task_batch_phase_census::started();
    let setup_census_started = task_batch_phase_census::started();
    let closed_streams = match assemble_closed_dp_streams(runs) {
        Ok(streams) => streams,
        Err(incomplete) => {
            return Err(crate::guest_crash::raise_or_return_fault(
                "dispatch_raw_dpc_task_batch",
                incomplete.to_string(),
            ));
        }
    };
    let member_count = closed_streams.len();
    let real = unsafe { renderer_rdram_slice(rdram) };
    let (batch_structural, reservation) = with_batch_requests(&closed_streams, |requests| {
        with_host(|host| {
            host.device_fabric
                .reserve_dpc_submission_batch_with_temporal_spans(requests)
        })
    });
    let mut reservation =
        reservation.unwrap_or_else(|error| panic!("reserving raw-DPC task batch: {error}"));
    let reserved = reservation.submissions();

    let mut captures = Vec::with_capacity(closed_streams.len());
    let mut observations = Vec::with_capacity(closed_streams.len());
    // Task 6.2 Step 1: retained only while the join census is armed.
    let mut census_command_words = crate::task_dispatch::render_join_census::armed().then(Vec::new);
    let mut run_planner = crate::task_dispatch::rdp_work::charged_drawing_state()
        .map(fn64_render::BatchRunPlanner::new);
    if crate::task_dispatch::rdp_retirement_policy()
        == fn64_render::RdpRetirementPolicyId::ReleasedV4
    {
        let remaining = with_host(|host| {
            let fabric = &host.device_fabric;
            fabric
                .pending_dpc_retirements()
                .last()
                .map_or(0, |previous| {
                    previous.deadline().get().saturating_sub(fabric.now().get())
                })
        });
        run_planner
            .as_mut()
            .expect("release-aware planner")
            .busy_for(fn64_render::RdpCpuCycles::new(remaining));
    }
    let mut work = crate::task_dispatch::rdp_work::TaskWork::begin();
    let mut read_epoch_boundaries = Vec::with_capacity(closed_streams.len());
    let mut timing_members =
        crate::render_observation::enabled().then(|| Vec::with_capacity(member_count));
    let mut full_sync_count = 0usize;
    for (member_index, (mut stream, reserved)) in
        closed_streams.into_iter().zip(reserved).enumerate()
    {
        if let Some(members) = timing_members.as_mut() {
            let member_ordinal =
                u32::try_from(member_index).expect("raw-DPC task member ordinal exceeds u32");
            members.push(crate::RenderBatchMemberTimingObservation {
                member_ordinal,
                transaction: fn64_runtime::DpcTransactionId::from_submission(*reserved),
                structural_workload: stream.workload,
                dp_end_boundaries: stream
                    .read_epoch_boundaries
                    .iter()
                    .map(|boundary| crate::RenderBatchDpEndBoundaryObservation {
                        command_end_byte_offset: boundary.command_end_byte_offset,
                        dp_end_step: boundary.dp_end_step,
                    })
                    .collect(),
            });
        }
        read_epoch_boundaries.push(core::mem::take(&mut stream.read_epoch_boundaries));
        let (capture, member_observations, sites) =
            build_task_batch_capture(real, stream, reserved.token);
        if census_command_words.is_some() || work.is_some() {
            let words = capture.submission().command_words();
            if let Some(census_words) = census_command_words.as_mut() {
                census_words.extend_from_slice(&words);
            }
            if let Some(work) = work.as_mut() {
                let boundaries = &read_epoch_boundaries[member_index];
                let mut index = 0;
                work.count_with_planner(&words, run_planner.as_mut(), |end| {
                    while (boundaries[index].command_end_byte_offset as usize) < end {
                        index += 1;
                    }
                    boundaries[index].release_cycle
                });
            }
        }
        full_sync_count = full_sync_count
            .checked_add(sites)
            .expect("task FullSync count overflow");
        captures.push(capture);
        observations.extend(member_observations);
    }
    assert!(
        full_sync_count <= 1,
        "one RSP task cannot reserve the single live DP FullSync slot more than once"
    );
    let visual_captures = crate::visual_checkpoint_observation::enabled().then(|| {
        let identity = fn64_render::raw_dpc_visual_task_batch_identity_v1(&captures)
            .unwrap_or_else(|error| panic!("raw-DPC visual task-batch identity: {error:?}"));
        (identity, captures.clone())
    });
    task_batch_phase_census::finish_phase(
        task_batch_phase_census::Phase::Setup,
        setup_census_started,
    );

    // The census denominator remains physical DPC submissions, even though
    // this path deliberately collapses their renderer transaction. Counting
    // the task as one would make the A/B's per-submission phase averages
    // incomparable precisely when batching is enabled.
    for _ in 0..member_count {
        crate::session_phase_census::note_submission();
    }
    let planned_result = RENDER_BACKEND.with(|backend_cell| {
        RAW_DPC_SESSION.with(|session_cell| {
            let mut backend = backend_cell.borrow_mut();
            let backend = backend
                .as_mut()
                .expect("task-batch raw-DPC backend vanished");
            let session = session_cell.borrow();
            let session = session
                .as_ref()
                .expect("task-batch raw-DPC session vanished");
            let plan_requests =
                task_batch_phase_census::timed(task_batch_phase_census::Phase::PlanBind, || {
                    captures
                        .into_iter()
                        .map(|capture| session.plan_request(capture))
                        .collect()
                });
            crate::session_phase_census::timed(crate::session_phase_census::Phase::Plan, || {
                backend
                    .backend_mut("plan_raw_dpc_task_batch")
                    .plan_raw_dpc_task_batch(plan_requests)
            })
        })
    });
    let planned = match planned_result {
        Ok(planned) => planned,
        Err(error) => {
            return Err(crate::guest_crash::raise_or_return_fault(
                "plan_raw_dpc_task_batch",
                format!("plan_raw_dpc_task_batch: {error}"),
            ));
        }
    };
    let released_cycles = run_planner
        .as_ref()
        .map(|planner| planner.completion_cycles());
    let run_schedule = run_planner.and_then(|mut planner| {
        for (member_index, member) in planned.iter().enumerate() {
            member.observe_run_schedule(&mut planner, member_index);
        }
        planner.finish(member_count)
    });
    // Match the ordinary path's census boundary exactly: capturing logical
    // guest bytes is outside `Phase::Finalize`; only typed
    // `finalize_and_submit` validation is inside it. Including capture here
    // would charge batching for work both lanes perform and fabricate a
    // finalize regression in the A/B.
    if task_batch_phase_census::enabled() {
        let mut unique_ranges = std::collections::HashSet::new();
        let mut read_count = 0usize;
        let mut read_bytes = 0u64;
        for member in &planned {
            for read in member.guest_read_plan().reads() {
                read_count = read_count
                    .checked_add(1)
                    .expect("task-batch guest-read count overflow");
                read_bytes = read_bytes
                    .checked_add(u64::from(read.range().len()))
                    .expect("task-batch guest-read byte count overflow");
                unique_ranges.insert(read.range());
            }
        }
        let unique_bytes = unique_ranges.iter().fold(0u64, |total, range| {
            total
                .checked_add(u64::from(range.len()))
                .expect("task-batch unique guest-read byte count overflow")
        });
        task_batch_phase_census::note_guest_read_shape(
            read_count,
            read_bytes,
            unique_ranges.len(),
            unique_bytes,
        );
    }
    let mut declared_write_ranges = Vec::new();
    if cfg!(feature = "recomp-rs") {
        for member in &planned {
            member.extend_declared_rdram_write_ranges(&mut declared_write_ranges);
        }
        fn64_render::PlannedRawDpcSubmission::coalesce_rdram_write_ranges(
            &mut declared_write_ranges,
        );
    }
    let retirement_workload = planned.iter().fold(
        fn64_render::RawDpcWorkloadInputs::new(batch_structural, 0, 0),
        |inputs, member| {
            inputs.merge(fn64_render::RawDpcWorkloadInputs::new(
                fn64_render::RawRdpStructuralWorkload::default(),
                member.declared_tmem_load_bytes(),
                member.declared_color_write_bytes(),
            ))
        },
    );
    if super::session_dispatch::has_gpu_resident_ranges() {
        for member in &planned {
            for read in member.guest_read_plan().reads() {
                super::session_dispatch::sync_gpu_resident_range_if_overlapping(
                    real,
                    read.range(),
                );
            }
        }
    }
    let use_guest_read_arena = task_guest_read_arena_enabled();
    let mut guest_read_arena = TaskGuestReadCaptureArena::new(real, deferred_dpc_history);
    let planned_with_reads =
        task_batch_phase_census::timed(task_batch_phase_census::Phase::GuestReads, || {
            planned
                .into_iter()
                .zip(read_epoch_boundaries)
                .map(|(member, boundaries)| {
                    let reads = if use_guest_read_arena {
                        guest_read_arena.capture(member.guest_read_plan(), &boundaries)
                    } else {
                        capture_task_batch_guest_reads(
                            &member,
                            real,
                            deferred_dpc_history,
                            &boundaries,
                        )
                    };
                    (member, reads)
                })
                .collect::<Vec<_>>()
        });
    let visual_evidence = visual_captures.map(|(identity, captures)| {
        assert_eq!(captures.len(), planned_with_reads.len());
        let members = captures
            .into_iter()
            .zip(planned_with_reads.iter())
            .map(
                |(capture, (planned, reads))| PendingRawDpcVisualMemberEvidence {
                    capture,
                    guest_read_plan: planned.guest_read_plan().clone(),
                    guest_reads: reads
                        .reads()
                        .iter()
                        .map(|read| {
                            fn64_render::RawDpcVisualGuestReadV1::new(
                                read.read(),
                                read.content_digest(),
                            )
                        })
                        .collect(),
                },
            )
            .collect();
        PendingRawDpcVisualBatchEvidence { identity, members }
    });
    let bounds_result =
        crate::session_phase_census::timed(crate::session_phase_census::Phase::Finalize, || {
            RAW_DPC_SESSION.with(|session_cell| {
                let mut session = session_cell.borrow_mut();
                let session = session
                    .as_mut()
                    .expect("task-batch raw-DPC session vanished");
                planned_with_reads
                    .into_iter()
                    .map(|(member, reads)| session.finalize_and_submit(member, reads))
                    .collect::<Result<Vec<_>, _>>()
            })
        });
    let bounds = match bounds_result {
        Ok(bounds) => bounds,
        Err(error) => {
            return Err(crate::guest_crash::raise_or_return_fault(
                "task_batch_finalize_and_submit",
                format!("task-batch finalize_and_submit: {error}"),
            ));
        }
    };
    // The RDP becomes busy when the first command range is handed off, not
    // when host rasterization later finishes. Activate that exact reserved
    // identity before the worker starts; its cancellation guard remains on
    // the emulation thread while immutable render inputs move away.
    let first_expected = *reserved
        .first()
        .expect("a non-empty batch reserves a first member");
    let first_active = match with_host(|host| {
        host.device_fabric
            .activate_reserved_dpc_submission(&mut reservation)
    }) {
        Ok(Some(active)) => active,
        Ok(None) => {
            return Err(crate::guest_crash::raise_or_return_fault(
                "activate_raw_dpc_task_batch",
                "a completed RSP task cannot activate a frozen DPC reservation".to_owned(),
            ));
        }
        Err(error) => {
            return Err(crate::guest_crash::raise_or_return_fault(
                "activate_raw_dpc_task_batch",
                format!("activating initial raw-DPC task member: {error}"),
            ));
        }
    };
    assert_eq!(first_active, first_expected);
    let render_observation =
        crate::render_observation::begin(member_count, crate::emulated_now(), timing_members);
    assert!(
        guest_task_observation.is_none() || render_observation.is_some(),
        "guest-task raw-DPC observation lost its paired batch observation"
    );
    let prepared = RENDER_BACKEND.with(|backend_cell| {
        let mut backend = backend_cell.borrow_mut();
        let backend = backend
            .as_mut()
            .expect("task-batch raw-DPC backend vanished");
        backend.start_raw_dpc_task_batch(bounds, render_observation.is_some())
    });
    let mut pending = PendingRawDpcTaskBatch {
        rdram: rdram as usize,
        reservation,
        active: Some(LiveDpcTransaction::new(first_active)),
        observations,
        full_sync_count,
        member_count,
        task_census_started,
        render_observation,
        guest_task_observation,
        execution_mechanism: None,
        worker_span: None,
        join_cause: None,
        visual_evidence,
        census_command_words,
        retirement_workload,
        work,
        released_cycles,
        run_schedule,
        declared_write_ranges,
    };
    let Some(prepared) = prepared else {
        return Ok(RawDpcTaskBatchDispatch::Pending(pending));
    };
    if let Some(observation) = pending.render_observation.as_mut() {
        observation.set_worker_span(prepared.worker_span);
        observation.set_execution_mechanism(prepared.mechanism);
    }
    pending.worker_span = prepared.worker_span;
    pending.execution_mechanism = prepared.mechanism;
    let prepared = match prepared.result {
        Ok(prepared) => prepared,
        Err(error) => {
            return Err(crate::guest_crash::raise_or_return_fault(
                "execute_raw_dpc_task_batch",
                format!("execute_raw_dpc_task_batch: {error}"),
            ));
        }
    };
    if let Some(work) = pending.work.take() {
        crate::task_dispatch::rdp_cost_shadow::finished(
            work.total(),
            crate::task_dispatch::rdp_cost_shadow::Source::RspSync,
            with_host(|host| host.device_fabric.now().get()),
        );
    }
    Ok(finish_raw_dpc_task_batch_via_session(prepared, pending))
}

fn finish_raw_dpc_task_batch_via_session(
    prepared: Vec<fn64_render::BackendPreparedRawDpc>,
    mut pending: PendingRawDpcTaskBatch,
) -> RawDpcTaskBatchDispatch {
    let real = unsafe { renderer_rdram_slice(pending.rdram as *mut u8) };
    let PendingRawDpcTaskBatch {
        reservation,
        active,
        observations,
        full_sync_count,
        member_count,
        task_census_started,
        render_observation,
        guest_task_observation,
        execution_mechanism,
        worker_span,
        join_cause,
        visual_evidence,
        ..
    } = &mut pending;
    assert_eq!(prepared.len(), reservation.submissions().len());

    let batch_copyback = visual_evidence.is_none() && prepared.len() > 1;
    let mut committed_members = batch_copyback.then(|| Vec::with_capacity(prepared.len()));
    let mut coalesced = batch_copyback.then(BatchGuestWriteCoalescer::new);

    for (member_index, member) in prepared.into_iter().enumerate() {
        let expected_fabric = reservation.submissions()[member_index];
        let submission = member.submission();
        let observation_started = render_observation
            .as_ref()
            .map(crate::render_observation::PendingRenderBatchObservation::phase_started);
        let staged_writes =
            task_batch_phase_census::timed(task_batch_phase_census::Phase::StagedWrites, || {
                RENDER_BACKEND.with(|cell| {
                    cell.borrow_mut()
                        .as_mut()
                        .expect("task-batch raw-DPC backend vanished")
                        .backend_mut("staged_guest_render_target_writes")
                        .staged_guest_render_target_writes(submission)
                })
            });
        if let (Some(observation), Some(started)) =
            (render_observation.as_mut(), observation_started)
        {
            observation.finish_staged_writes(started);
        }
        let copy_writes = (!staged_writes.is_empty()).then(|| staged_writes.clone());
        let observation_started = render_observation
            .as_ref()
            .map(crate::render_observation::PendingRenderBatchObservation::phase_started);
        let committed =
            crate::session_phase_census::timed(crate::session_phase_census::Phase::Commit, || {
                RAW_DPC_SESSION.with(|cell| {
                    let mut session = cell.borrow_mut();
                    let session = session
                        .as_mut()
                        .expect("task-batch raw-DPC session vanished");
                    if staged_writes.is_empty() {
                        session.commit_zero_guest_writes(member)
                    } else {
                        session.commit_guest_render_target_writes(member, staged_writes)
                    }
                    .unwrap_or_else(|error| panic!("task-batch guest commit: {error}"))
                })
            });
        if let (Some(observation), Some(started)) =
            (render_observation.as_mut(), observation_started)
        {
            observation.finish_commit(started);
        }
        if let Some(copy_writes) = copy_writes {
            let observation_started = render_observation
                .as_ref()
                .map(crate::render_observation::PendingRenderBatchObservation::phase_started);
            task_batch_phase_census::timed(task_batch_phase_census::Phase::Copyback, || {
                if let Some(coalesced) = coalesced.as_mut() {
                    let staged = super::session_dispatch::extract_and_validate_member_guest_writes(
                        real.len(),
                        submission,
                        &copy_writes,
                        false,
                    );
                    coalesced.push_staged(staged);
                } else {
                    copy_committed_guest_writes(real, submission, &copy_writes);
                }
            });
            if let (Some(observation), Some(started)) =
                (render_observation.as_mut(), observation_started)
            {
                observation.finish_copyback(started);
            }
        }

        if let Some(committed_members) = committed_members.as_mut() {
            committed_members.push(CommittedMemberForPublication {
                member_index,
                expected_fabric,
                submission,
                committed,
            });
        } else {
            publish_committed_task_batch_member(
                real,
                member_index,
                expected_fabric,
                submission,
                committed,
                reservation,
                active,
                render_observation,
                visual_evidence,
            );
        }
    }
    if let Some(coalesced) = coalesced {
        let (materialized, deferred_ranges) =
            coalesced.finish(!super::session_dispatch::has_gpu_resident_ranges());
        if !materialized.is_empty() || !deferred_ranges.is_empty() {
            let observation_started = render_observation
                .as_ref()
                .map(crate::render_observation::PendingRenderBatchObservation::phase_started);
            task_batch_phase_census::timed(task_batch_phase_census::Phase::Copyback, || {
                super::session_dispatch::apply_owned_validated_guest_writes(
                    real,
                    &materialized,
                    &deferred_ranges,
                );
            });
            if let (Some(observation), Some(started)) =
                (render_observation.as_mut(), observation_started)
            {
                observation.finish_copyback(started);
            }
        }
    }
    if let Some(committed_members) = committed_members {
        for member in committed_members {
            publish_committed_task_batch_member(
                real,
                member.member_index,
                member.expected_fabric,
                member.submission,
                member.committed,
                reservation,
                active,
                render_observation,
                visual_evidence,
            );
        }
    }
    assert_eq!(reservation.remaining(), 0);
    task_batch_phase_census::finish(*task_census_started, *member_count);
    let completed_guest_task_observation =
        guest_task_observation.take().map(|(observation, outcome)| {
            let batch_id = render_observation
                .as_ref()
                .expect("guest task raw-DPC queue lost its paired batch observation")
                .batch_id();
            let host_thread = if worker_span.is_some() {
                crate::RenderBatchHostThread::RdpWorker
            } else {
                crate::RenderBatchHostThread::Emulation
            };
            observation.complete(
                outcome,
                crate::emulated_now(),
                crate::GuestRspDispatchLane::Interpreted,
                crate::render_observation::rdp_execution_from_mechanism(*execution_mechanism),
                crate::GuestTaskQueueIdentity::RawDpcTaskBatch { batch_id },
                host_thread,
                *join_cause,
            )
        });
    let render_observation = render_observation
        .take()
        .map(|observation| observation.complete(crate::emulated_now()));
    RawDpcTaskBatchDispatch::Complete(
        if *full_sync_count == 0 {
            fn64_render::DpFullSyncStatus::NotReached
        } else {
            fn64_render::DpFullSyncStatus::Reached
        },
        core::mem::take(observations),
        render_observation,
        completed_guest_task_observation,
    )
}

#[allow(clippy::too_many_arguments)]
fn publish_committed_task_batch_member(
    real: &mut [u8],
    member_index: usize,
    expected_fabric: fn64_runtime::DpcSubmission,
    submission: fn64_render::ir::SubmissionIdentity,
    committed: fn64_render::GuestCommittedRawDpc,
    reservation: &mut fn64_runtime::device::ReservedDpcSubmissionBatch,
    active: &mut Option<(LiveDpcTransaction, DpcAckGuard)>,
    render_observation: &mut Option<crate::render_observation::PendingRenderBatchObservation>,
    visual_evidence: &Option<PendingRawDpcVisualBatchEvidence>,
) {
    let publication_census_started = task_batch_phase_census::started();
    let observation_started = render_observation
        .as_ref()
        .map(crate::render_observation::PendingRenderBatchObservation::phase_started);
    let (mut transaction, ack) = if let Some((transaction, ack)) = active.take() {
        assert_eq!(
            transaction
                .token
                .expect("initial active DPC transaction was unexpectedly disarmed"),
            expected_fabric.token,
            "initial active DPC identity diverged from the token bound into its render plan"
        );
        (transaction, ack)
    } else {
        let activated = with_host(|host| {
            host.device_fabric
                .activate_reserved_dpc_submission(reservation)
        })
        .unwrap_or_else(|error| panic!("activating reserved raw-DPC submission: {error}"))
        .expect("a completed RSP task cannot activate a frozen DPC reservation");
        assert_eq!(
            activated, expected_fabric,
            "activated DPC identity diverged from the token bound into its render plan"
        );
        LiveDpcTransaction::new(activated)
    };
    transaction.validate_atomic_completion(ack);
    transaction.with_ready_commit(|ready| {
        RAW_DPC_SESSION.with(|session_cell| {
            let mut session = session_cell.borrow_mut();
            let session = session
                .as_mut()
                .expect("task-batch raw-DPC session vanished");
            let capsule = session
                .seal_publication(committed, ready)
                .unwrap_or_else(|error| panic!("task-batch seal_publication: {error}"));
            RENDER_BACKEND.with(|backend_cell| {
                backend_cell
                    .borrow_mut()
                    .as_mut()
                    .expect("task-batch raw-DPC backend vanished")
                    .backend_mut("publish_raw_dpc")
                    .publish_raw_dpc(capsule)
            })
        })
    });
    record_rdp_renderer_publication_v1();
    if let Some(observation) = render_observation.as_mut() {
        observation.note_publication_cycle(crate::emulated_now());
    }
    task_batch_phase_census::finish_phase(
        task_batch_phase_census::Phase::Publication,
        publication_census_started,
    );
    if let (Some(observation), Some(started)) =
        (render_observation.as_mut(), observation_started)
    {
        observation.finish_publication(started);
    }
    if let Some(evidence) = visual_evidence.as_ref() {
        let member_evidence = &evidence.members[member_index];
        let member_ordinal =
            u32::try_from(member_index).expect("raw-DPC visual member ordinal exceeds u32");
        let target = RENDER_BACKEND.with(|cell| {
            cell.borrow_mut()
                .as_mut()
                .expect("task-batch raw-DPC backend vanished")
                .backend_mut("take_raw_dpc_visual_target_snapshot")
                .take_raw_dpc_visual_target_snapshot(submission)
        });
        let result = match target {
            Err(refusal) => Err(crate::RawDpcVisualCheckpointObservationRefusal::Target(
                refusal,
            )),
            Ok(target) => {
                let vi_registers = capture_raw_dpc_visual_vi_registers();
                let memory_bytes =
                    u32::try_from(real.len()).expect("registered RDRAM allocation fits u32");
                let post_copyback_rdram = fn64_runtime::RdramView::from_storage(real)
                    .read_logical_bytes(fn64_runtime::RdramAddr::from_offset(0), memory_bytes);
                fn64_render::raw_dpc_visual_checkpoint_evidence_v1(
                    fn64_render::RawDpcVisualCheckpointInputV1 {
                        task_batch_identity: evidence.identity,
                        member_ordinal,
                        capture_source:
                            fn64_render::RawDpcVisualCaptureSource::ExactLiveTransaction,
                        capture: &member_evidence.capture,
                        guest_read_plan: &member_evidence.guest_read_plan,
                        guest_reads: &member_evidence.guest_reads,
                        vi_registers: Some(vi_registers),
                        target_address: target.target_address(),
                        target_width: target.target_width(),
                        target_height: target.target_height(),
                        target_format: target.target_format(),
                        target_device_bytes: target.target_device_bytes(),
                        coverage: target.coverage(),
                        post_copyback_rdram: &post_copyback_rdram,
                    },
                )
                .map_err(crate::RawDpcVisualCheckpointObservationRefusal::Checkpoint)
            }
        };
        crate::visual_checkpoint_observation::record(
            crate::RawDpcVisualCheckpointObservation {
                task_batch_identity: evidence.identity,
                member_ordinal,
                result,
            },
        );
    }
}

/// One scheduled early publication group (one or more contiguous runs that
/// share the exact same modeled `WORK_V3` completion cycle `< DpcRetire`).
pub(crate) struct ScheduledEarlyRunGroup {
    pub(crate) run_index: u32,
    pub(crate) deadline: fn64_runtime::EmulatedInstant,
    pub(crate) run_range: std::ops::Range<usize>,
}

struct ReadyEarlyRunGroup {
    run_index: u32,
    deadline: fn64_runtime::EmulatedInstant,
    writes: Vec<super::session_dispatch::OwnedValidatedGuestWrite>,
    deferred_ranges: Vec<fn64_render::ir::PhysicalRange>,
}

struct CommittedMemberForPublication {
    member_index: usize,
    expected_fabric: fn64_runtime::DpcSubmission,
    submission: fn64_render::ir::SubmissionIdentity,
    committed: fn64_render::GuestCommittedRawDpc,
}

/// A multi-run batch whose worker has already been joined at an early
/// `DpcPublish` deadline. Remaining early runs and final retirement writes stay
/// buffered on the emulation thread until their scheduled deadlines arrive.
pub(crate) struct JoinedRawDpcTaskBatch {
    rdram: usize,
    reservation: fn64_runtime::device::ReservedDpcSubmissionBatch,
    active: Option<(LiveDpcTransaction, DpcAckGuard)>,
    committed_members: Vec<CommittedMemberForPublication>,
    observations: Vec<RspRdpObservationKind>,
    full_sync_count: usize,
    member_count: usize,
    task_census_started: Option<std::time::Instant>,
    pub(crate) render_observation: Option<crate::render_observation::PendingRenderBatchObservation>,
    guest_task_observation: Option<(
        crate::render_observation::PendingGuestTaskObservation,
        crate::GuestTaskOutcome,
    )>,
    execution_mechanism: Option<fn64_render::RawDpcTaskBatchExecutionMechanism>,
    worker_span: Option<crate::render_observation::RenderWorkerSpan>,
    join_cause: Option<crate::RenderBatchJoinCause>,
    visual_evidence: Option<PendingRawDpcVisualBatchEvidence>,
    census_command_words: Option<Vec<u32>>,
    remaining_early_groups: std::collections::VecDeque<ReadyEarlyRunGroup>,
    final_writes: Vec<super::session_dispatch::OwnedValidatedGuestWrite>,
    final_deferred_ranges: Vec<fn64_render::ir::PhysicalRange>,
    published_early_writes: Vec<super::session_dispatch::OwnedValidatedGuestWrite>,
}

impl JoinedRawDpcTaskBatch {
    #[cfg(feature = "recomp-rs")]
    pub(crate) fn rdram_ptr(&self) -> usize {
        self.rdram
    }

    pub(crate) fn census_command_words(&self) -> &[u32] {
        self.census_command_words.as_deref().unwrap_or(&[])
    }

    /// Flush the wire-order prefix of pending RDP writes up to and including
    /// the last write overlapping the upcoming CPU store `[physical, physical + len)`
    /// into `real` BEFORE the CPU store lands, preserving `DpcPublish` and
    /// `DpcRetire` deadlines and returning any remaining unflushed write ranges.
    ///
    /// Flushing the entire prefix (rather than only directly overlapping
    /// entries) guarantees an earlier write that overlaps a flushed later write
    /// cannot remain queued and overwrite the newer pixels at `DpcRetire`.
    #[cfg(feature = "recomp-rs")]
    pub(crate) fn flush_overlapping_for_cpu_store(
        &mut self,
        real: &mut [u8],
        physical: u32,
        len: u32,
    ) -> Vec<(u32, u32)> {
        let write_end = physical.saturating_add(len);
        let overlaps = |range: fn64_render::ir::PhysicalRange| {
            physical < range.end() && range.start().get() < write_end
        };
        let mut to_flush = Vec::new();
        if let Some(last_final_idx) = self.final_writes.iter().rposition(|w| overlaps(w.range)) {
            for group in &mut self.remaining_early_groups {
                to_flush.append(&mut group.writes);
            }
            to_flush.extend(self.final_writes.drain(..=last_final_idx));
        } else if let Some((last_group_idx, last_write_idx)) = self
            .remaining_early_groups
            .iter()
            .enumerate()
            .rev()
            .find_map(|(group_idx, group)| {
                group
                    .writes
                    .iter()
                    .rposition(|w| overlaps(w.range))
                    .map(|write_idx| (group_idx, write_idx))
            })
        {
            for group in self.remaining_early_groups.iter_mut().take(last_group_idx) {
                to_flush.append(&mut group.writes);
            }
            to_flush.extend(
                self.remaining_early_groups[last_group_idx]
                    .writes
                    .drain(..=last_write_idx),
            );
        }
        if !to_flush.is_empty() {
            let observation_started = self
                .render_observation
                .as_ref()
                .map(crate::render_observation::PendingRenderBatchObservation::phase_started);
            task_batch_phase_census::timed(task_batch_phase_census::Phase::Copyback, || {
                super::session_dispatch::apply_owned_validated_guest_writes(
                    real,
                    &to_flush,
                    &[],
                );
            });
            if let (Some(observation), Some(started)) =
                (self.render_observation.as_mut(), observation_started)
            {
                observation.finish_copyback(started);
            }
            self.published_early_writes.extend(to_flush);
        }
        let mut remaining: Vec<(u32, u32)> = Vec::new();
        let mut push_range = |start: u32, end: u32| {
            if start >= end {
                return;
            }
            if let Some(last) = remaining.last_mut() {
                if start <= last.1 && end >= last.0 {
                    last.0 = last.0.min(start);
                    last.1 = last.1.max(end);
                    return;
                }
            }
            remaining.push((start, end));
        };
        for group in &self.remaining_early_groups {
            for write in &group.writes {
                push_range(write.range.start().get(), write.range.end());
            }
        }
        for write in &self.final_writes {
            push_range(write.range.start().get(), write.range.end());
        }
        fn64_render::PlannedRawDpcSubmission::coalesce_rdram_write_ranges(&mut remaining);
        remaining
    }

    pub(crate) fn next_early_publish_deadline(&self) -> Option<fn64_runtime::EmulatedInstant> {
        self.remaining_early_groups.front().map(|group| group.deadline)
    }

    pub(crate) fn publish_next_early_group(&mut self) -> u32 {
        let group = self
            .remaining_early_groups
            .pop_front()
            .expect("publish_next_early_group called with no remaining early groups");
        let real = unsafe { renderer_rdram_slice(self.rdram as *mut u8) };
        if !group.writes.is_empty() || !group.deferred_ranges.is_empty() {
            let observation_started = self
                .render_observation
                .as_ref()
                .map(crate::render_observation::PendingRenderBatchObservation::phase_started);
            task_batch_phase_census::timed(task_batch_phase_census::Phase::Copyback, || {
                super::session_dispatch::apply_owned_validated_guest_writes(
                    real,
                    &group.writes,
                    &group.deferred_ranges,
                );
            });
            if let (Some(observation), Some(started)) =
                (self.render_observation.as_mut(), observation_started)
            {
                observation.finish_copyback(started);
            }
            self.published_early_writes.extend(group.writes);
        }
        group.run_index
    }

    pub(crate) fn take_process_exit_guest_task_observation(
        &mut self,
    ) -> Option<crate::GuestTaskObservation> {
        let (observation, _) = self.guest_task_observation.take()?;
        let batch_id = self
            .render_observation
            .as_ref()
            .expect("guest task raw-DPC queue lost its paired batch observation")
            .batch_id();
        Some(observation.complete(
            crate::GuestTaskOutcome::AbandonedAtProcessExit,
            crate::emulated_now(),
            crate::GuestRspDispatchLane::Interpreted,
            crate::GuestTaskRdpExecution::Unavailable,
            crate::GuestTaskQueueIdentity::RawDpcTaskBatch { batch_id },
            crate::RenderBatchHostThread::RdpWorker,
            self.join_cause,
        ))
    }

    pub(crate) fn finalize(
        mut self,
    ) -> (
        fn64_render::DpFullSyncStatus,
        Option<crate::render_observation::CompletedRenderBatchObservation>,
    ) {
        let real = unsafe { renderer_rdram_slice(self.rdram as *mut u8) };
        // Detect any intervening RDRAM mutation (PI/SI/SP DMA or CPU store)
        // overlapping an already-published early run BEFORE applying remaining
        // runs so stale resident targets in the backend are invalidated right
        // after `publish_raw_dpc`.
        let mut stale_early_ranges = Vec::new();
        if !self.published_early_writes.is_empty() {
            let view = fn64_runtime::RdramView::from_storage(real);
            for write in &self.published_early_writes {
                if !rdram_range_matches_logical_bytes(
                    &view,
                    write.range.start().get(),
                    write.bytes.as_ref(),
                ) {
                    stale_early_ranges.push(write.range);
                }
            }
        }
        // On a `LaterGraphics` pull-in, coalesce any still-pending early groups
        // and final retirement writes in wire order into one copyback pass.
        if self.remaining_early_groups.is_empty() {
            if !self.final_writes.is_empty() || !self.final_deferred_ranges.is_empty() {
                let observation_started = self
                    .render_observation
                    .as_ref()
                    .map(crate::render_observation::PendingRenderBatchObservation::phase_started);
                task_batch_phase_census::timed(task_batch_phase_census::Phase::Copyback, || {
                    super::session_dispatch::apply_owned_validated_guest_writes(
                        real,
                        &self.final_writes,
                        &self.final_deferred_ranges,
                    );
                });
                if let (Some(observation), Some(started)) =
                    (self.render_observation.as_mut(), observation_started)
                {
                    observation.finish_copyback(started);
                }
            }
        } else {
            let mut coalesced = BatchGuestWriteCoalescer::new();
            while let Some(group) = self.remaining_early_groups.pop_front() {
                coalesced.push_group(group.writes, group.deferred_ranges);
            }
            coalesced.push_group(
                core::mem::take(&mut self.final_writes),
                core::mem::take(&mut self.final_deferred_ranges),
            );
            let (materialized, deferred_ranges) =
                coalesced.finish(!super::session_dispatch::has_gpu_resident_ranges());
            if !materialized.is_empty() || !deferred_ranges.is_empty() {
                let observation_started = self
                    .render_observation
                    .as_ref()
                    .map(crate::render_observation::PendingRenderBatchObservation::phase_started);
                task_batch_phase_census::timed(task_batch_phase_census::Phase::Copyback, || {
                    super::session_dispatch::apply_owned_validated_guest_writes(
                        real,
                        &materialized,
                        &deferred_ranges,
                    );
                });
                if let (Some(observation), Some(started)) =
                    (self.render_observation.as_mut(), observation_started)
                {
                    observation.finish_copyback(started);
                }
            }
        }
        for member in self.committed_members {
            publish_committed_task_batch_member(
                real,
                member.member_index,
                member.expected_fabric,
                member.submission,
                member.committed,
                &mut self.reservation,
                &mut self.active,
                &mut self.render_observation,
                &self.visual_evidence,
            );
        }
        if !stale_early_ranges.is_empty() {
            RENDER_BACKEND.with(|backend_cell| {
                if let Some(backend) = backend_cell.borrow_mut().as_mut() {
                    let raw = backend.backend_mut("invalidate_gpu_resident_rdram_range");
                    for &range in &stale_early_ranges {
                        let _ = raw.invalidate_gpu_resident_rdram_range(range);
                    }
                }
            });
            for range in stale_early_ranges {
                super::session_dispatch::remove_gpu_resident_overlapping_pub(
                    range.start().get(),
                    range.end(),
                );
            }
        }
        assert_eq!(self.reservation.remaining(), 0);
        task_batch_phase_census::finish(self.task_census_started, self.member_count);
        let completed_guest_task_observation =
            self.guest_task_observation
                .take()
                .map(|(observation, outcome)| {
                    let batch_id = self
                        .render_observation
                        .as_ref()
                        .expect("guest task raw-DPC queue lost its paired batch observation")
                        .batch_id();
                    let host_thread = if self.worker_span.is_some() {
                        crate::RenderBatchHostThread::RdpWorker
                    } else {
                        crate::RenderBatchHostThread::Emulation
                    };
                    observation.complete(
                        outcome,
                        crate::emulated_now(),
                        crate::GuestRspDispatchLane::Interpreted,
                        crate::render_observation::rdp_execution_from_mechanism(
                            self.execution_mechanism,
                        ),
                        crate::GuestTaskQueueIdentity::RawDpcTaskBatch { batch_id },
                        host_thread,
                        self.join_cause,
                    )
                });
        let render_observation = self
            .render_observation
            .take()
            .map(|observation| observation.complete(crate::emulated_now()));
        record_rsp_rdp_observations(self.observations);
        if let Some(observation) = completed_guest_task_observation {
            crate::render_observation::record_completed_guest_task(observation);
        }
        let full_sync = if self.full_sync_count == 0 {
            fn64_render::DpFullSyncStatus::NotReached
        } else {
            fn64_render::DpFullSyncStatus::Reached
        };
        (full_sync, render_observation)
    }
}

/// Join and validate every member of a multi-run batch, partitioning validated
/// writes into their scheduled early publication groups and the final
/// retirement group without yet copying any byte to RDRAM.
///
/// When `real_len_override` is `Some(len)`, the caller already holds a mutable
/// borrow of guest RDRAM (for example, pre-CPU-store coherence flushing), so
/// this path avoids creating an aliasing slice and materializes every staged
/// write (`materialize_all = true`).
pub(crate) fn prepare_joined_raw_dpc_task_batch(
    mut pending: PendingRawDpcTaskBatch,
    prepared: ThreadedRawDpcBatchExecution,
    early_groups: Vec<ScheduledEarlyRunGroup>,
    real_len_override: Option<usize>,
) -> JoinedRawDpcTaskBatch {
    let (real_len, materialize_all) = match real_len_override {
        Some(len) => (len, true),
        None => (fn64_runtime::rdram::DEFAULT_RDRAM_SIZE, false),
    };
    if let Some(observation) = pending.render_observation.as_mut() {
        observation.set_worker_span(prepared.worker_span);
        observation.set_execution_mechanism(prepared.mechanism);
    }
    pending.worker_span = prepared.worker_span;
    pending.execution_mechanism = prepared.mechanism;
    let prepared = prepared
        .result
        .unwrap_or_else(|error| panic!("execute_raw_dpc_task_batch: {error}"));
    let runs = match pending.run_schedule.take() {
        Some(schedule) => Some(schedule.into_runs()),
        None => {
            assert!(
                early_groups.is_empty(),
                "early publication groups require a planned BatchRunSchedule"
            );
            None
        }
    };
    assert_eq!(prepared.len(), pending.reservation.submissions().len());

    // Mark which members contribute to at least one early run (or all members
    // under CPU-store coherence) so deferred GPU surfaces materialize host
    // bytes for RDRAM copy.
    let early_run_end = early_groups
        .last()
        .map_or(0, |group| group.run_range.end);
    let mut member_has_early_run = vec![materialize_all; pending.member_count];
    if let Some(runs) = runs.as_ref() {
        for run in &runs[..early_run_end] {
            for &(member_index, _) in &run.writes {
                member_has_early_run[member_index] = true;
            }
        }
    }

    let mut committed_members = Vec::with_capacity(prepared.len());
    let mut member_staged: Vec<
        std::collections::VecDeque<(
            fn64_render::ir::ResourceAccess,
            super::session_dispatch::StagedMemberGuestWrite,
        )>,
    > = Vec::with_capacity(prepared.len());

    for (member_index, member) in prepared.into_iter().enumerate() {
        let expected_fabric = pending.reservation.submissions()[member_index];
        let submission = member.submission();
        let observation_started = pending
            .render_observation
            .as_ref()
            .map(crate::render_observation::PendingRenderBatchObservation::phase_started);
        let staged_writes =
            task_batch_phase_census::timed(task_batch_phase_census::Phase::StagedWrites, || {
                RENDER_BACKEND.with(|cell| {
                    cell.borrow_mut()
                        .as_mut()
                        .expect("task-batch raw-DPC backend vanished")
                        .backend_mut("staged_guest_render_target_writes")
                        .staged_guest_render_target_writes(submission)
                })
            });
        if let (Some(observation), Some(started)) =
            (pending.render_observation.as_mut(), observation_started)
        {
            observation.finish_staged_writes(started);
        }
        let copy_writes = (!staged_writes.is_empty()).then(|| staged_writes.clone());
        let observation_started = pending
            .render_observation
            .as_ref()
            .map(crate::render_observation::PendingRenderBatchObservation::phase_started);
        let committed =
            crate::session_phase_census::timed(crate::session_phase_census::Phase::Commit, || {
                RAW_DPC_SESSION.with(|cell| {
                    let mut session = cell.borrow_mut();
                    let session = session
                        .as_mut()
                        .expect("task-batch raw-DPC session vanished");
                    if staged_writes.is_empty() {
                        session.commit_zero_guest_writes(member)
                    } else {
                        session.commit_guest_render_target_writes(member, staged_writes)
                    }
                    .unwrap_or_else(|error| panic!("task-batch guest commit: {error}"))
                })
            });
        if let (Some(observation), Some(started)) =
            (pending.render_observation.as_mut(), observation_started)
        {
            observation.finish_commit(started);
        }
        let queue = if let Some(copy_writes) = copy_writes {
            let validated = super::session_dispatch::extract_and_validate_member_guest_writes(
                real_len,
                submission,
                &copy_writes,
                member_has_early_run[member_index],
            );
            copy_writes
                .into_iter()
                .zip(validated)
                .map(|(write, staged)| (write.access(), staged))
                .collect()
        } else {
            std::collections::VecDeque::new()
        };
        member_staged.push(queue);
        committed_members.push(CommittedMemberForPublication {
            member_index,
            expected_fabric,
            submission,
            committed,
        });
    }

    let mut remaining_early_groups = std::collections::VecDeque::with_capacity(early_groups.len());
    let mut final_writes = Vec::new();
    let mut final_deferred_ranges = Vec::new();
    if let Some(runs) = runs {
        let mut take_run_writes =
            |run: &fn64_render::ScheduledTargetRun,
             writes_out: &mut Vec<super::session_dispatch::OwnedValidatedGuestWrite>,
             deferred_out: &mut Vec<fn64_render::ir::PhysicalRange>| {
                for &(member_index, expected_access) in &run.writes {
                    let (actual_access, staged) = member_staged[member_index]
                        .pop_front()
                        .unwrap_or_else(|| {
                            panic!(
                                "BatchRunSchedule expected a guest write for member {member_index} \
                                 ({expected_access:?}) but staged writes ended early"
                            )
                        });
                    assert_eq!(
                        actual_access, expected_access,
                        "BatchRunSchedule write access diverged from staged guest write for member \
                         {member_index}"
                    );
                    match staged {
                        super::session_dispatch::StagedMemberGuestWrite::Materialized(write) => {
                            writes_out.push(write);
                        }
                        super::session_dispatch::StagedMemberGuestWrite::Deferred(range) => {
                            deferred_out.push(range);
                        }
                    }
                }
            };

        for group in early_groups {
            let mut writes = Vec::new();
            let mut deferred_ranges = Vec::new();
            for run in &runs[group.run_range] {
                take_run_writes(run, &mut writes, &mut deferred_ranges);
            }
            remaining_early_groups.push_back(ReadyEarlyRunGroup {
                run_index: group.run_index,
                deadline: group.deadline,
                writes,
                deferred_ranges,
            });
        }
        for run in &runs[early_run_end..] {
            take_run_writes(run, &mut final_writes, &mut final_deferred_ranges);
        }
        for (member_index, remaining) in member_staged.iter().enumerate() {
            assert!(
                remaining.is_empty(),
                "member {member_index} had {} staged guest write(s) unclaimed by BatchRunSchedule",
                remaining.len()
            );
        }
    } else {
        for queue in member_staged {
            for (_, staged) in queue {
                match staged {
                    super::session_dispatch::StagedMemberGuestWrite::Materialized(write) => {
                        final_writes.push(write);
                    }
                    super::session_dispatch::StagedMemberGuestWrite::Deferred(range) => {
                        final_deferred_ranges.push(range);
                    }
                }
            }
        }
    }

    JoinedRawDpcTaskBatch {
        rdram: pending.rdram,
        reservation: pending.reservation,
        active: pending.active,
        committed_members,
        observations: pending.observations,
        full_sync_count: pending.full_sync_count,
        member_count: pending.member_count,
        task_census_started: pending.task_census_started,
        render_observation: pending.render_observation,
        guest_task_observation: pending.guest_task_observation,
        execution_mechanism: pending.execution_mechanism,
        worker_span: pending.worker_span,
        join_cause: pending.join_cause,
        visual_evidence: pending.visual_evidence,
        census_command_words: pending.census_command_words,
        remaining_early_groups,
        final_writes,
        final_deferred_ranges,
        published_early_writes: Vec::new(),
    }
}

pub(crate) fn poll_pending_raw_dpc_task_batch(
    pending: PendingRawDpcTaskBatch,
    wait: bool,
) -> Result<
    PendingRawDpcTaskBatch,
    (
        fn64_render::DpFullSyncStatus,
        Option<crate::render_observation::CompletedRenderBatchObservation>,
    ),
> {
    let Some(prepared) = poll_raw_dpc_worker(wait) else {
        return Ok(pending);
    };
    finish_prepared_raw_dpc_task_batch(pending, prepared)
}

/// Ask the registered backend for the worker's finished execution. `wait`
/// blocks until it completes; `false` returns `None` while it still runs.
pub(crate) fn poll_raw_dpc_worker(wait: bool) -> Option<ThreadedRawDpcBatchExecution> {
    let started = wait.then(task_batch_phase_census::started).flatten();
    let result = RENDER_BACKEND.with(|cell| {
        cell.borrow_mut()
            .as_mut()
            .expect("pending raw-DPC worker lost its registered backend")
            .poll_raw_dpc_task_batch(wait)
    });
    task_batch_phase_census::finish_phase(task_batch_phase_census::Phase::WorkerWait, started);
    result
}

/// Completion half of [`poll_pending_raw_dpc_task_batch`], separated so a
/// nonblocking caller can decide (and note) the join only after the worker
/// is known to have finished.
pub(crate) fn finish_prepared_raw_dpc_task_batch(
    pending: PendingRawDpcTaskBatch,
    prepared: ThreadedRawDpcBatchExecution,
) -> Result<
    PendingRawDpcTaskBatch,
    (
        fn64_render::DpFullSyncStatus,
        Option<crate::render_observation::CompletedRenderBatchObservation>,
    ),
> {
    let mut pending = pending;
    if let Some(observation) = pending.render_observation.as_mut() {
        observation.set_worker_span(prepared.worker_span);
        observation.set_execution_mechanism(prepared.mechanism);
    }
    pending.worker_span = prepared.worker_span;
    pending.execution_mechanism = prepared.mechanism;
    let prepared = prepared
        .result
        .unwrap_or_else(|error| panic!("execute_raw_dpc_task_batch: {error}"));
    match finish_raw_dpc_task_batch_via_session(prepared, pending) {
        RawDpcTaskBatchDispatch::Complete(
            full_sync,
            observations,
            render_observation,
            guest_task_observation,
        ) => {
            record_rsp_rdp_observations(observations);
            if let Some(observation) = guest_task_observation {
                crate::render_observation::record_completed_guest_task(observation);
            }
            Err((full_sync, render_observation))
        }
        RawDpcTaskBatchDispatch::Pending(_) => {
            unreachable!("a joined raw-DPC worker cannot remain pending")
        }
    }
}

/// Coalesces already-committed, digest-validated guest writes across members of
/// one atomic task batch in wire order.
///
/// Preserves exact `GPU_RESIDENT_RANGES` eviction/recording order across
/// member boundaries: any earlier deferred range fully covered by a later
/// materialized write is dropped, and when `prune_superseded` is true (no
/// pre-existing GPU-resident range requires individual-write eviction), earlier
/// materialized writes completely covered by later materialized writes in the
/// same atomic batch are pruned as dead stores.
struct BatchGuestWriteCoalescer {
    materialized: Vec<super::session_dispatch::OwnedValidatedGuestWrite>,
    deferred: Vec<fn64_render::ir::PhysicalRange>,
}

impl BatchGuestWriteCoalescer {
    fn new() -> Self {
        Self {
            materialized: Vec::new(),
            deferred: Vec::new(),
        }
    }

    fn push_staged(&mut self, staged: Vec<super::session_dispatch::StagedMemberGuestWrite>) {
        for entry in staged {
            match entry {
                super::session_dispatch::StagedMemberGuestWrite::Materialized(write) => {
                    self.evict_covered_deferred(write.range.start().get(), write.range.end());
                    self.materialized.push(write);
                }
                super::session_dispatch::StagedMemberGuestWrite::Deferred(range) => {
                    if !self.deferred.contains(&range) {
                        self.deferred.push(range);
                    }
                }
            }
        }
    }

    fn push_group(
        &mut self,
        writes: Vec<super::session_dispatch::OwnedValidatedGuestWrite>,
        deferred_ranges: Vec<fn64_render::ir::PhysicalRange>,
    ) {
        for write in writes {
            self.evict_covered_deferred(write.range.start().get(), write.range.end());
            self.materialized.push(write);
        }
        for range in deferred_ranges {
            if !self.deferred.contains(&range) {
                self.deferred.push(range);
            }
        }
    }

    fn evict_covered_deferred(&mut self, start: u32, end: u32) {
        if !self.deferred.is_empty() {
            self.deferred
                .retain(|existing| !(start <= existing.start().get() && existing.end() <= end));
        }
    }

    fn finish(
        mut self,
        prune_superseded: bool,
    ) -> (
        Vec<super::session_dispatch::OwnedValidatedGuestWrite>,
        Vec<fn64_render::ir::PhysicalRange>,
    ) {
        if prune_superseded && self.materialized.len() > 1 {
            prune_superseded_materialized_writes(&mut self.materialized);
        }
        (self.materialized, self.deferred)
    }
}

/// Remove earlier writes whose entire physical range `[start, end)` is
/// overwritten by the union of later materialized writes in the same atomic
/// batch, preserving wire order for every surviving write.
fn prune_superseded_materialized_writes(
    writes: &mut Vec<super::session_dispatch::OwnedValidatedGuestWrite>,
) {
    // Sorted, non-overlapping, non-adjacent half-open intervals `[start, end)`.
    let mut covered: Vec<(u32, u32)> = Vec::new();
    let mut keep = vec![false; writes.len()];
    for index in (0..writes.len()).rev() {
        let start = writes[index].range.start().get();
        let end = writes[index].range.end();
        if interval_fully_covered(&covered, start, end) {
            continue;
        }
        keep[index] = true;
        insert_covered_interval(&mut covered, start, end);
    }
    let mut cursor = 0usize;
    writes.retain(|_| {
        let kept = keep[cursor];
        cursor += 1;
        kept
    });
}

fn interval_fully_covered(covered: &[(u32, u32)], start: u32, end: u32) -> bool {
    // Find the first interval whose start > `start`; the only interval that
    // could cover `[start, end)` is the one immediately preceding it.
    let idx = covered.partition_point(|&(interval_start, _)| interval_start <= start);
    idx > 0 && covered[idx - 1].1 >= end
}

fn insert_covered_interval(covered: &mut Vec<(u32, u32)>, mut start: u32, mut end: u32) {
    // Merge with any existing interval that overlaps or touches `[start, end)`.
    let first = covered.partition_point(|&(_, interval_end)| interval_end < start);
    let mut last = first;
    while last < covered.len() && covered[last].0 <= end {
        start = start.min(covered[last].0);
        end = end.max(covered[last].1);
        last += 1;
    }
    if first == last {
        covered.insert(first, (start, end));
    } else {
        covered[first] = (start, end);
        if last > first + 1 {
            covered.drain(first + 1..last);
        }
    }
}

/// Zero-allocation byte comparison between logical RDRAM bytes at `start` and
/// `expected`, using aligned 32-bit word reads for the body with early exit.
fn rdram_range_matches_logical_bytes(
    view: &fn64_runtime::RdramView<'_>,
    start: u32,
    expected: &[u8],
) -> bool {
    let mut offset = start;
    let mut bytes = expected;
    while !bytes.is_empty() && (offset & 3) != 0 {
        if view.read_u8(fn64_runtime::RdramAddr::from_offset(offset)) != bytes[0] {
            return false;
        }
        offset += 1;
        bytes = &bytes[1..];
    }
    while bytes.len() >= 4 {
        let word = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if view.read_u32(fn64_runtime::RdramAddr::from_offset(offset)) != word {
            return false;
        }
        offset += 4;
        bytes = &bytes[4..];
    }
    for &byte in bytes {
        if view.read_u8(fn64_runtime::RdramAddr::from_offset(offset)) != byte {
            return false;
        }
        offset += 1;
    }
    true
}

#[cfg(test)]
mod batch_coalesce_tests {
    use super::super::session_dispatch::{OwnedValidatedGuestWrite, StagedMemberGuestWrite};
    use super::*;

    fn range(start: u32, end: u32) -> fn64_render::ir::PhysicalRange {
        fn64_render::ir::PhysicalRange::try_new(start, end).expect("valid physical range")
    }

    fn mat(start: u32, end: u32, fill: u8) -> StagedMemberGuestWrite {
        StagedMemberGuestWrite::Materialized(OwnedValidatedGuestWrite {
            range: range(start, end),
            bytes: std::sync::Arc::from(vec![fill; (end - start) as usize]),
        })
    }

    #[test]
    fn coalescer_prunes_superseded_writes_but_keeps_partial_overlaps_and_adjacent() {
        let mut coalescer = BatchGuestWriteCoalescer::new();
        coalescer.push_staged(vec![
            // Completely covered by the two contiguous row writes below.
            mat(0x1000, 0x1020, 0x11),
            // Partially overlapping with [0x2010, 0x2030) -- must survive!
            mat(0x2000, 0x2020, 0x22),
            // Adjacent to [0x3010, 0x3020) -- must survive!
            mat(0x3000, 0x3010, 0x33),
        ]);
        coalescer.push_staged(vec![
            mat(0x1000, 0x1010, 0x44),
            mat(0x1010, 0x1020, 0x55),
            mat(0x2010, 0x2030, 0x66),
            mat(0x3010, 0x3020, 0x77),
        ]);
        let (materialized, deferred) = coalescer.finish(true);
        assert!(deferred.is_empty());
        let summary: Vec<(u32, u32, u8)> = materialized
            .iter()
            .map(|w| (w.range.start().get(), w.range.end(), w.bytes[0]))
            .collect();
        assert_eq!(
            summary,
            vec![
                (0x2000, 0x2020, 0x22),
                (0x3000, 0x3010, 0x33),
                (0x1000, 0x1010, 0x44),
                (0x1010, 0x1020, 0x55),
                (0x2010, 0x2030, 0x66),
                (0x3010, 0x3020, 0x77),
            ]
        );
    }

    #[test]
    fn coalescer_preserves_wire_order_eviction_of_deferred_ranges() {
        let mut coalescer = BatchGuestWriteCoalescer::new();
        coalescer.push_staged(vec![
            StagedMemberGuestWrite::Deferred(range(0x1000, 0x1100)),
            StagedMemberGuestWrite::Deferred(range(0x2000, 0x2200)),
        ]);
        coalescer.push_staged(vec![
            // Fully covers 0x1000..0x1100 -> drops it from deferred.
            mat(0x1000, 0x1200, 0xaa),
            // Only partially covers 0x2000..0x2200 -> deferred stays.
            mat(0x2000, 0x2100, 0xbb),
            // New deferred after materialized stays.
            StagedMemberGuestWrite::Deferred(range(0x1000, 0x1100)),
        ]);
        let (materialized, deferred) = coalescer.finish(false);
        assert_eq!(materialized.len(), 2);
        assert_eq!(deferred, vec![range(0x2000, 0x2200), range(0x1000, 0x1100)]);
    }

    #[test]
    fn zero_alloc_rdram_range_matcher_handles_unaligned_and_aligned_spans() {
        let mut storage = vec![0u8; 0x100];
        let expected: Vec<u8> = (0u8..23).map(|i| i.wrapping_mul(17).wrapping_add(3)).collect();
        for start in 0u32..8 {
            storage.fill(0);
            fn64_runtime::RdramViewMut::from_storage(&mut storage).write_logical_bytes(
                fn64_runtime::RdramAddr::from_offset(start),
                &expected,
            );
            let view = fn64_runtime::RdramView::from_storage(&storage);
            assert!(rdram_range_matches_logical_bytes(&view, start, &expected));
            let mut mutated = expected.clone();
            mutated[0] ^= 1;
            assert!(!rdram_range_matches_logical_bytes(&view, start, &mutated));
            let mut mutated_mid = expected.clone();
            mutated_mid[11] ^= 0x80;
            assert!(!rdram_range_matches_logical_bytes(&view, start, &mutated_mid));
            let mut mutated_tail = expected.clone();
            *mutated_tail.last_mut().unwrap() ^= 1;
            assert!(!rdram_range_matches_logical_bytes(&view, start, &mutated_tail));
        }
    }
}

#[test]
fn steady_state_batch_requests_reuse_only_empty_storage() {
    let streams: Vec<_> = (0..16)
        .map(|index| ClosedDpStream {
            source: fn64_render::RawDpcSource::Rdram,
            segments: vec![DpStreamSegment {
                start: index * 16,
                end: index * 16 + 8,
                words: vec![0; 2],
                full_sync_sites: 0,
            }],
            workload: Default::default(),
            read_epoch_boundaries: Vec::new(),
        })
        .collect();
    let mut fabric = DeviceFabric::new(
        PiDma::new(InMemoryRom::new(Vec::new())),
        FixedPiTiming(Cycles::new(1)),
    );
    let (_, ptr) = with_batch_requests(&streams, |requests| requests.as_ptr());
    let warm = BATCH_REQUESTS.take();
    let initial = warm.capacity();
    BATCH_REQUESTS.set(warm);
    for i in 0..128 {
        let len = 1 + i % streams.len();
        let (_, reservation) = with_batch_requests(&streams[..len], |requests| {
            assert_eq!(requests.as_ptr(), ptr);
            assert_eq!(requests.len(), len);
            fabric
                .reserve_dpc_submission_batch_with_temporal_spans(requests)
                .unwrap()
        });
        let cached = BATCH_REQUESTS.take();
        assert!(cached.is_empty());
        assert_eq!((cached.as_ptr(), cached.capacity()), (ptr, initial));
        BATCH_REQUESTS.set(cached);
        for (index, submission) in reservation.submissions().iter().enumerate() {
            assert_eq!(submission.start, index as u32 * 16);
            assert_eq!(submission.end, submission.start + 8);
        }
    }
    reset_batch_requests();
    assert_eq!(BATCH_REQUESTS.take().capacity(), 0);
    BATCH_REQUESTS.set(Vec::with_capacity(MAX_CACHED_BATCH_REQUESTS + 1));
    let (_, failure) = with_batch_requests(&streams, |_| Err::<(), _>("rejected"));
    assert!(failure.is_err());
    assert_eq!(BATCH_REQUESTS.take().capacity(), 0);
}

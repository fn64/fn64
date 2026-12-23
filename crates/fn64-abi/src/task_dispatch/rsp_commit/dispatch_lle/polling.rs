use super::*;
use fn64_audio::rsp::interpreter::RspPoll;

thread_local! {
    static POLLING: RefCell<Option<Box<PollingTask>>> = const { RefCell::new(None) };
}

/// Why a running RSP phase returned to the CPU before BREAK.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RspWait {
    /// The microcode loops on an input only the CPU can change.
    Poll(RspPoll),
    /// The task ran one slice ahead of the master clock and resumes when the
    /// clock reaches `next_poll`, which is therefore a device deadline.
    Paced,
}

/// DPC work a graphics slice issued and has not handed to the renderer.
pub(crate) struct CarriedDpc {
    pub history: fn64_audio::rsp::runtime::RspDeferredDpcHistory,
    /// The master-clock instant the first carried slice began.
    pub since: u64,
}

pub(crate) struct PollingTask {
    pub owner: RspInterpreterOwner,
    /// What DMEM named when the run started, for the audio stage census.
    pub audio_task: bool,
    /// A raw graphics kick, sliced so the CPU's yield request reaches it.
    pub raw_graphics: bool,
    pub deferred_dpc: Option<CarriedDpc>,
    pub wait: RspWait,
    pub state: fn64_audio::rsp::runtime::RspMachineState,
    pub recognize_graphics_microcode: bool,
    pub initial_recognized_family: Option<Option<fn64_render::UcodeId>>,
    pub data: Option<TaskMicrocodeDataIdentity>,
    pub family: Option<fn64_render::UcodeId>,
    pub observation: Option<crate::render_observation::PendingGuestTaskObservation>,
    pub steps: u64,
    pub initial_imem: [u8; 4096],
    pub initial_generation: u64,
    pub replacements: Vec<PendingImemReplacement>,
    pub next_poll: u64,
}

pub(super) fn suspend(task: Box<PollingTask>) {
    POLLING.with(|pending| {
        let mut slot = pending.borrow_mut();
        assert!(
            slot.is_none(),
            "another RSP phase already owns the SP token"
        );
        *slot = Some(task);
    });
}

pub(crate) fn lle_poll_pending() -> bool {
    POLLING.with(|pending| pending.borrow().is_some())
}

/// The master-clock instant a paced RSP phase resumes at.
pub(crate) fn paced_rsp_deadline() -> Option<u64> {
    POLLING.with(|pending| {
        pending
            .borrow()
            .as_ref()
            .filter(|task| task.wait == RspWait::Paced)
            .map(|task| task.next_poll)
    })
}

/// Resume a paced RSP phase whose instant has arrived. Runs after every device
/// event of the same cycle, so a transfer landing now is visible to it. A
/// clock that moved past several slices at once runs them all.
pub(crate) fn advance_paced_rsp() {
    while paced_rsp_deadline().is_some_and(|at| at <= crate::sim_time()) {
        advance_lle_poll();
    }
}

/// Observe a paced phase's retained state: `(resume instant, steps, machine)`.
/// Its RDRAM, DMEM, IMEM and device registers are already committed. A phase
/// that still owes DPC work to the renderer has no complete state to observe.
pub(crate) fn with_paced_rsp<T>(
    observe: impl FnOnce(u64, u64, &fn64_audio::rsp::runtime::RspArchitecturalState) -> T,
) -> Option<T> {
    POLLING.with(|pending| {
        let pending = pending.borrow();
        let task = pending
            .as_ref()
            .filter(|task| task.wait == RspWait::Paced)
            .filter(|task| {
                task.deferred_dpc
                    .as_ref()
                    .is_none_or(|carried| carried.history.submissions().is_empty())
            })?;
        Some(observe(
            task.next_poll,
            task.steps,
            task.state.architectural_state(),
        ))
    })
}

pub(crate) fn abandon_lle_poll() {
    POLLING.with(|pending| pending.take());
}

/// Settle a suspended polling RSP phase when the guest CPU explicitly halts
/// the RSP via `SP_SET_HALT`. Its memory, registers, and any already-issued
/// DPC submissions were committed at suspension; only the in-flight
/// interpreter ownership, observation, and task lineage remain to release.
pub(crate) fn cancel_lle_poll_on_cpu_halt() {
    let Some(mut task) = POLLING.with(|pending| pending.borrow_mut().take()) else {
        return;
    };
    if let Some(carried) = task.deferred_dpc.take() {
        settle_dpc_work_of_a_halted_task(carried);
    }
    let live_dpc_status = with_host(|host| host.device_fabric.snapshot().dpc_status);
    task.state.sync_dpc_transaction_status(live_dpc_status);
    commit_rsp_interpreter_phase(task.owner, task.state.into_architectural_state());
    if let Some(observation) = task.observation.take() {
        let rdp_execution = if observation.kind() == crate::GuestTaskKind::Audio {
            crate::GuestTaskRdpExecution::NotApplicable
        } else {
            crate::GuestTaskRdpExecution::Unavailable
        };
        complete_emulation_thread_guest_task(
            Some(observation),
            crate::GuestRspDispatchLane::Interpreted,
            rdp_execution,
            crate::GuestTaskOutcome::Completed,
        );
    }
    if let RspInterpreterOwner::Task { offset, .. } = task.owner {
        retire_rsp_task_lineage_after_synchronous_result(
            RdramAddr::from_offset(offset),
            "CPU SP_SET_HALT",
        );
    }
}

/// The RDP keeps drawing the ranges a graphics task submitted before the CPU
/// halted it.
fn settle_dpc_work_of_a_halted_task(carried: CarriedDpc) {
    let CarriedDpc { mut history, since } = carried;
    let submissions = history.take_submissions();
    if submissions.is_empty() {
        return;
    }
    let rdram = with_host(|host| host.runtime_rdram);
    // SAFETY: the live session owns this allocation, as for a resumed phase.
    let settled = unsafe {
        settle_rsp_dp_submissions(
            rdram,
            None,
            submissions.len(),
            submissions,
            &history,
            &mut None,
            crate::GuestTaskOutcome::Completed,
            None,
            &mut 0,
        )
    };
    publish_settled_dpc_before_break(settled, 1, since);
}

pub(crate) fn take_poll_observation(
) -> Option<crate::render_observation::PendingGuestTaskObservation> {
    POLLING.with(|pending| pending.borrow_mut().as_mut()?.observation.take())
}

pub(crate) fn advance_lle_poll() {
    let Some(mut task) = POLLING.with(|pending| {
        let mut pending = pending.borrow_mut();
        let task = pending.as_ref()?;
        // Returning to the CPU lets it set SIG0 or patch the buffer that
        // the next read DMA will fetch. Only the microcode can acknowledge
        // that signal or execute BREAK. The SP token stays busy throughout.
        let changed = crate::pi::live_sp_status() != task.state.architectural_state().sp_status();
        // A signal edge wakes a status poll immediately. Even without a
        // change, retry at the next slice so a stuck guest still reaches
        // the cumulative instruction limit.
        if !(task.wait == RspWait::Poll(RspPoll::Signal) && changed) && crate::sim_time() < task.next_poll {
            return None;
        }
        pending.take()
    }) else {
        return;
    };
    let addr = match task.owner {
        RspInterpreterOwner::Task { offset, .. } => Some(RdramAddr::from_offset(offset)),
        RspInterpreterOwner::RawKick { .. } => None,
    };
    let rdram = with_host(|host| host.runtime_rdram);
    // The live session owns the allocation. A retained phase owns no slice
    // or pointer across a guest scheduling boundary.
    let result = unsafe {
        run_segment(
            rdram,
            addr,
            task.recognize_graphics_microcode,
            None,
            task.data,
            task.family,
            task.observation.take(),
            Segment::Resume(task),
        )
    };
    let Some(mut result) = result else { return };
    let plan = if result.pending_raw_dpc_task_batch.is_some() {
        fn64_runtime::RcpTaskCompletionPlan::SpOnly
    } else {
        rcp_completion_plan(result.dp_full_sync, "resumed RSP")
    };
    crate::pi::publish_live_sp_signals(result.rsp_cycles, &result.signal_writes)
        .unwrap_or_else(|error| panic!("resumed RSP signals: {error}"));
    crate::pi::finish_live_rcp_task(plan, result.rsp_cycles)
        .unwrap_or_else(|error| panic!("resumed RSP completion: {error}"));
    if let Some(batch) = result.pending_raw_dpc_task_batch.take() {
        schedule_raw_dpc_task_batch(batch, result.rsp_cycles);
    }
    if let Some(addr) = addr {
        retire_rsp_task_lineage_after_synchronous_result(addr, "resumed RSP");
    }
}

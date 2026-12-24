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

pub(crate) struct PollingTask {
    pub owner: RspInterpreterOwner,
    /// What DMEM named when the run started, for the audio stage census.
    pub audio_task: bool,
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

fn64_runtime::state_enum!(RspWait { 0 => Poll { 0 poll }, 1 => Paced });

#[cfg(feature = "recomp-rs")]
mod save_state;
#[cfg(feature = "recomp-rs")]
pub(crate) use save_state::{load_lle_poll, save_lle_poll, SavedPollingTask};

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
fn paced_rsp_deadline() -> Option<u64> {
    POLLING.with(|pending| {
        pending
            .borrow()
            .as_ref()
            .filter(|task| task.wait == RspWait::Paced)
            .map(|task| task.next_poll)
    })
}

/// When the RSP next continues by itself. On the issue clock every wait has a
/// deadline: a paced slice, a poll's retry and a graphics task's next chunk.
/// The block clock retries the last two at each host boundary instead.
pub(crate) fn rsp_wait_deadline() -> Option<u64> {
    if !crate::pi::issue_clock() {
        return paced_rsp_deadline();
    }
    let poll = POLLING.with(|pending| pending.borrow().as_ref().map(|task| task.next_poll));
    poll.into_iter().chain(next_hle_chunk_at()).min()
}

/// Run what [`rsp_wait_deadline`] names once its instant has arrived. Runs
/// after every device event of the same cycle, so a transfer landing now is
/// visible to it. On the block clock, a clock that moved past several slices at
/// once runs them all; the issue clock stops at each.
pub(crate) fn advance_due_rsp_waits() {
    if crate::pi::issue_clock() {
        advance_lle_poll();
        if next_hle_chunk_at().is_some_and(|at| at <= crate::sim_time()) {
            step_hle_render_chunk();
        }
        return;
    }
    while paced_rsp_deadline().is_some_and(|at| at <= crate::sim_time()) {
        advance_lle_poll();
    }
}

/// Observe a paced phase's retained state: `(resume instant, steps, machine)`.
/// Its RDRAM, DMEM, IMEM and device registers are already committed.
pub(crate) fn with_paced_rsp<T>(
    observe: impl FnOnce(u64, u64, &fn64_audio::rsp::runtime::RspArchitecturalState) -> T,
) -> Option<T> {
    POLLING.with(|pending| {
        let pending = pending.borrow();
        let task = pending
            .as_ref()
            .filter(|task| task.wait == RspWait::Paced)?;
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

pub(crate) fn take_poll_observation(
) -> Option<crate::render_observation::PendingGuestTaskObservation> {
    POLLING.with(|pending| pending.borrow_mut().as_mut()?.observation.take())
}

fn take_poll_if(ready: impl FnOnce(&PollingTask) -> bool) -> Option<Box<PollingTask>> {
    POLLING.with(|pending| {
        let mut pending = pending.borrow_mut();
        let task = pending.as_ref()?;
        ready(task).then(|| pending.take()).flatten()
    })
}

/// Whether `SP_STATUS` changed since the poll stopped. A read-DMA loop may test
/// a status bit too, so on the issue clock every kind of poll looks at it.
fn sees_new_status(task: &PollingTask) -> bool {
    let looks = match task.wait {
        RspWait::Poll(RspPoll::Signal) => true,
        RspWait::Poll(_) => crate::pi::issue_clock(),
        RspWait::Paced => false,
    };
    looks && crate::pi::live_sp_status() != task.state.architectural_state().sp_status()
}

pub(crate) fn advance_lle_poll() {
    // Returning to the CPU lets it set SIG0 or patch the buffer that
    // the next read DMA will fetch. Only the microcode can acknowledge
    // that signal or execute BREAK. The SP token stays busy throughout.
    // A signal edge wakes a status poll immediately. Even without a
    // change, retry at the next slice so a stuck guest still reaches
    // the cumulative instruction limit.
    if let Some(task) =
        take_poll_if(|task| sees_new_status(task) || crate::sim_time() >= task.next_poll)
    {
        resume(task);
    }
}

/// The CPU wrote an SP register: on the issue clock a polling RSP phase sees the
/// new `SP_STATUS` in the cycle of that write. Runs inside the store, like a raw
/// kick, so a clear that follows cannot hide the edge. A device event that
/// changes the status wakes the poll in its own cycle, after the device pass.
pub(crate) fn wake_rsp_poll_on_cpu_write() {
    if !crate::pi::issue_clock() {
        return;
    }
    if let Some(task) = take_poll_if(sees_new_status) {
        resume(task);
    }
}

fn resume(mut task: Box<PollingTask>) {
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

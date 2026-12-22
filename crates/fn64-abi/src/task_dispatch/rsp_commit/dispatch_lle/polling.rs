use super::*;
use fn64_audio::rsp::interpreter::RspPoll;

thread_local! {
    static POLLING: RefCell<Option<Box<PollingTask>>> = const { RefCell::new(None) };
}

pub(super) struct PollingTask {
    pub owner: RspInterpreterOwner,
    /// What DMEM named when the run started, for the audio stage census.
    pub audio_task: bool,
    pub input: RspPoll,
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
        if !(task.input == RspPoll::Signal && changed) && crate::sim_time() < task.next_poll {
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
    crate::pi::finish_live_rcp_task(plan, result.rsp_cycles)
        .unwrap_or_else(|error| panic!("resumed RSP completion: {error}"));
    if let Some(batch) = result.pending_raw_dpc_task_batch.take() {
        schedule_raw_dpc_task_batch(batch, result.rsp_cycles);
    }
    if let Some(addr) = addr {
        retire_rsp_task_lineage_after_synchronous_result(addr, "resumed RSP");
    }
}

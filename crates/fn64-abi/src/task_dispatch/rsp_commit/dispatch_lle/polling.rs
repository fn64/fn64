use super::*;
use fn64_audio::rsp::{
    interpreter::{RspCountedWait, RspPoll},
    rsp_cycles_to_master,
};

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
    /// The microcode counts passes until the CPU signals or the count runs out.
    /// It stands still here: a paced slice would run ahead of the clock
    /// and miss a signal that the CPU takes back before the next one.
    Counted(CountedWait),
}

/// Where a counted wait stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CountedWait {
    pub wait: RspCountedWait,
    /// The master-clock instant at which the machine is in its retained state.
    pub at: u64,
}
fn64_runtime::state_struct!(CountedWait { wait, at });

impl CountedWait {
    fn after(self, passes: u64) -> Self {
        let took = rsp_cycles_to_master(passes * self.wait.pass_cycles);
        Self {
            wait: self.wait.after(passes),
            at: self.at.saturating_add(if passes == 0 { 0 } else { took }),
        }
    }

    /// When the count runs out if nothing ends the wait before.
    pub fn ends_at(self) -> u64 {
        self.after(self.wait.passes).at
    }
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

fn64_runtime::state_enum!(RspWait { 0 => Poll { 0 poll }, 1 => Paced, 2 => Counted { 0 wait } });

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

/// Side-effect-free label describing any suspended LLE polling wait, or `None`.
pub(crate) fn lle_poll_wait_kind_name() -> Option<&'static str> {
    POLLING.with(|pending| {
        pending.borrow().as_ref().map(|task| match task.wait {
            RspWait::Poll(_) => "poll",
            RspWait::Paced => "paced",
            RspWait::Counted(_) => "counted",
        })
    })
}

/// Side-effect-free check whether any paced/counted RSP wait is due at or
/// before `now`.
pub(crate) fn has_due_rsp_wait_at_or_before(now: u64) -> bool {
    paced_rsp_deadline().is_some_and(|deadline| deadline <= now)
}

/// The master clock, as the fabric sees it inside a guest store too.
pub(super) fn now() -> u64 {
    if crate::pi::issue_clock() {
        with_host(|host| host.device_fabric.now().get())
    } else {
        crate::sim_time()
    }
}

/// Run a counted wait up to `now` under the status it has seen so far. The pass
/// that is under way then is finished with it.
fn catch_up(task: &mut PollingTask, now: u64) {
    let RspWait::Counted(counted) = &mut task.wait else {
        return;
    };
    let rsp_cycles = now.saturating_sub(counted.at).saturating_mul(2).div_ceil(3);
    let passes = counted.wait.passes_begun_in(rsp_cycles);
    task.state.skip_passes(&counted.wait, passes);
    task.steps += passes * counted.wait.pass_steps;
    *counted = counted.after(passes);
}

/// The master-clock instant a paced RSP phase resumes at, or a counted wait ends.
fn paced_rsp_deadline() -> Option<u64> {
    POLLING.with(|pending| {
        pending
            .borrow()
            .as_ref()
            .filter(|task| !matches!(task.wait, RspWait::Poll(_)))
            .map(|task| task.next_poll)
    })
}

/// When the RSP next continues by itself. On the issue clock every wait has a
/// deadline: a paced slice, a counted wait, a poll's retry and a graphics task's
/// next chunk. The block clock retries the last two at each host boundary instead.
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
pub(crate) fn try_advance_due_rsp_waits() -> Result<(), crate::GuestCrashReport> {
    if crate::pi::issue_clock() {
        try_advance_lle_poll()?;
        if next_hle_chunk_at().is_some_and(|at| at <= crate::sim_time()) {
            step_hle_render_chunk();
        }
        return Ok(());
    }
    while paced_rsp_deadline().is_some_and(|at| at <= crate::sim_time()) {
        try_advance_lle_poll()?;
    }
    Ok(())
}

/// Which suspended wait holds the retained RSP interpreter phase, for
/// [`crate::simulation_state_digest`]. Variant order preserves the v9 wire tags
/// (`0 = Paced`, `1 = Counted(at)`, `2 = Poll(kind)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SuspendedRspWait {
    Paced,
    Counted(u64),
    Poll(RspPoll),
}

/// Observe the retained state of a suspended RSP phase (paced slice, counted
/// wait, or polling wait): `(resume instant, wait kind, steps, machine)`. Its
/// RDRAM, DMEM, IMEM, DPC submissions, and device registers are already
/// committed.
pub(crate) fn with_suspended_rsp<T>(
    observe: impl FnOnce(
        u64,
        SuspendedRspWait,
        u64,
        &fn64_audio::rsp::runtime::RspArchitecturalState,
    ) -> T,
) -> Option<T> {
    POLLING.with(|pending| {
        let pending = pending.borrow();
        let task = pending.as_ref()?;
        let wait = match task.wait {
            RspWait::Paced => SuspendedRspWait::Paced,
            RspWait::Counted(wait) => SuspendedRspWait::Counted(wait.at),
            RspWait::Poll(poll) => SuspendedRspWait::Poll(poll),
        };
        Some(observe(
            task.next_poll,
            wait,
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
    catch_up(&mut task, now());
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

fn take_poll_if(ready: impl FnOnce(&mut PollingTask) -> bool) -> Option<Box<PollingTask>> {
    POLLING.with(|pending| {
        let mut pending = pending.borrow_mut();
        let task = pending.as_mut()?;
        ready(task).then(|| pending.take()).flatten()
    })
}

/// Whether the RSP goes on now that it may see a new status. A counted wait that
/// was found ahead of the clock goes on when the clock gets there, so that the
/// signals it set on its way are out by then.
fn wakes(task: &mut PollingTask) -> bool {
    if !sees_new_status(task) {
        return false;
    }
    match task.wait {
        RspWait::Counted(wait) if now() < wait.at => {
            task.next_poll = wait.at;
            false
        }
        _ => true,
    }
}

/// Whether `SP_STATUS` changed since the poll stopped. A read-DMA loop may test
/// a status bit too, so on the issue clock every kind of poll looks at it.
fn sees_new_status(task: &PollingTask) -> bool {
    let looks = match task.wait {
        RspWait::Poll(RspPoll::Signal) => true,
        RspWait::Poll(_) => crate::pi::issue_clock(),
        RspWait::Paced => false,
        RspWait::Counted(_) => true,
    };
    looks && crate::pi::live_sp_status() != task.state.architectural_state().sp_status()
}

#[cfg(test)]
pub(crate) fn advance_lle_poll() {
    crate::guest_crash::panic_on_crash(try_advance_lle_poll());
}

#[cfg(test)]
pub(crate) fn set_lle_poll_steps(steps: u64) {
    POLLING.with(|pending| {
        if let Some(task) = pending.borrow_mut().as_mut() {
            task.steps = steps;
        }
    });
}

pub(crate) fn try_advance_lle_poll() -> Result<(), crate::GuestCrashReport> {
    // Returning to the CPU lets it set SIG0 or patch the buffer that
    // the next read DMA will fetch. Only the microcode can acknowledge
    // that signal or execute BREAK. The SP token stays busy throughout.
    // A signal edge wakes a status poll immediately. Even without a
    // change, retry at the next slice so a stuck guest still reaches
    // the cumulative instruction limit.
    if let Some(task) =
        take_poll_if(|task| wakes(task) || crate::sim_time() >= task.next_poll)
    {
        resume(task)?;
    }
    Ok(())
}

/// The CPU wrote an SP register: on the issue clock a polling RSP phase sees the
/// new `SP_STATUS` in the cycle of that write, and a counted wait does on both. Runs inside the store, like a raw
/// kick, so a clear that follows cannot hide the edge. A device event that
/// changes the status wakes the poll in its own cycle, after the device pass.
pub(crate) fn wake_rsp_poll_on_cpu_write() {
    let sees = |task: &mut PollingTask| {
        let counted = matches!(task.wait, RspWait::Counted(_));
        (counted || crate::pi::issue_clock()) && wakes(task)
    };
    if let Some(task) = take_poll_if(sees) {
        if let Err(report) = resume(task) {
            let _ = crate::guest_crash::park_or_return_fault(report);
        }
    }
}

fn resume(mut task: Box<PollingTask>) -> Result<(), crate::GuestCrashReport> {
    catch_up(&mut task, now());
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
    }?;
    let Some(mut result) = result else {
        return Ok(());
    };
    let plan = if addr.is_none() {
        result.raw_completion_plan("resumed raw RSP")
    } else {
        result.completion_plan("resumed RSP")
    };
    if let Err(error) = crate::pi::publish_live_sp_signals(result.rsp_cycles, &result.signal_writes)
    {
        return Err(crate::guest_crash::raise_or_return_fault(
            "resumed_rsp",
            format!("resumed RSP signals: {error}"),
        ));
    }
    if let Err(error) = crate::pi::finish_live_rcp_task(plan, result.rsp_cycles) {
        return Err(crate::guest_crash::raise_or_return_fault(
            "resumed_rsp",
            format!("resumed RSP completion: {error}"),
        ));
    }
    if let Some(batch) = result.pending_raw_dpc_task_batch.take() {
        schedule_raw_dpc_task_batch(batch, result.rsp_cycles);
    }
    if let Some(addr) = addr {
        retire_rsp_task_lineage_after_synchronous_result(addr, "resumed RSP");
    }
    Ok(())
}

//! The executor's part of a save state.
//!
//! Only a guest-kernel session qualifies: the cartridge's own libultra keeps
//! every thread, queue and timer in RDRAM, and the executor is left with one
//! host thread and the CPU clocks. A host-kernel or linked-C session keeps
//! guest threads on native coroutine stacks, which no file can hold.

use super::*;
use crate::device::SaveBlocker;
use crate::peripherals::PeripheralsState;
use crate::{state_owner, state_struct, EmulatedInstant};

state_owner! {
    struct ExecutorClocks for [] Executor {
        saved {
            continuing: Option<ThreadId>,
            continuing_interrupts_masked: bool,
            last_resumed_thread: Option<ThreadId>,
            sim_time: EmulatedInstant,
            os_time_bias: u64,
            cp0_count: u32,
            cp0_count_phase: u8,
            cp0_compare: u32,
            cp0_timer_pending: bool,
        }
        // Everything `save_blocker` proves empty or fixed for the session,
        // the host's registrations, and diagnostic counters.
        kept {
            kernel_authority,
            rdram_base,
            queue_mirror_publisher,
            rdram_len,
            threads,
            run_queue,
            queues,
            stopped_waits,
            orphaned_waits,
            timers,
            event_table,
            running,
            pending_resume,
            pending_time_target,
            pending_cp0_write,
            cp0_compare_write_at,
            cp0_count_write_at,
            resume_epoch,
            yield_census,
            census_checkpoint_yielder,
            host_kernel_work,
            guest_crash,
            retrace_ticks_fired,
            trace,
            peripherals,
        }
    }
}

#[derive(Clone)]
pub struct ExecutorState {
    clocks: ExecutorClocks,
    thread: ThreadId,
    rcp_interrupt_mask: SavedRcpInterruptMask,
    peripherals: PeripheralsState,
}
state_struct!(ExecutorState { clocks, thread, rcp_interrupt_mask, peripherals });

impl ExecutorState {
    pub fn sim_time(&self) -> u64 {
        self.clocks.sim_time.get()
    }

    /// Whether the clocks hold values the CPU can. `Count` advances every
    /// second cycle, so its phase is zero or one.
    pub fn is_possible(&self) -> bool {
        self.clocks.cp0_count_phase <= 1
    }

    /// Raw bank image of the Controller Pak that was mounted in `port`.
    pub fn controller_pak_image(&self, port: usize) -> Option<&[u8]> {
        self.peripherals.controller_pak_image(port)
    }
}

/// Pure, side-effect-free snapshot of executor eligibility and Q-CLOCK / Q-CPU
/// terms for the R3 save-moment census.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExecutorQuietSnapshot {
    pub sim_time: u64,
    pub resume_epoch: u64,
    pub guest_kernel: bool,
    pub guest_running: bool,
    pub sole_started_runnable_thread: bool,
    pub no_host_owned_objects: bool,
    pub peripherals_blocker: Option<&'static str>,
    pub running: bool,
    pub pending_time_target: bool,
    pub pending_cp0_write: bool,
    pub cp0_compare_write_at: bool,
    pub cp0_count_write_at: bool,
    pub host_kernel_work: bool,
    pub pending_resume: bool,
    pub next_timer_due_at_or_before_now: bool,
}

impl Executor {
    /// F26 carries only a reference to the sole guest-kernel thread.
    pub fn sole_save_thread(&self) -> Option<ThreadId> {
        (self.threads.len() == 1).then(|| self.sole_thread().id)
    }

    /// Side-effect-free inspection of executor state for the R3 quiet predicate.
    pub fn quiet_snapshot(&self) -> ExecutorQuietSnapshot {
        let guest_kernel = matches!(
            self.kernel_authority_evidence_snapshot(),
            KernelAuthorityEvidenceSnapshot::GuestKernel
        );
        let guest_running = self.guest_crash == GuestCrashState::Running;
        let sole_started_runnable_thread = self.threads.len() == 1
            && self
                .threads
                .values()
                .all(|thread| thread.state() == ThreadState::Runnable && thread.has_started());
        let no_host_owned_objects = self.queues.is_empty()
            && self.stopped_waits.is_empty()
            && self.orphaned_waits.is_empty()
            && self.event_table.is_empty()
            && self.timers.next_deadline().is_none();
        let next_timer_due_at_or_before_now = self
            .timers
            .next_deadline()
            .is_some_and(|deadline| deadline <= self.sim_time);
        ExecutorQuietSnapshot {
            sim_time: self.sim_time.get(),
            resume_epoch: self.resume_epoch,
            guest_kernel,
            guest_running,
            sole_started_runnable_thread,
            no_host_owned_objects,
            peripherals_blocker: self.peripherals.save_blocker(),
            running: self.running.is_some(),
            pending_time_target: self.pending_time_target.is_some(),
            pending_cp0_write: self.pending_cp0_write.is_some(),
            cp0_compare_write_at: self.cp0_compare_write_at.is_some(),
            cp0_count_write_at: self.cp0_count_write_at.is_some(),
            host_kernel_work: self.host_kernel_work.is_some(),
            pending_resume: !self.pending_resume.is_empty(),
            next_timer_due_at_or_before_now,
        }
    }

    pub fn save_blocker(&self) -> Option<SaveBlocker> {
        if !matches!(
            self.kernel_authority_evidence_snapshot(),
            KernelAuthorityEvidenceSnapshot::GuestKernel
        ) {
            return Some(SaveBlocker::Unsupported("the host runs this game's kernel"));
        }
        if self.guest_crash != GuestCrashState::Running {
            return Some(SaveBlocker::Unsupported("the game has crashed"));
        }
        if self.threads.len() != 1
            || !self.queues.is_empty()
            || !self.stopped_waits.is_empty()
            || !self.orphaned_waits.is_empty()
            || !self.event_table.is_empty()
            || self.timers.next_deadline().is_some()
        {
            return Some(SaveBlocker::Unsupported("the host owns guest threads or queues"));
        }
        if let Some(reason) = self.peripherals.save_blocker() {
            return Some(SaveBlocker::Unsupported(reason));
        }
        let parked = self
            .threads
            .values()
            .all(|thread| thread.state() == ThreadState::Runnable && thread.has_started());
        (!parked
            || self.running.is_some()
            || self.pending_time_target.is_some()
            || self.pending_cp0_write.is_some()
            || self.cp0_compare_write_at.is_some()
            || self.cp0_count_write_at.is_some()
            || self.host_kernel_work.is_some()
            || !self.pending_resume.is_empty())
        .then_some(SaveBlocker::Busy("the CPU thread is not parked"))
    }

    pub fn save_state(&self) -> ExecutorState {
        assert_eq!(self.save_blocker(), None);
        let thread = self.sole_thread();
        ExecutorState {
            clocks: ExecutorClocks::capture(self),
            thread: thread.id,
            rcp_interrupt_mask: thread.saved_rcp_interrupt_mask(),
            peripherals: self.peripherals.save_state(),
        }
    }

    pub fn accepts_state(&self, state: &ExecutorState) -> bool {
        self.sole_thread().id == state.thread
    }

    /// See `Peripherals::accessory_mismatch`.
    pub fn accessory_mismatch(&self, state: &ExecutorState) -> Option<&'static str> {
        self.peripherals.accessory_mismatch(&state.peripherals)
    }

    pub fn load_state(&mut self, state: ExecutorState) {
        assert_eq!(self.save_blocker(), None);
        assert!(self.accepts_state(&state));
        assert_eq!(self.accessory_mismatch(&state), None);
        let ExecutorState { clocks, thread, rcp_interrupt_mask, peripherals } = state;
        clocks.apply(self);
        self.threads
            .get_mut(&thread)
            .expect("the sole thread was matched above")
            .replace_saved_rcp_interrupt_mask(rcp_interrupt_mask);
        self.peripherals.load_state(peripherals);
    }

    fn sole_thread(&self) -> &GameThread {
        self.threads
            .values()
            .next()
            .expect("a savable session has exactly one host thread")
    }
}

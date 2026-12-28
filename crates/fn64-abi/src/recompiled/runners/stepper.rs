//! The exact issue clock's stepper (#1087): one word at a time, with every
//! event committed on its own cycle. Both lanes hand it every word that no span
//! may run.
//!
//! A word pays its stalls, then runs in its base cycle, then pays the bus
//! stall it caused. In the base cycle the order is fixed: due events,
//! interrupt lines, one decision, the word. An event the word causes can
//! interrupt the next word, never this one. An exception ends the step with the
//! cycles of its entry.
use super::*;
use crate::save_state::OpenStep;
use fn64_cpu_runtime::cpi::EXCEPTION_ENTRY_STALL;
use fn64_cpu_runtime::step::{CodeAddress, PendingSlot, Stepped, SteppedWord};
use fn64_cpu_runtime::{BlockRun, DispatchRun};
use fn64_runtime::{CheckpointPreemption, Yield};

/// What runs a turn. Only a test asks for more than the clock does.
#[cfg(test)]
#[derive(Clone, Copy, PartialEq)]
pub(in crate::recompiled) enum Turns {
    OfTheClock,
    /// Every word through the stepper, in either lane.
    Steps,
    /// Block slices, for an entry stub that is no guest code.
    Slices,
}

#[cfg(test)]
thread_local! {
    static TURNS: Cell<Turns> = const { Cell::new(Turns::OfTheClock) };
}

#[cfg(test)]
pub(in crate::recompiled) fn select(turns: Turns) {
    TURNS.set(turns);
}

#[cfg(test)]
pub(super) fn selected() -> Turns {
    TURNS.get()
}

/// What the base cycle decided before its word could run.
enum Decision {
    Run,
    /// Taken as an exception.
    Vector(GuestPc),
    /// The scheduler takes over. The word starts again after it.
    GiveWay,
    /// HostKernel has served an interrupt here. Its service time covers the
    /// base cycle, so the word starts again with nothing to pay.
    Served,
}

/// A base cycle that is not paid yet, and what follows it.
struct Ran {
    /// 0 if something else took the word's place.
    instructions: u32,
    /// Cycles the word took beside its instruction and its bus stall.
    stalls: u32,
    preemption: CheckpointPreemption,
    then: Then,
}

enum Then {
    /// The slot of the branch that ran.
    Slot(PendingSlot),
    /// [`BlockExit::Checkpoint`], [`BlockExit::WideTransfer`],
    /// [`BlockExit::HostCall`] or [`BlockExit::ThreadReturn`].
    Exit(BlockExit),
    /// The word again, or the branch of its slot, with nothing to pay.
    Again,
}

/// Run the instruction at `target`, with its slot if it is a branch, and
/// return with its last cycle paid. The exit names the next instruction or the
/// host call, or says that the thread returned. The caller has reconciled guest
/// memory.
///
/// A branch and its slot are two words with their own cycles and decisions.
/// But the CPU is not left between them, so no save falls there.
pub(super) fn step(
    live: &CanonicalLiveBlockProgramV1,
    target: UnifiedCatalogTargetV1,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
) -> DispatchRun {
    load_shared_tlb(ctx);
    let is_dynamic = matches!(target, UnifiedCatalogTargetV1::Dynamic { .. });
    let is_wide = matches!(target, UnifiedCatalogTargetV1::Wide(_));
    let ExecutionKey { mut bank, pc } = target.key();
    let mut at = CodeAddress::current(ctx, pc);
    let mut slot = None;
    let mut instructions = 0;
    loop {
        let ran = match slot {
            Some(slot) if PendingSlot::annulled(&slot) => annul(live, slot, ctx, mem),
            _ => run_word(live, bank, at, slot, is_dynamic, is_wide, ctx, mem),
        };
        instructions += ran.instructions;
        match ran.then {
            // An exception in the slot returns to the last branch.
            Then::Slot(pending) => (at, slot) = (pending.branch(), Some(pending)),
            Then::Again => {
                slot = None;
                reenter(live, ctx, mem);
                continue;
            }
            // No image holds this address. Its fetch faults as the next word.
            Then::Exit(BlockExit::Checkpoint(next)) if !next.pc.is_instruction_aligned() => {
                (bank, at, slot) = (next.bank, CodeAddress::new(next.pc.sign_extended()), None);
            }
            Then::Exit(exit) => {
                let mut run = DispatchRun {
                    exit,
                    instructions,
                    blocks: 0,
                };
                leave(live, &mut run, ctx, |_| ran.time());
                return run;
            }
        }
        elapse(live, open_step(at, true, slot), ran.time(), ctx, mem);
    }
}

fn open_step(at: CodeAddress, ran: bool, slot: Option<PendingSlot>) -> OpenStep {
    OpenStep {
        pc: at.get(),
        ran,
        slot: slot.map(|slot| crate::save_state::OpenSlot {
            pc: slot.slot().get(),
            target: slot.target().get(),
            annulled: slot.annulled(),
        }),
    }
}

/// Run the word at `at`, or the slot of the branch there.
fn run_word(
    live: &CanonicalLiveBlockProgramV1,
    bank: BankId,
    at: CodeAddress,
    slot: Option<PendingSlot>,
    is_dynamic: bool,
    is_wide: bool,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
) -> Ran {
    let word = match slot {
        Some(slot) => SteppedWord::fetch_slot(ctx, mem, slot),
        None => SteppedWord::fetch(ctx, mem, bank, at),
    };
    if let Ok(word) = &word {
        wait(live, open_step(at, false, slot), word.issue(ctx, mem), ctx, mem);
    }
    // A word that does not run still pays its base cycle.
    let replaced = |next, entry, preemption| Ran {
        instructions: 0,
        stalls: 1 + entry,
        preemption,
        then: Then::Exit(next),
    };
    let raises = |ctx: &RsContext| word.as_ref().map_or(true, |word| word.raises(ctx, mem));
    match decide(ctx, at.low(), slot.is_some(), raises) {
        Decision::Run => (),
        Decision::Vector(vector) => {
            let next = BlockExit::Checkpoint(ExecutionKey::new(bank, vector));
            return replaced(next, EXCEPTION_ENTRY_STALL, CheckpointPreemption::Held);
        }
        Decision::GiveWay => {
            let again = at.enter(bank, ctx);
            return replaced(again, 0, CheckpointPreemption::Interruptible);
        }
        Decision::Served => {
            return Ran {
                instructions: 0,
                stalls: 0,
                preemption: CheckpointPreemption::Held,
                then: Then::Again,
            }
        }
    }

    clean_handoff::clear_proven_clean_for_next_reconcile();
    let tlb_at_start = load_shared_tlb(ctx);
    let executed_dynamic_pa = if is_dynamic
        || is_wide
        || word
            .as_ref()
            .ok()
            .is_some_and(|stepped| stepped.pc().wide().is_some())
    {
        word.as_ref().ok().map(SteppedWord::physical)
    } else {
        None
    };
    let observed_dynamic_word = if is_dynamic {
        word.as_ref()
            .ok()
            .filter(|stepped| stepped.pc().wide().is_none())
            .map(|stepped| (stepped.pc().low(), stepped.physical()))
    } else {
        None
    };
    let ran = match word {
        Ok(word) => {
            let _dispatch = super::super::execution::TranslatedDispatchGuard::enter();
            fn64_cpu_runtime::with_mmio_turn(0, || word.execute(ctx, mem))
        }
        Err(fault) => Stepped::Done(BlockRun::new(BlockExit::Fault(fault), 1)),
    };
    publish_shared_tlb(ctx, &tlb_at_start);
    live.revalidate_running_thread_global(ctx, mem.as_slice().len());
    live.invalidate_pending_physical_writes(mem);
    let retired_cleanly = match &ran {
        Stepped::Branch(_) => true,
        Stepped::Done(run) => run.instructions > 0 && !matches!(run.exit, BlockExit::Fault(_)),
    };
    if retired_cleanly {
        if let Some(pa) = executed_dynamic_pa {
            super::super::note_dynamic_executed_word(pa);
        }
        if let Some((pc, pa)) = observed_dynamic_word {
            super::super::observed_code::record_dynamic_word(pc, pa, ctx, mem);
        }
    }
    if at.wide().is_none()
        && live.dynamic_withheld_static_key.get() == Some(ExecutionKey::new(bank, at.low()))
    {
        live.dynamic_withheld_static_key.set(None);
    }
    let (then, instructions, stalls) = match ran {
        Stepped::Branch(pending) => (Then::Slot(pending), 1, 0),
        Stepped::Done(run) => {
            if let BlockExit::Fault(fault) = run.exit {
                stop_if_host_scheduled(live, fault, run.instructions, ctx, mem);
            }
            let entry = match run.exit {
                BlockExit::Fault(_) => EXCEPTION_ENTRY_STALL,
                _ => 0,
            };
            let exit = destination(live, run.exit, ctx, mem);
            (Then::Exit(exit), run.instructions, entry)
        }
    };
    defer_timing_write(ctx, instructions);
    live.charge_canonical_instructions(instructions);
    Ran {
        instructions,
        stalls,
        preemption: CheckpointPreemption::Held,
        then,
    }
}

/// Let the slot of a branch-likely that was not taken pass. It accepts no
/// interrupt: that waits for the next word.
fn annul(
    live: &CanonicalLiveBlockProgramV1,
    slot: PendingSlot,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
) -> Ran {
    let open = open_step(slot.branch(), false, Some(slot));
    wait(live, open, slot.annulled_refill(ctx, mem), ctx, mem);
    let run = slot.annul(ctx);
    live.charge_canonical_instructions(run.instructions);
    Ran {
        instructions: run.instructions,
        stalls: 0,
        preemption: CheckpointPreemption::Held,
        then: Then::Exit(run.exit),
    }
}

/// HostKernel stops a thread it scheduled at the exception. That thread has no
/// vector of its own and does not come back here.
fn stop_if_host_scheduled(
    live: &CanonicalLiveBlockProgramV1,
    fault: CpuFault,
    instructions: u32,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
) {
    if !host_schedules_running_thread() || !matches!(fault.kind, CpuFaultKind::Exception { .. }) {
        return;
    }
    live.charge_canonical_instructions(instructions);
    let entry = Yield::InstructionCheckpoint {
        instructions,
        stall_cycles: EXCEPTION_ENTRY_STALL + fn64_cpu_runtime::take_mmio_stall_cycles(),
        preemption: CheckpointPreemption::Held,
    };
    let at = CodeAddress::current(ctx, fault.at.pc);
    elapse(live, open_step(at, true, None), entry, ctx, mem);
    park_host_scheduled_exception(Some(live), fault, ctx, mem);
    unreachable!("a stopped thread does not resume at its fault")
}

/// Where a word or a span leaves the CPU: at the next word, unless it calls the
/// host or the thread returned.
pub(super) fn destination(
    live: &CanonicalLiveBlockProgramV1,
    exit: BlockExit,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
) -> BlockExit {
    BlockExit::Checkpoint(match exit {
        BlockExit::ThreadReturn | BlockExit::WideTransfer { .. } => return exit,
        BlockExit::Checkpoint(next) | BlockExit::Yield(next) => next,
        BlockExit::ExecutableWrite {
            source_bank,
            resume,
        } => ExecutionKey::new(source_bank, resume.pc),
        BlockExit::HostCall { .. } => return exit,
        BlockExit::ResolveCall {
            source_bank,
            target_pc,
            resume,
        }
        | BlockExit::ExecutableWriteResolveCall {
            source_bank,
            target_pc,
            resume,
        } => match resolve_unified_catalog_call(live, source_bank, target_pc, ctx, mem) {
            Ok(UnifiedCatalogCallV1::Guest(next)) => next.key(),
            Ok(UnifiedCatalogCallV1::Host) => {
                return BlockExit::HostCall {
                    vram: target_pc,
                    resume,
                }
            }
            Err(error) => recompiled_gap_panic(error.to_string()),
        },
        BlockExit::Fault(fault) => {
            let vector = super::super::enter_guest_exception(fault, ctx, mem)
                .unwrap_or_else(|| recompiled_gap_panic(format!("stepped into {fault:?}")));
            ExecutionKey::new(fault.at.bank, vector)
        }
        other => unreachable!("neither a word nor a span ends in {other:?}"),
    })
}

/// The one decision of a base cycle. Everything due by now is committed. The
/// word's own exception comes before all else (UM Table 6-5). An interrupt in
/// a slot returns to `pc`, its branch.
fn decide(
    ctx: &mut RsContext,
    pc: GuestPc,
    in_slot: bool,
    raises: impl FnOnce(&RsContext) -> bool,
) -> Decision {
    const CAUSE_BD: u32 = 1 << 31;
    const CAUSE_IP: u32 = 0xff << 8;
    let guest_owns_rcp = latch_authorized_interrupt_lines(ctx);
    let host_accepts = !guest_owns_rcp && host_interrupt_acceptable(ctx).is_some();
    let outranked = with_executor(|executor| executor.switch_due(ctx.thread_switch_admissible()));
    let requested = ctx.cop0_status & ctx.cop0_cause & CAUSE_IP != 0;
    if (requested || host_accepts || outranked) && raises(ctx) {
        return Decision::Run;
    }
    if let Some(vector) = sample_authorized_pending_interrupt(ctx, pc) {
        if in_slot {
            ctx.cop0_cause |= CAUSE_BD;
        }
        return Decision::Vector(vector);
    }
    if host_accepts {
        return Decision::Served;
    }
    if outranked {
        return Decision::GiveWay;
    }
    Decision::Run
}

impl Ran {
    /// The time it takes, with the bus stall it caused.
    fn time(&self) -> Yield {
        Yield::InstructionCheckpoint {
            instructions: self.instructions,
            stall_cycles: self.stalls + fn64_cpu_runtime::take_mmio_stall_cycles(),
            preemption: self.preemption,
        }
    }
}

/// Let `cycles` pass before a word, visiting each event on its own cycle.
fn wait(
    live: &CanonicalLiveBlockProgramV1,
    open: OpenStep,
    cycles: u32,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
) {
    if cycles != 0 {
        let stall = Yield::InstructionCheckpoint {
            instructions: 0,
            stall_cycles: cycles,
            preemption: CheckpointPreemption::Held,
        };
        elapse(live, open, stall, ctx, mem);
    }
}

/// Let time pass inside the step, where no save can come in between.
fn elapse(
    live: &CanonicalLiveBlockProgramV1,
    open: OpenStep,
    time: Yield,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
) {
    crate::save_state::leave_open(open, || {
        crate::suspend_active_coroutine(time);
    });
    reenter(live, ctx, mem);
}

/// Take guest memory over again after the coroutine was suspended.
fn reenter(live: &CanonicalLiveBlockProgramV1, ctx: &mut RsContext, mem: &mut Rdram<'_>) {
    load_shared_tlb(ctx);
    live.reconcile_before_dispatch(mem);
    live.install_mapped_running_thread_global(ctx, mem.as_slice().len());
    live.publish_retargeted_running_thread(mem);
}

/// Pay `time` and leave the CPU, where a save can be taken. A load can replace
/// the exit.
pub(super) fn leave(
    live: &CanonicalLiveBlockProgramV1,
    run: &mut DispatchRun,
    ctx: &mut RsContext,
    time: impl FnOnce(u32) -> Yield,
) {
    live.publish_checkpoint(run.instructions, run.exit, None, ctx);
    let checkpoint = time(run.instructions);
    crate::save_state::park(ctx, &mut run.exit, || {
        crate::suspend_active_coroutine(checkpoint);
    });
    // The caller translates the next address.
    load_shared_tlb(ctx);
}

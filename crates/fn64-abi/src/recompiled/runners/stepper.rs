//! The exact issue clock's stepper (#1087): one word at a time, with every
//! event committed on its own cycle. Only tests select it until the lanes
//! hand it their boundaries.
//!
//! A word pays its stalls, then runs in its base cycle, then pays the bus
//! stall it caused. In the base cycle the order is fixed: due events,
//! interrupt lines, one decision, the word. An event the word causes can
//! interrupt the next word, never this one. An exception ends the step with the
//! cycles of its entry.
use super::*;
use fn64_cpu_runtime::cpi::EXCEPTION_ENTRY_STALL;
use fn64_cpu_runtime::step::{PendingSlot, Stepped, SteppedWord};
use fn64_cpu_runtime::BlockRun;
use fn64_runtime::{CheckpointPreemption, Yield};

thread_local! {
    static SELECTED: Cell<bool> = const { Cell::new(false) };
}

pub(in crate::recompiled) fn select(on: bool) {
    SELECTED.set(on);
}

pub(super) fn selected() -> bool {
    SELECTED.get()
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
    /// [`BlockExit::Checkpoint`], or [`BlockExit::ThreadReturn`].
    Exit(BlockExit),
    /// The word again, or the branch of its slot, with nothing to pay.
    Again,
}

/// Run the instruction at `target`, with its slot if it is a branch, and
/// return the next one, or `None` once the thread has returned. The caller
/// has reconciled guest memory.
///
/// A branch and its slot are two words with their own cycles and decisions.
/// But the CPU is not left between them, so no save falls there.
pub(super) fn step(
    live: &CanonicalLiveBlockProgramV1,
    target: UnifiedCatalogTargetV1,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
) -> Option<ExecutionKey> {
    load_shared_tlb(ctx);
    let mut at = target.key();
    let mut slot = None;
    loop {
        let ran = match slot {
            Some(slot) if PendingSlot::annulled(&slot) => annul(live, slot, ctx, mem),
            _ => run_word(live, at, slot, ctx, mem),
        };
        match ran.then {
            Then::Slot(pending) => slot = Some(pending),
            Then::Again => {
                slot = None;
                reenter(live, ctx, mem);
                continue;
            }
            // No image holds this address. Its fetch faults as the next word.
            Then::Exit(BlockExit::Checkpoint(next)) if !next.pc.is_instruction_aligned() => {
                (at, slot) = (next, None);
            }
            Then::Exit(exit) => return leave(live, &ran, exit, ctx),
        }
        elapse(live, ran.time(), ctx, mem);
    }
}

/// Run the word at `at`, or the slot of the branch there.
fn run_word(
    live: &CanonicalLiveBlockProgramV1,
    at: ExecutionKey,
    slot: Option<PendingSlot>,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
) -> Ran {
    let word = match slot {
        Some(slot) => SteppedWord::fetch_slot(ctx, mem, slot),
        None => SteppedWord::fetch(ctx, mem, at),
    };
    if let Ok(word) = &word {
        wait(live, word.issue(ctx), ctx, mem);
    }
    // A word that does not run still pays its base cycle.
    let replaced = |next, entry, preemption| Ran {
        instructions: 0,
        stalls: 1 + entry,
        preemption,
        then: Then::Exit(BlockExit::Checkpoint(next)),
    };
    let raises = |ctx: &RsContext| word.as_ref().map_or(true, |word| word.raises(ctx, mem));
    match decide(ctx, at.pc, slot.is_some(), raises) {
        Decision::Run => (),
        Decision::Vector(vector) => {
            let next = ExecutionKey::new(at.bank, vector);
            return replaced(next, EXCEPTION_ENTRY_STALL, CheckpointPreemption::Held);
        }
        Decision::GiveWay => return replaced(at, 0, CheckpointPreemption::Interruptible),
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
    let (then, instructions, stalls) = match ran {
        Stepped::Branch(pending) => (Then::Slot(pending), 1, 0),
        Stepped::Done(run) => {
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
    wait(live, slot.annulled_refill(ctx, mem), ctx, mem);
    let run = slot.annul(ctx);
    live.charge_canonical_instructions(run.instructions);
    Ran {
        instructions: run.instructions,
        stalls: 0,
        preemption: CheckpointPreemption::Held,
        then: Then::Exit(run.exit),
    }
}

/// Where a word leaves the CPU: at the next one, unless the thread returned.
fn destination(
    live: &CanonicalLiveBlockProgramV1,
    exit: BlockExit,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
) -> BlockExit {
    BlockExit::Checkpoint(match exit {
        BlockExit::ThreadReturn => return exit,
        BlockExit::Checkpoint(next) => next,
        BlockExit::ExecutableWrite {
            source_bank,
            resume,
        } => ExecutionKey::new(source_bank, resume.pc),
        BlockExit::ResolveCall {
            source_bank,
            target_pc,
            ..
        } => match resolve_unified_catalog_call(live, source_bank, target_pc, ctx, mem) {
            Ok(UnifiedCatalogCallV1::Guest(next)) => next.key(),
            // Host calls come with the lanes.
            Ok(UnifiedCatalogCallV1::Host) => {
                recompiled_gap_panic(format!("the stepper cannot call the host at {target_pc}"))
            }
            Err(error) => recompiled_gap_panic(error.to_string()),
        },
        BlockExit::Fault(fault) => {
            let vector = super::super::enter_guest_exception(fault, ctx, mem)
                .unwrap_or_else(|| recompiled_gap_panic(format!("stepped into {fault:?}")));
            ExecutionKey::new(fault.at.bank, vector)
        }
        other => unreachable!("one word does not end in {other:?}"),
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
fn wait(live: &CanonicalLiveBlockProgramV1, cycles: u32, ctx: &mut RsContext, mem: &mut Rdram<'_>) {
    if cycles != 0 {
        let stall = Yield::InstructionCheckpoint {
            instructions: 0,
            stall_cycles: cycles,
            preemption: CheckpointPreemption::Held,
        };
        elapse(live, stall, ctx, mem);
    }
}

/// Let time pass inside the step, where no save can come in between.
fn elapse(
    live: &CanonicalLiveBlockProgramV1,
    time: Yield,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
) {
    crate::suspend_active_coroutine(time);
    reenter(live, ctx, mem);
}

/// Take guest memory over again after the coroutine was suspended.
fn reenter(live: &CanonicalLiveBlockProgramV1, ctx: &mut RsContext, mem: &mut Rdram<'_>) {
    load_shared_tlb(ctx);
    live.reconcile_before_dispatch(mem);
    live.install_mapped_running_thread_global(ctx, mem.as_slice().len());
    live.publish_retargeted_running_thread(mem);
}

/// Pay the last base cycle and leave the CPU, where a save can be taken.
fn leave(
    live: &CanonicalLiveBlockProgramV1,
    ran: &Ran,
    mut exit: BlockExit,
    ctx: &mut RsContext,
) -> Option<ExecutionKey> {
    live.publish_checkpoint(ran.instructions, exit, None, ctx);
    let checkpoint = ran.time();
    crate::save_state::park(ctx, &mut exit, || {
        crate::suspend_active_coroutine(checkpoint);
    });
    // The caller translates the next address.
    load_shared_tlb(ctx);
    match exit {
        BlockExit::Checkpoint(next) => Some(next),
        BlockExit::ThreadReturn => None,
        _ => unreachable!("a load resumes at a block boundary, not {exit:?}"),
    }
}

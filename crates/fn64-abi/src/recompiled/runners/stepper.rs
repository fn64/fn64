//! The exact issue clock's stepper (#1087): one instruction per turn of the
//! catalog loop, with every event committed on its own cycle. Only tests
//! select it until the lanes hand it their boundaries.
//!
//! A step pays the word's stalls, then runs it in its base cycle, then pays
//! the bus stall it caused. In the base cycle the order is fixed: due events,
//! interrupt lines, one decision, the word. An event the word causes can
//! interrupt the next word, never this one.
use super::*;
use fn64_cpu_runtime::step::SteppedWord;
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

/// Run the instruction at `target` and return the next one, or `None` once the
/// thread has returned. The caller has reconciled guest memory.
pub(super) fn step(
    live: &CanonicalLiveBlockProgramV1,
    target: UnifiedCatalogTargetV1,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
) -> Option<ExecutionKey> {
    let at = target.key();
    load_shared_tlb(ctx);
    let fetched = SteppedWord::fetch(ctx, mem, at);
    // A branch and its slot still run as one slice, which pays for both.
    let word = fetched.map(|word| (!word.has_delay_slot()).then_some(word));
    if let Ok(Some(word)) = &word {
        wait(live, word.issue(), ctx, mem);
    }
    match decide(ctx, at.pc) {
        Decision::Run => (),
        Decision::Vector(vector) => {
            let next = ExecutionKey::new(at.bank, vector);
            return finish(live, next, 0, CheckpointPreemption::Held, ctx);
        }
        Decision::GiveWay => {
            return finish(live, at, 0, CheckpointPreemption::Interruptible, ctx);
        }
        Decision::Served => {
            // The caller translates the address again.
            load_shared_tlb(ctx);
            return Some(at);
        }
    }

    clean_handoff::clear_proven_clean_for_next_reconcile();
    let tlb_at_start = load_shared_tlb(ctx);
    let (exit, instructions) = match word {
        Ok(Some(word)) => {
            let _dispatch = super::super::execution::TranslatedDispatchGuard::enter();
            let run = fn64_cpu_runtime::with_mmio_turn(0, || word.execute(ctx, mem));
            (run.exit, run.instructions)
        }
        Ok(None) => {
            let pair = InstructionBudget::new(InstructionBudget::CONTROL_TRANSFER_INSTRUCTIONS)
                .expect("a pair is a valid budget");
            let run = dispatch_unified_catalog_slice(live, target, pair, ctx, mem)
                .unwrap_or_else(|error| recompiled_gap_panic(error.to_string()));
            (run.exit, run.instructions)
        }
        Err(fault) => (BlockExit::Fault(fault), 1),
    };
    publish_shared_tlb(ctx, &tlb_at_start);
    live.revalidate_running_thread_global(ctx, mem.as_slice().len());
    live.invalidate_pending_physical_writes(mem);
    let next = match exit {
        BlockExit::Checkpoint(next) | BlockExit::Yield(next) => next,
        BlockExit::ExecutableWrite {
            source_bank,
            resume,
        } => ExecutionKey::new(source_bank, resume.pc),
        BlockExit::ImageChanged { at, .. } => at,
        BlockExit::Fault(fault) | BlockExit::ExecutableWriteFault(fault) => {
            let vector = super::super::enter_guest_exception(fault, ctx, mem)
                .unwrap_or_else(|| recompiled_gap_panic(format!("stepped into {fault:?}")));
            ExecutionKey::new(fault.at.bank, vector)
        }
        // Calls and returns come with the lanes.
        other => recompiled_gap_panic(format!("the stepper cannot leave {at} by {other:?}")),
    };
    defer_timing_write(ctx, instructions);
    live.charge_canonical_instructions(instructions);
    finish(live, next, instructions, CheckpointPreemption::Held, ctx)
}

/// Let `cycles` pass inside the step, visiting each event on its own cycle.
/// Neither the scheduler nor a save can come in between.
fn wait(live: &CanonicalLiveBlockProgramV1, cycles: u32, ctx: &mut RsContext, mem: &mut Rdram<'_>) {
    if cycles == 0 {
        return;
    }
    crate::suspend_active_coroutine(Yield::InstructionCheckpoint {
        instructions: 0,
        stall_cycles: cycles,
        preemption: CheckpointPreemption::Held,
    });
    load_shared_tlb(ctx);
    live.reconcile_before_dispatch(mem);
    live.install_mapped_running_thread_global(ctx, mem.as_slice().len());
    live.publish_retargeted_running_thread(mem);
}

/// The one decision of a base cycle. Everything due by now is committed.
fn decide(ctx: &mut RsContext, pc: GuestPc) -> Decision {
    let guest_owns_rcp = latch_authorized_interrupt_lines(ctx);
    let host_accepts = !guest_owns_rcp && host_interrupt_acceptable(ctx).is_some();
    if let Some(vector) = sample_authorized_pending_interrupt(ctx, pc) {
        return Decision::Vector(vector);
    }
    if host_accepts {
        return Decision::Served;
    }
    if with_executor(|executor| executor.switch_due(ctx.thread_switch_admissible())) {
        return Decision::GiveWay;
    }
    Decision::Run
}

/// Pay the base cycle and the bus stall, and leave the CPU at `next`, where a
/// save can be taken. A word that did not run still paid its base cycle.
fn finish(
    live: &CanonicalLiveBlockProgramV1,
    next: ExecutionKey,
    instructions: u32,
    preemption: CheckpointPreemption,
    ctx: &mut RsContext,
) -> Option<ExecutionKey> {
    let mut exit = BlockExit::Checkpoint(next);
    live.publish_checkpoint(instructions, exit, None, ctx);
    let bus_stall = fn64_cpu_runtime::take_mmio_stall_cycles();
    let checkpoint = Yield::InstructionCheckpoint {
        instructions,
        stall_cycles: bus_stall + u32::from(instructions == 0),
        preemption,
    };
    crate::save_state::park(ctx, &mut exit, || {
        crate::suspend_active_coroutine(checkpoint);
    });
    // The caller translates the next address.
    load_shared_tlb(ctx);
    let BlockExit::Checkpoint(next) = exit else {
        unreachable!("a load resumes at a block boundary, not {exit:?}")
    };
    Some(next)
}

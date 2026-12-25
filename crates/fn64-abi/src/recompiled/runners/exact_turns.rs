//! Turns of the exact issue clock (#1087), in both lanes.
//!
//! A turn is one span or one step. A span runs plain words from native code and
//! dynamic blocks, whichever holds them. Nothing outside the CPU can happen or
//! be seen while it lasts, so it may end after any word and nothing changes.
//! Every other word is the stepper's, and with exact caches every word is.
use super::*;
use fn64_cpu_runtime::DispatchRun;
use fn64_runtime::{CheckpointPreemption, Yield};

/// Whether this clock runs the program. It then runs every word of it, also the
/// ones an interrupt vector or a refused native entry leads to.
pub(super) fn selected() -> bool {
    #[cfg(test)]
    match stepper::selected() {
        stepper::Turns::OfTheClock => (),
        turns => return turns == stepper::Turns::Steps,
    }
    fn64_cpu_runtime::cpi::issue_timing()
}

/// Run from `target` and pay for it. The exit is a checkpoint, a transfer to
/// wide code, a host call or the thread's return.
pub(super) fn run(
    live: &CanonicalLiveBlockProgramV1,
    target: UnifiedCatalogTargetV1,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
) -> DispatchRun {
    #[cfg(test)]
    if stepper::selected() == stepper::Turns::Steps {
        return stepper::step(live, target, ctx, mem);
    }
    super::super::machine_snapshot::checkpoint(ctx, target.key().pc);
    fn64_runtime::rcp_trace::dispatch(target.key().pc.get());
    // A span's code reads and writes RDRAM past the exact caches.
    let steps_only = matches!(target, UnifiedCatalogTargetV1::Wide(_))
        || fn64_cpu_runtime::primary_cache::exact();
    if let Some(room) = (!steps_only).then(|| span_room(ctx)).flatten() {
        if let Some(run) = span(live, target, room, ctx, mem) {
            return run;
        }
    }
    stepper::step(live, target, ctx, mem)
}

/// How many cycles from now lie strictly before the next event, or `None` if
/// the next word has an interrupt or a thread switch to answer first. That also
/// holds after a restore, which may have left either one due.
fn span_room(ctx: &mut RsContext) -> Option<u32> {
    let guest_owns_rcp = latch_authorized_interrupt_lines(ctx);
    if ctx.latched_interrupt_deliverable()
        || (!guest_owns_rcp && host_interrupt_acceptable(ctx).is_some())
        || with_executor(|executor| executor.switch_due(ctx.thread_switch_admissible()))
    {
        return None;
    }
    fn64_cpu_runtime::discard_interrupt_window_boundary();
    let last = crate::host::event_horizon()?.checked_sub(1)?;
    let room = last.checked_sub(crate::sim_time())?;
    (room != 0).then(|| u32::try_from(room).unwrap_or(u32::MAX))
}

/// One span, with the idle passes it leads into, or `None` if its first word
/// is not plain or might not end in time.
fn span(
    live: &CanonicalLiveBlockProgramV1,
    target: UnifiedCatalogTargetV1,
    room: u32,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
) -> Option<DispatchRun> {
    clean_handoff::clear_proven_clean_for_next_reconcile();
    let tlb_at_start = load_shared_tlb(ctx);
    let budget = live.next_dispatch_budget();
    // `span_room` found nothing to answer with this Status.
    let slice = fn64_cpu_runtime::span::sampled(ctx.cop0_status, || {
        dispatch_unified_catalog_slice_within(live, target, budget, Some(room), ctx, mem)
    });
    let mut run = slice.unwrap_or_else(|error| recompiled_gap_panic(error.to_string()));
    if run.instructions == 0 {
        return None;
    }
    publish_shared_tlb(ctx, &tlb_at_start);
    live.revalidate_running_thread_global(ctx, mem.as_slice().len());
    // The slice did this after each turn that wrote, for the code the next one
    // enters. This one proves memory clean for the boundary below.
    live.invalidate_pending_physical_writes(mem);
    retire_inert_idle_spin(&mut run, budget, ctx, mem);
    retire_admitted_counter_loop(live, target, &mut run, budget, ctx, mem);
    live.charge_canonical_instructions(run.instructions);
    if let BlockExit::Fault(fault) = run.exit {
        recompiled_gap_panic(format!("a span ended in {fault:?}"));
    }
    run.exit = stepper::destination(live, run.exit, ctx, mem);
    if live.mutation_state.is_some() {
        clean_handoff::set_post_yield_executor_clean(true);
    }
    stepper::leave(live, &mut run, ctx, |instructions| {
        Yield::InstructionCheckpoint {
            instructions,
            stall_cycles: fn64_cpu_runtime::take_mmio_stall_cycles(),
            preemption: CheckpointPreemption::Held,
        }
    });
    Some(run)
}

//! Shows every turn of the dynamic lane to the field probe, which compares it
//! with native turns (#1122). Only `turn-check` builds contain it.
//!
//! The observer gets shared references and returns nothing, so the dispatcher
//! cannot depend on it. It may read the runtime's thread-locals, but it must not
//! change them or touch a device.

use super::*;
use fn64_cpu_runtime::{BlockRun, DynamicMappedErrorV1};

#[derive(Clone, Copy)]
pub struct DynamicTurnObserver {
    pub enter: fn(DynamicTurnStart, &RsContext, &Rdram<'_>),
    pub leave: fn(Result<DynamicTurnEnd, &DynamicMappedErrorV1>, &RsContext, &Rdram<'_>),
}

#[derive(Clone, Copy, Debug)]
pub struct DynamicTurnStart {
    pub attempted: ExecutionKey,
    pub budget: InstructionBudget,
    /// What the slice retired ahead of this turn.
    pub retired: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct DynamicTurnEnd {
    /// The attempted entry in the bank that ran.
    pub entry: ExecutionKey,
    pub run: BlockRun,
    /// Whether the catalog admitted the block. The CPU run receipt counts only
    /// such turns.
    pub admitted: bool,
}

thread_local! {
    static OBSERVER: Cell<Option<DynamicTurnObserver>> = const { Cell::new(None) };
    static COUNTER_LOOP_TURNS: Cell<u64> = const { Cell::new(0) };
}

/// The turns that the dispatcher retired in batches since the last call, without
/// an observer. The CPU run receipt counts them as dynamic turns.
pub fn take_counter_loop_turns() -> u64 {
    COUNTER_LOOP_TURNS.take()
}

pub(super) fn note_counter_loop(iterations: std::num::NonZeroU32) {
    COUNTER_LOOP_TURNS.set(COUNTER_LOOP_TURNS.get() + u64::from(iterations.get()));
}

pub fn set_dynamic_turn_observer(observer: Option<DynamicTurnObserver>) {
    OBSERVER.set(observer);
}

pub(super) fn enter(start: DynamicTurnStart, ctx: &RsContext, mem: &Rdram<'_>) {
    if let Some(observer) = OBSERVER.get() {
        (observer.enter)(start, ctx, mem);
    }
}

pub(super) fn leave(
    end: Result<DynamicTurnEnd, &DynamicMappedErrorV1>,
    ctx: &RsContext,
    mem: &Rdram<'_>,
) {
    if let Some(observer) = OBSERVER.get() {
        (observer.leave)(end, ctx, mem);
    }
}

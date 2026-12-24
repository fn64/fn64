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
}

thread_local! {
    static OBSERVER: Cell<Option<DynamicTurnObserver>> = const { Cell::new(None) };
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

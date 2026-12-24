//! The exact issue clock's stepper (#1087): one instruction per turn of the
//! catalog loop. Only tests select it until the lanes hand it their
//! boundaries.
use super::*;

thread_local! {
    static SELECTED: Cell<bool> = const { Cell::new(false) };
}

pub(super) fn selected() -> bool {
    SELECTED.get()
}

/// Run the instruction at `target` and return the next one, or `None` once the
/// thread has returned. The caller has reconciled guest memory.
pub(super) fn step(
    _live: &CanonicalLiveBlockProgramV1,
    target: UnifiedCatalogTargetV1,
    _ctx: &mut RsContext,
    _mem: &mut Rdram<'_>,
) -> Option<ExecutionKey> {
    recompiled_gap_panic(format!("nothing steps {} yet", target.key()))
}

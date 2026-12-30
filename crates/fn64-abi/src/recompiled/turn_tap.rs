//! Shows every turn of the dynamic lane to the field probe, which compares it
//! with native turns (#1122). Only `turn-check` builds contain it.
//!
//! The observer gets shared references and returns nothing, so the dispatcher
//! cannot depend on it. It may read the runtime's thread-locals, but it must not
//! change them or touch a device.

use super::*;
use fn64_cpu_runtime::turn_plan::{
    CheckedTurnExit, TurnDelayContext, TurnExecutionModel, TurnModelError, TurnModelSupport,
};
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

impl DynamicTurnStart {
    /// Active guest clock and primary-cache model at turn entry.
    pub fn execution_model(&self) -> TurnExecutionModel {
        TurnExecutionModel::current()
    }

    /// Verify that the live clock, primary-cache, and span state satisfy `support`.
    pub fn check_model(&self, support: TurnModelSupport) -> Result<(), TurnModelError> {
        support.check_current()
    }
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

impl DynamicTurnEnd {
    /// Classify this observed dynamic turn exit using the shared turn-plan
    /// checked exit descriptor.
    pub fn checked_exit(
        &self,
        start: DynamicTurnStart,
        planned_words: u8,
        delay: TurnDelayContext,
        static_stalls: u32,
        fetch_stalls: u32,
        visible_writes: u32,
    ) -> CheckedTurnExit {
        CheckedTurnExit::from_block_run(
            self.entry,
            planned_words,
            start.budget,
            self.run,
            delay,
            static_stalls,
            fetch_stalls,
            visible_writes,
        )
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_cpu_runtime::cpi::{self, TransferPolicy};
    use fn64_cpu_runtime::primary_cache;
    use fn64_cpu_runtime::span;
    use fn64_cpu_runtime::turn_plan::{
        CheckedExitReason, TurnBlock, TurnCacheModel, TurnClockModel,
    };
    use fn64_cpu_runtime::{
        BankId, BlockExit, DynamicMappedUnitCatalogV1, GuestPc,
    };

    struct RestoreModel {
        policy: Option<TransferPolicy>,
        exact: bool,
    }

    impl RestoreModel {
        fn capture() -> Self {
            Self {
                policy: cpi::transfer_policy(),
                exact: primary_cache::exact(),
            }
        }
    }

    impl Drop for RestoreModel {
        fn drop(&mut self) {
            cpi::set_issue_timing(self.policy);
            primary_cache::select_exact(self.exact);
        }
    }

    #[test]
    fn turn_tap_enforces_clock_and_cache_model_eligibility() {
        let _restore = RestoreModel::capture();
        let key = ExecutionKey::new(BankId::new(1), GuestPc::new(0x8000_1000));
        let start = DynamicTurnStart {
            attempted: key,
            budget: InstructionBudget::new(64).unwrap(),
            retired: 0,
        };

        cpi::set_issue_timing(None);
        primary_cache::select_exact(false);
        assert_eq!(start.execution_model(), TurnExecutionModel::BLOCK_COHERENT);
        assert_eq!(start.check_model(TurnModelSupport::BlockCoherentOnly), Ok(()));

        span::within(Some(16), || {
            assert_eq!(
                start.check_model(TurnModelSupport::BlockCoherentOnly),
                Err(TurnModelError::SpanWindowActive)
            );
        });

        cpi::set_issue_timing(Some(TransferPolicy::Carry));
        assert_eq!(
            start.execution_model(),
            TurnExecutionModel::new(
                TurnClockModel::Issue(TransferPolicy::Carry),
                TurnCacheModel::Coherent
            )
        );
        assert_eq!(
            start.check_model(TurnModelSupport::BlockCoherentOnly),
            Err(TurnModelError::ClockMismatch {
                required: TurnClockModel::Block,
                actual: TurnClockModel::Issue(TransferPolicy::Carry),
            })
        );
        assert_eq!(
            start.check_model(TurnModelSupport::ExactClockCoherent(
                TurnClockModel::Issue(TransferPolicy::Carry)
            )),
            Ok(())
        );

        primary_cache::select_exact(true);
        assert_eq!(
            start.check_model(TurnModelSupport::BlockCoherentOnly),
            Err(TurnModelError::ExactCacheUnsupported)
        );
        assert_eq!(
            start.check_model(TurnModelSupport::ExactClockCoherent(
                TurnClockModel::Issue(TransferPolicy::Carry)
            )),
            Err(TurnModelError::ExactCacheUnsupported)
        );

        cpi::set_issue_timing(None);
        assert_eq!(
            start.check_model(TurnModelSupport::BlockCoherentOnly),
            Err(TurnModelError::IncompatibleClockAndCache {
                clock: TurnClockModel::Block,
                cache: TurnCacheModel::Exact,
            })
        );
    }

    #[test]
    fn turn_tap_observes_dynamic_turn_matching_shared_turn_plan() {
        let _restore = RestoreModel::capture();
        cpi::set_issue_timing(None);
        primary_cache::select_exact(false);

        const CODE_VA: u32 = 0x8000_2000;
        const ADDIU_T1: u32 = 0x2529_0005;
        const BEQ_SELF_PLUS_2: u32 = 0x1000_0001;
        const JR_RA: u32 = 0x03e0_0008;
        const NOP: u32 = 0;

        let words = [ADDIU_T1, BEQ_SELF_PLUS_2, ADDIU_T1, JR_RA, NOP];
        let plan = TurnBlock {
            start_va: CODE_VA,
            words: &words,
            next_word: None,
            code_follows: false,
        }
        .layout();
        assert_eq!(plan.turns(), [3, 2, 3, 2, 0]);

        let mut storage = vec![0u8; 0x4000];
        let mut mem = Rdram::new(&mut storage);
        for (i, &w) in words.iter().enumerate() {
            let va = 0xffff_ffff_0000_0000 | u64::from(CODE_VA + 4 * i as u32);
            mem.store_w(va, w);
        }
        let mut ctx = RsContext::new();
        ctx.cop0_status = 0x2000_0000; // CU1
        ctx.set_r(31, 0xffff_ffff_0000_0000 | u64::from(CODE_VA));

        let mut catalog = DynamicMappedUnitCatalogV1::new([0x3C; 32]).unwrap();
        let entry = ExecutionKey::new(BankId::new(1), GuestPc::new(CODE_VA));

        // Full turn: 3 instructions (addiu, beq, delay addiu) transferring to CODE_VA + 12.
        let start = DynamicTurnStart {
            attempted: entry,
            budget: InstructionBudget::new(64).unwrap(),
            retired: 0,
        };
        assert_eq!(start.check_model(TurnModelSupport::BlockCoherentOnly), Ok(()));
        let view = catalog
            .activate_and_run_basic_block_view(
                entry,
                start.budget,
                &mut ctx,
                &mut mem,
                |_| false,
                |_| false,
            )
            .unwrap();
        assert_eq!(
            view.instruction_physical_addrs().len(),
            usize::from(plan.turns()[0])
        );
        let end = DynamicTurnEnd {
            entry: view.entry,
            run: view.run,
            admitted: view.unit_index.is_some(),
        };
        let checked = end.checked_exit(start, plan.turns()[0], TurnDelayContext::None, 0, 49, 0);
        assert_eq!(checked.validate(), Ok(()));
        assert_eq!(checked.retired, 3);
        assert_eq!(checked.completed_prefix, 3);
        assert_eq!(
            checked.reason,
            CheckedExitReason::Transfer {
                target_pc: GuestPc::new(CODE_VA + 12),
            }
        );

        // Tight budget (1 instruction) at a 2-word branch pair: checkpoints with 0 retired.
        let branch_entry = ExecutionKey::new(BankId::new(1), GuestPc::new(CODE_VA + 4));
        let tight_start = DynamicTurnStart {
            attempted: branch_entry,
            budget: InstructionBudget::new(1).unwrap(),
            retired: 3,
        };
        let tight_view = catalog
            .activate_and_run_basic_block_view(
                branch_entry,
                tight_start.budget,
                &mut ctx,
                &mut mem,
                |_| false,
                |_| false,
            )
            .unwrap();
        assert_eq!(
            tight_view.instruction_physical_addrs().len(),
            usize::from(plan.turns()[1])
        );
        assert_eq!(tight_view.run.instructions, 0);
        assert!(matches!(tight_view.run.exit, BlockExit::Checkpoint(_)));
        let tight_end = DynamicTurnEnd {
            entry: tight_view.entry,
            run: tight_view.run,
            admitted: tight_view.unit_index.is_some(),
        };
        let tight_checked = tight_end.checked_exit(
            tight_start,
            plan.turns()[1],
            TurnDelayContext::None,
            0,
            0,
            0,
        );
        assert_eq!(tight_checked.validate(), Ok(()));
        assert_eq!(tight_checked.retired, 0);
        assert_eq!(
            tight_checked.reason,
            CheckedExitReason::BudgetExhausted {
                next_pc: GuestPc::new(CODE_VA + 4),
            }
        );
    }
}

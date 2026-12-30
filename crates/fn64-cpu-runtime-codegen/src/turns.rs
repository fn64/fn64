//! Native code whose every turn is exactly one dynamic basic block.
//!
//! Turn-boundary planning and eligibility live in
//! [`fn64_cpu_runtime::turn_plan`] so every native tier obeys one single source
//! of truth. This module re-exports the shared planning types and attaches the
//! Rust and C AOT shard emitters.

pub mod c;

use crate::emit::{
    DenseBankShardInput, DenseEmitError, FixedTurn, LinkCallLowering, TurnClock,
    emit_dense_bank_shard_runner_function_with_turns,
};
use fn64_cpu_runtime::BankId;
use std::ops::Range;

pub use fn64_cpu_runtime::turn_plan::{
    CheckedExitInvariantError, CheckedExitReason, CheckedTurnExit, NativeForm, PAGE_BYTES,
    PlannedTurn, TurnBlock as SharedTurnBlock, TurnCacheModel, TurnClockModel, TurnDelayContext,
    TurnExecutionModel, TurnLayout, TurnModelError, TurnModelSupport, native_form,
};

/// Contiguous code to compile with dynamic turn ends.
///
/// Mirrors [`fn64_cpu_runtime::turn_plan::TurnBlock`] while hosting the
/// codegen-only Rust and C shard emitters (`emit`, `emit_for_clock`, `emit_c`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TurnBlock<'a> {
    pub start_va: u32,
    pub words: &'a [u32],
    /// The word behind the block, for a control transfer in the last word.
    /// Give it only when the runtime can leave the bank after it changes.
    pub next_word: Option<u32>,
    /// Whether the dynamic lane ends a block before the word behind this one
    /// because proven code starts there.
    pub code_follows: bool,
}

impl<'a> From<TurnBlock<'a>> for SharedTurnBlock<'a> {
    fn from(block: TurnBlock<'a>) -> Self {
        Self {
            start_va: block.start_va,
            words: block.words,
            next_word: block.next_word,
            code_follows: block.code_follows,
        }
    }
}

impl<'a> From<SharedTurnBlock<'a>> for TurnBlock<'a> {
    fn from(block: SharedTurnBlock<'a>) -> Self {
        Self {
            start_va: block.start_va,
            words: block.words,
            next_word: block.next_word,
            code_follows: block.code_follows,
        }
    }
}

/// One generated runner function and the words of its block that it owns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnShard {
    pub words: Range<usize>,
    pub source: String,
}

/// What every shard of one bank shares.
#[derive(Clone, Debug)]
pub struct TurnBank<'a> {
    pub bank: BankId,
    /// Admitted extent of the bank.
    pub extent: Range<u32>,
    pub calls: LinkCallLowering<'a>,
}

impl<'a> TurnBlock<'a> {
    #[inline]
    pub const fn as_plan(&self) -> SharedTurnBlock<'a> {
        SharedTurnBlock {
            start_va: self.start_va,
            words: self.words,
            next_word: self.next_word,
            code_follows: self.code_follows,
        }
    }

    pub fn layout(&self) -> TurnLayout {
        self.as_plan().layout()
    }

    /// Compile the block in shards of about `target_words`.
    pub fn emit(
        &self,
        bank: &TurnBank<'_>,
        target_words: usize,
        name: impl FnMut(usize) -> String,
    ) -> Result<Vec<TurnShard>, DenseEmitError> {
        self.emit_for_clock(TurnClock::PLAY, bank, target_words, name)
    }

    pub fn emit_for_clock(
        &self,
        clock: TurnClock,
        bank: &TurnBank<'_>,
        target_words: usize,
        mut name: impl FnMut(usize) -> String,
    ) -> Result<Vec<TurnShard>, DenseEmitError> {
        let layout = self.layout();
        let mut shards = Vec::new();
        for words in layout.shards(target_words) {
            let fixed_turns: Vec<FixedTurn> = layout
                .turns_within(&words)
                .into_iter()
                .map(|turn| FixedTurn {
                    words: turn.words,
                    needs_cop1: turn.needs_cop1,
                    checks_next: turn.checks_next,
                })
                .collect();
            let source = emit_dense_bank_shard_runner_function_with_turns(
                &DenseBankShardInput {
                    name: &name(shards.len()),
                    bank: bank.bank,
                    image_vram_start: bank.extent.start,
                    image_vram_end: bank.extent.end,
                    artifact_vram_start: bank.extent.start,
                    artifact_vram_end: bank.extent.end,
                    shard_vram_start: self.start_va + words.start as u32 * 4,
                    words: &self.words[words.clone()],
                    delay_lookahead: self.next_word.filter(|_| words.end == self.words.len()),
                    verify_live_words: true,
                },
                &fixed_turns,
                clock,
                bank.calls,
            )?;
            shards.push(TurnShard { words, source });
        }
        Ok(shards)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: u32 = 0x8010_0100;
    const ADDIU: u32 = 0x2402_0001;
    const JR_RA: u32 = 0x03e0_0008;
    const MTC0_COMPARE: u32 = 0x4080_5800;
    const BACK_THREE: u32 = 0x1000_fffc;

    fn layout(words: &[u32]) -> TurnLayout {
        TurnBlock {
            start_va: START,
            words,
            next_word: None,
            code_follows: false,
        }
        .layout()
    }

    #[test]
    fn codegen_turn_block_delegates_identically_to_runtime_turn_plan() {
        let mut words = vec![ADDIU; 70];
        words.extend([JR_RA, 0]);
        let codegen = TurnBlock {
            start_va: 0x8010_0000,
            words: &words,
            next_word: Some(0),
            code_follows: true,
        };
        let shared = SharedTurnBlock::from(codegen);
        assert_eq!(TurnBlock::from(shared), codegen);
        assert_eq!(codegen.layout(), shared.layout());
        assert_eq!(codegen.layout().shards(32), shared.layout().shards(32));
    }

    #[test]
    fn a_turn_that_would_leave_the_block_stays_dynamic() {
        assert_eq!(layout(&[ADDIU, JR_RA, 0]).turns(), [3, 2, 0]);
        assert_eq!(layout(&[ADDIU, JR_RA, 0]).covered_words(), 3);
        assert_eq!(layout(&[ADDIU, JR_RA, 0]).native_words(128), 3);
        assert_eq!(
            layout(&[ADDIU, MTC0_COMPARE, ADDIU, JR_RA]).turns(),
            [2, 1, 0, 0]
        );
        assert!(layout(&[]).turns().is_empty());
    }

    #[test]
    fn shards_cut_only_where_no_turn_crosses() {
        let mut words = vec![ADDIU; 300];
        words[149] = JR_RA;
        words[298] = JR_RA;
        words[153] = BACK_THREE;
        let block = TurnBlock {
            start_va: 0x8010_0000,
            words: &words,
            next_word: None,
            code_follows: false,
        };
        let starts: Vec<_> = block
            .layout()
            .shards(128)
            .into_iter()
            .map(|s| s.start)
            .collect();
        assert_eq!(starts, [0, 155]);
        assert_eq!(block.layout().turns_within(&(0..155))[150].words, 5);
    }
}

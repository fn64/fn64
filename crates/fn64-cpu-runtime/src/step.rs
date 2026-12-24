//! One instruction at a time, for the exact issue clock (#1087).
//!
//! A block charges its stalls when it exits. Here the caller pays a word's
//! stalls first and runs it afterwards, so every event due in between can be
//! committed on its own cycle. Both CPU lanes step through this code.

use crate::{
    cpi, decode, BlockExit, BlockRun, CpuFault, DynamicMappedErrorV1, ExecutionKey, GuestPc,
    Instruction, InstructionFetchSite, Rdram, RecompContext,
};

/// A word read at the start of its step. It keeps that value even if a device
/// overwrites its memory while the step waits.
#[derive(Clone, Copy, Debug)]
pub struct SteppedWord {
    at: ExecutionKey,
    physical: u32,
    word: u32,
    instruction: Instruction,
}

impl SteppedWord {
    /// Translate and read the word at `at`. Changes nothing.
    pub fn fetch(ctx: &RecompContext, mem: &Rdram<'_>, at: ExecutionKey) -> Result<Self, CpuFault> {
        let site = InstructionFetchSite::primary(at.pc);
        let live = match crate::fetch::snapshot_live_instruction(ctx, mem, at.bank, site) {
            Ok(live) => live,
            Err(DynamicMappedErrorV1::Fetch { fault, .. }) => return Err(fault),
            Err(error) => unreachable!("reading a live word admits nothing: {error}"),
        };
        Ok(Self {
            at,
            physical: live.physical_address,
            word: live.word,
            instruction: decode(live.word),
        })
    }

    /// A branch or jump, which owns the word after it.
    pub fn has_delay_slot(&self) -> bool {
        self.instruction.has_delay_slot()
    }

    /// Bring the word's line in and return the cycles it waits before it
    /// runs: refill, interlock with the last executed word, own latency.
    /// They are added up; UM 4.7.3 lets some of them overlap.
    pub fn issue(&self) -> u32 {
        cpi::block_fetch_cost(self.at.pc.get(), self.physical, 1)
            + cpi::instruction_stall(cpi::predecessor(), self.word)
    }

    /// Run the word in the current cycle. A device access happens in that
    /// cycle; the stall it causes stays booked for the caller to take.
    pub fn execute(self, ctx: &mut RecompContext, mem: &mut Rdram<'_>) -> BlockRun {
        use crate::semantic::{execute_straight_word, report_memory_fault, Step, StepFault};
        let Self {
            at,
            word,
            instruction,
            ..
        } = self;
        ctx.provenance = Default::default();
        let (exit, attempted) = match execute_straight_word(at.bank, at.pc.get(), word, 0, ctx, mem)
        {
            Ok(Step::Fallthrough { next, retired }) => {
                cpi::retire_straight(word);
                let next = ExecutionKey::new(at.bank, GuestPc::new(next));
                (BlockExit::Checkpoint(next), retired)
            }
            // ERET.
            Ok(Step::Exit { exit, retired }) => (exit, retired),
            Err(StepFault::Cpu { fault, attempted }) => {
                report_memory_fault(ctx, fault, instruction, None);
                (BlockExit::Fault(fault), attempted)
            }
            Err(StepFault::Unsupported(op)) => (BlockExit::Fault(op.into_cpu_fault()), 0),
        };
        BlockRun::new(crate::execution::finish_stepped_word(at, exit), attempted)
    }
}

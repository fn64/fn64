//! Detect a stable polling loop without a guest-PC or microcode table.
//! N64brew RSP Interface, SP_STATUS and SP_RD_LEN: a CPU signal or a
//! producer's RDRAM write can change the next iteration's input.

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RspPoll {
    Signal,
    ReadDma,
    FrozenDpc,
}
fn64_runtime::state_enum!(RspPoll { 0 => Signal, 1 => ReadDma, 2 => FrozenDpc });

/// What an exhausted slice was found to wait for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RspSliceWait {
    Poll(RspPoll),
    Counted(RspCountedWait),
}

/// The last steps of a slice, which look for a stable loop.
const TAIL: u64 = 64;

impl CachedImemProgram {
    /// The tail of an exhausted slice is single-stepped to prove that a
    /// complete loop returns to the same PC, registers, DMEM and DPC queue.
    /// A branch executes its delay slot in the same interpreter step.
    pub fn run_pollable_slice(
        &self,
        pc: u32,
        machine: &mut RspMachine<'_>,
        budget: u64,
    ) -> (InterpreterResult, Option<RspPoll>) {
        if budget <= TAIL {
            return (run_cached_imem(self, pc, machine, budget), None);
        }
        let result = run_cached_imem(self, pc, machine, budget - TAIL);
        if result.reason != RspExitReason::StepLimit {
            return (result, None);
        }
        self.run_tail(result, machine, budget)
    }

    /// [`Self::run_pollable_slice`], which stops at a counted wait as well. It
    /// looks for one after `ran` steps, the steps of this run so far, and then
    /// whenever the run has doubled, at least every `EVERY` steps: a wait
    /// that starts early is found before it has gone on for long. Looking changes
    /// nothing, so the tail comes where it did.
    pub fn run_watched_slice(
        &self,
        pc: u32,
        machine: &mut RspMachine<'_>,
        budget: u64,
        ran: u64,
    ) -> (InterpreterResult, Option<RspSliceWait>) {
        const EVERY: u64 = 1 << 12;
        if budget <= TAIL {
            return (run_cached_imem(self, pc, machine, budget), None);
        }
        let mut result = InterpreterResult {
            reason: RspExitReason::StepLimit,
            pc,
            steps: 0,
            rsp_cycles: 0,
        };
        while result.steps < budget - TAIL {
            if let Some(wait) = self.measured_counted_wait(&mut result, machine) {
                return (result, Some(RspSliceWait::Counted(wait)));
            }
            let steps = (ran + result.steps).clamp(TAIL, EVERY).min(budget - TAIL - result.steps);
            result = append(result, run_cached_imem(self, result.pc, machine, steps));
            if result.reason != RspExitReason::StepLimit {
                return (result, None);
            }
        }
        let (result, poll) = self.run_tail(result, machine, budget);
        (result, poll.map(RspSliceWait::Poll))
    }

    fn run_tail(
        &self,
        mut result: InterpreterResult,
        machine: &mut RspMachine<'_>,
        budget: u64,
    ) -> (InterpreterResult, Option<RspPoll>) {
        let start = result.pc;
        let registers = machine.snapshot_architectural_state();
        let dmem = machine.dmem_logical();
        let mut input = None;
        for _ in 0..TAIL {
            let index = (result.pc as usize & 0xfff) / 4;
            let instruction = self.decoded[index];
            let delay = matches!(
                instruction,
                Instr::Branch { .. }
                    | Instr::BranchZ { .. }
                    | Instr::Jump { .. }
                    | Instr::Jal { .. }
                    | Instr::Jr { .. }
                    | Instr::Jalr { .. }
            );
            let slots = [
                Some(instruction),
                delay.then(|| self.decoded[(index + 1) & (IMEM_WORDS - 1)]),
            ];
            for op in slots.into_iter().flatten() {
                match op {
                    Instr::Mfc0 { cop0: 10 | 11, .. }
                        if registers.dp_status() & fn64_runtime::DPC_STATUS_FREEZE != 0
                            && registers.dp_submissions().is_empty() =>
                    {
                        input = Some(RspPoll::FrozenDpc);
                    }
                    Instr::Mfc0 { cop0: 4, .. } if input.is_none() => input = Some(RspPoll::Signal),
                    Instr::Mtc0 { cop0: 2, .. } if input != Some(RspPoll::FrozenDpc) => {
                        input = Some(RspPoll::ReadDma);
                    }
                    // The other writable CP0 registers can have external effects
                    // even when their final value is unchanged.
                    Instr::Mtc0 { cop0: 3.., .. } | Instr::Mfc0 { cop0: 7, .. } => {
                        let end = run_cached_imem(self, result.pc, machine, budget - result.steps);
                        return (append(result, end), None);
                    }
                    _ => {}
                }
            }
            result = append(result, run_cached_imem(self, result.pc, machine, 1));
            if result.reason != RspExitReason::StepLimit {
                break;
            }
            if result.pc == start
                && input.is_some()
                && machine.dmem_logical() == dmem
                && machine.snapshot_architectural_state() == registers
            {
                return (result, input);
            }
        }
        (result, None)
    }
}

pub(super) fn append(previous: InterpreterResult, mut next: InterpreterResult) -> InterpreterResult {
    next.steps += previous.steps;
    next.rsp_cycles += previous.rsp_cycles;
    next
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frozen_dpc_poll_yields_only_while_the_cpu_can_release_it() {
        for cop0 in [10, 11] {
            let mut imem = [0; IMEM_BYTES];
            // mfc0 v0, DPC_CURRENT or DPC_STATUS, then loop with a nop delay.
            let words = [0x4002_0000u32 | (cop0 << 11), 0x1000_fffe, 0];
            for (slot, word) in imem.chunks_exact_mut(4).zip(words) {
                slot.copy_from_slice(&word.to_be_bytes());
            }
            let program = CachedImemProgram::from_be_bytes(&imem);
            let mut machine = RspMachine::new(&mut []);
            machine.write_cp0(11, 1 << 3);
            let (result, poll) = program.run_pollable_slice(0, &mut machine, 512);
            assert_eq!(result.reason, RspExitReason::StepLimit);
            assert!(poll.is_some());
            machine.write_cp0(11, 1 << 2);
            assert_eq!(program.run_pollable_slice(0, &mut machine, 512).1, None);
        }
    }

    #[test]
    fn a_loop_without_external_input_or_with_changing_state_keeps_its_budget() {
        // Branch to the first instruction with either a NOP or an increment
        // in the delay slot. Reading SP_STATUS alone does not prove a wait.
        for (first, delay) in [(0u32, 0u32), (0x4002_2000, 0x2463_0001)] {
            let mut imem = [0; IMEM_BYTES];
            for (slot, word) in imem.chunks_exact_mut(4).zip([first, 0x1000_fffe, delay]) {
                slot.copy_from_slice(&word.to_be_bytes());
            }
            let program = CachedImemProgram::from_be_bytes(&imem);
            let mut memory = [0; 16];
            let mut machine = RspMachine::new(&mut memory);
            let (result, poll) = program.run_pollable_slice(0, &mut machine, 512);
            assert_eq!(poll, None);
            let mut other_memory = [0; 16];
            let mut atomic = RspMachine::new(&mut other_memory);
            assert_eq!(result, run_cached_imem(&program, 0, &mut atomic, 512));
            assert_eq!(machine.snapshot_state(), atomic.snapshot_state());
        }
    }

    #[test]
    fn branch_at_imem_end_detects_sp_status_poll_in_wrapped_delay_slot() {
        let mut imem = [0u8; IMEM_BYTES];
        // 0x1000 (wrapped delay slot for branch at 0x1ffc): mfc0 r2, SP_STATUS
        imem[0..4].copy_from_slice(&0x4002_2000u32.to_be_bytes());
        // 0x1004 (fallthrough after loop exits): break
        imem[4..8].copy_from_slice(&0x0000_000du32.to_be_bytes());
        // 0x1ff8: andi r2, r2, 0x0080 (SP_STATUS_YIELD / SIG0)
        imem[0x0ff8..0x0ffc].copy_from_slice(&0x3042_0080u32.to_be_bytes());
        // 0x1ffc: beq r2, r0, -2 (branches back to 0x1ff8; delay slot wraps to 0x1000)
        imem[0x0ffc..0x1000].copy_from_slice(&0x1040_fffeu32.to_be_bytes());

        let program = CachedImemProgram::from_be_bytes(&imem);
        let mut machine = RspMachine::new(&mut []);

        let (result, poll) = program.run_pollable_slice(0x1ff8, &mut machine, 512);
        assert_eq!(result.reason, RspExitReason::StepLimit);
        assert_eq!(
            poll,
            Some(RspPoll::Signal),
            "sole MFC0 SP_STATUS in wrapped 0x1000 delay slot must be detected as Signal poll"
        );

        // Setting SIG0 wakes the loop and falls through the wrapped delay slot to 0x1004 BREAK.
        machine.set_sp_status_raw(fn64_runtime::SP_STATUS_YIELD);
        let (resumed, resumed_poll) = program.run_pollable_slice(result.pc, &mut machine, 512);
        assert_eq!(resumed.reason, RspExitReason::Broke);
        assert_eq!(resumed_poll, None);
    }
}

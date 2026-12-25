//! Detect a loop that waits for a signal of the CPU and gives up after a counted
//! number of passes. N64brew RSP Interface, SP_STATUS: only a write to that
//! register changes the signals, so while the CPU writes none, a pass does
//! nothing but count.

use super::poll::append;
use super::*;

/// Such a wait, seen from one instruction of its loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RspCountedWait {
    /// The register it counts in.
    pub counter: u8,
    /// What a pass adds to it.
    pub delta: i32,
    /// Passes left that come back to the same instruction.
    pub passes: u64,
    pub pass_steps: u64,
    pub pass_cycles: u64,
}
fn64_runtime::state_struct!(RspCountedWait { counter, delta, passes, pass_steps, pass_cycles });

impl RspCountedWait {
    /// How many passes begin within `cycles` RCP cycles, at most those left.
    pub fn passes_begun_in(&self, cycles: u64) -> u64 {
        cycles.div_ceil(self.pass_cycles).min(self.passes)
    }

    /// Account for `passes` whole passes. The caller adds them to the machine
    /// with [`RspMachineState::skip_passes`].
    ///
    /// [`RspMachineState::skip_passes`]: crate::rsp::runtime::RspMachineState::skip_passes
    pub fn after(self, passes: u64) -> Self {
        let passes = self.passes.checked_sub(passes).expect("a wait skips only the passes it has");
        Self { passes, ..self }
    }
}

/// The SP_STATUS bits that only software writes.
const SIGNALS: u16 = fn64_runtime::device::SP_STATUS_SIGNALS as u16;
/// A loop with more instructions does more than wait.
const LONGEST: usize = 32;
/// Fewer passes than this are not worth a suspension.
const FEWEST: u64 = 4;

/// The one place of a pass where a kind of instruction stands. A second one
/// makes the loop something else.
struct Once<T>(Option<T>);

impl<T> Once<T> {
    fn set(&mut self, value: T) -> Option<()> {
        self.0.is_none().then(|| self.0 = Some(value))
    }
}

/// A conditional branch on one register against zero.
#[derive(Clone, Copy)]
struct Test {
    register: u8,
    /// What it held in the pass.
    value: u32,
    condition: Condition,
    target: u32,
}

#[derive(Clone, Copy)]
enum Condition {
    Zero,
    NonZero,
    AtMostZero,
    AboveZero,
    BelowZero,
    AtLeastZero,
}

impl Test {
    fn of(instruction: Instr, regs: &[u32; 32]) -> Option<Self> {
        let (register, condition, target) = match instruction {
            Instr::Branch { op, rs, rt, target } if rs == 0 || rt == 0 => {
                let condition = match op {
                    BranchOp::Beq => Condition::Zero,
                    BranchOp::Bne => Condition::NonZero,
                };
                (rs | rt, condition, target)
            }
            Instr::BranchZ { op, rs, target, link: None } => {
                let condition = match op {
                    BranchZOp::Blez => Condition::AtMostZero,
                    BranchZOp::Bgtz => Condition::AboveZero,
                    BranchZOp::Bltz => Condition::BelowZero,
                    BranchZOp::Bgez => Condition::AtLeastZero,
                };
                (rs, condition, target)
            }
            _ => return None,
        };
        let value = regs[usize::from(register)];
        Some(Self { register, value, condition, target: canonical_rsp_pc(target.into()) })
    }

    fn holds(&self) -> bool {
        let value = self.value as i32;
        match self.condition {
            Condition::Zero => value == 0,
            Condition::NonZero => value != 0,
            Condition::AtMostZero => value <= 0,
            Condition::AboveZero => value > 0,
            Condition::BelowZero => value < 0,
            Condition::AtLeastZero => value >= 0,
        }
    }

    /// How many passes the branch is taken in, this one included, while each
    /// adds `delta`. `None` if it does not count towards its end.
    fn passes(&self, delta: i32) -> Option<u64> {
        let per_pass = u64::from(delta.unsigned_abs());
        let magnitude = u64::from((self.value as i32).unsigned_abs());
        match self.condition {
            Condition::AboveZero if delta < 0 => Some(magnitude.div_ceil(per_pass)),
            Condition::BelowZero if delta > 0 => Some(magnitude.div_ceil(per_pass)),
            Condition::AtLeastZero if delta < 0 => Some(magnitude / per_pass + 1),
            Condition::AtMostZero if delta > 0 => Some(magnitude / per_pass + 1),
            Condition::NonZero if delta != 0 => {
                let away = if delta < 0 { self.value } else { self.value.wrapping_neg() };
                let away = u64::from(away);
                (away % per_pass == 0).then_some(away / per_pass)
            }
            _ => None,
        }
    }
}

impl CachedImemProgram {
    /// The counted wait the machine is in at `pc`, or `None`. It takes one read
    /// of SP_STATUS, one mask of its signal bits, one branch out of the loop on
    /// them that is not taken now, one counter, and one branch back on that
    /// counter alone. Anything else in the loop but NOP makes it no such wait.
    fn counted_wait(&self, pc: u32, machine: &RspMachine<'_>) -> Option<(u8, i32, u64)> {
        let start = canonical_rsp_pc(pc);
        if machine.ctx.resume_address != 0 || !self.at(start).is_part_of_a_wait() {
            return None;
        }
        let mut regs: [u32; 32] = std::array::from_fn(|n| machine.reg(n as u8));
        let (mut status, mut mask, mut count) = (Once(None), Once(None), Once(None));
        let mut tests = [None; 2];
        let mut seen = [0u32; LONGEST];
        let mut length = 0;
        let mut pc = start;
        let mut landing = None;
        loop {
            *seen.get_mut(length)? = pc;
            length += 1;
            let after_slot = landing.take();
            match self.at(pc) {
                Instr::Nop => {}
                Instr::Mfc0 { rt, cop0: 4 } => {
                    status.set(rt)?;
                    regs[usize::from(rt)] = machine.sp_status();
                }
                Instr::AluImm { op: AluImmOp::Andi, rt, rs, imm } => {
                    mask.set((rs, rt, imm))?;
                    regs[usize::from(rt)] = regs[usize::from(rs)] & u32::from(imm);
                }
                Instr::AluImm { op: AluImmOp::Addi | AluImmOp::Addiu, rt, rs, imm } if rt == rs => {
                    let delta = i32::from(imm as i16);
                    count.set((rt, delta))?;
                    regs[usize::from(rt)] = regs[usize::from(rt)].wrapping_add_signed(delta);
                }
                branch => {
                    // A branch in a slot, or a third one.
                    if after_slot.is_some() {
                        return None;
                    }
                    let test = Test::of(branch, &regs)?;
                    *tests.iter_mut().find(|slot| slot.is_none())? = Some(test);
                    let past = next_pc(next_pc(pc));
                    landing = Some(if test.holds() { test.target } else { past });
                }
            }
            regs[0] = 0;
            pc = after_slot.unwrap_or(next_pc(pc));
            if pc == start && landing.is_none() {
                break;
            }
        }
        let [Some(one), Some(other)] = tests else { return None };
        let (status, (read, masked, bits), (counter, delta)) = (status.0?, mask.0?, count.0?);
        let (exit, back) = if one.register == masked { (one, other) } else { (other, one) };
        // In the middle of a pass the registers can hold what the status was before
        // the CPU wrote it. The next read decides.
        let still = Test { value: machine.sp_status() & u32::from(bits), ..exit };
        let waits = read == status
            && bits != 0
            && bits & !SIGNALS == 0
            && ![0, status, masked].contains(&counter)
            && status != 0
            && masked != 0
            && exit.register == masked
            && !exit.holds()
            && !still.holds()
            && !seen[..length].contains(&exit.target)
            && back.register == counter
            && back.holds();
        if !waits {
            return None;
        }
        Some((counter, delta, back.passes(delta)?))
    }

    fn at(&self, pc: u32) -> Instr {
        self.decoded[(pc as usize & 0xfff) / 4]
    }

    /// Whether the machine is in a counted wait at `result`, found out by running
    /// it for two more passes: the first settles the pipeline and the second is
    /// what every further one takes.
    pub(super) fn measured_counted_wait(
        &self,
        result: &mut InterpreterResult,
        machine: &mut RspMachine<'_>,
    ) -> Option<RspCountedWait> {
        let (.., left) = self.counted_wait(result.pc, machine)?;
        if left < FEWEST {
            return None;
        }
        let mut pass = || {
            let start = canonical_rsp_pc(result.pc);
            let mut pass = InterpreterResult { steps: 0, rsp_cycles: 0, ..*result };
            loop {
                pass = append(pass, run_cached_imem(self, pass.pc, machine, 1));
                assert!(pass.steps <= LONGEST as u64, "the wait at {start:#06x} left its loop");
                if pass.pc == start {
                    *result = append(*result, pass);
                    return (pass.steps, pass.rsp_cycles);
                }
            }
        };
        pass();
        let (pass_steps, pass_cycles) = pass();
        let (counter, delta, passes) = self
            .counted_wait(result.pc, machine)
            .expect("the status and the loop are the same two passes later");
        Some(RspCountedWait { counter, delta, passes, pass_steps, pass_cycles })
    }
}

impl Instr {
    fn is_part_of_a_wait(self) -> bool {
        matches!(
            self,
            Instr::Nop
                | Instr::Mfc0 { cop0: 4, .. }
                | Instr::AluImm { op: AluImmOp::Andi | AluImmOp::Addi | AluImmOp::Addiu, .. }
                | Instr::Branch { .. }
                | Instr::BranchZ { .. }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOP: u32 = 0;
    const BREAK: u32 = 0x0000_000d;
    const S0: u32 = 16;
    const S1: u32 = 17;
    const SIG1: u32 = fn64_runtime::device::SP_STATUS_SIGNAL_1;
    const BUDGET: u64 = 1 << 16;

    const fn addiu(rt: u32, rs: u32, imm: i16) -> u32 {
        0x2400_0000 | rs << 21 | rt << 16 | imm as u16 as u32
    }
    const fn andi(rt: u32, rs: u32, imm: u32) -> u32 {
        0x3000_0000 | rs << 21 | rt << 16 | imm
    }
    const fn mfc0(rt: u32, register: u32) -> u32 {
        0x4000_0000 | rt << 16 | register << 11
    }
    const fn mtc0(rt: u32, register: u32) -> u32 {
        0x4080_0000 | rt << 16 | register << 11
    }
    const fn bne(rs: u32, words: i16) -> u32 {
        0x1400_0000 | rs << 21 | words as u16 as u32
    }
    const fn bgtz(rs: u32, words: i16) -> u32 {
        0x1c00_0000 | rs << 21 | words as u16 as u32
    }

    /// Two words, the wait, and what is behind it. The wait is that of
    /// nemu64-test 3.0.0, `rsp/mod.rs`, `ParallelRunning`.
    const COUNT: usize = 1;
    const READ: usize = 2;
    const MASK: usize = 3;
    const EXIT: usize = 4;
    const EXIT_SLOT: usize = 5;
    const STEP: usize = 6;
    const BACK: usize = 7;
    const BACK_SLOT: usize = 8;
    const fn wait(count: i16) -> [u32; 11] {
        [
            NOP,
            addiu(S1, 0, count),
            mfc0(S0, 4),
            andi(S0, S0, SIG1),
            bne(S0, 4),
            NOP,
            addiu(S1, S1, -1),
            bgtz(S1, -6),
            NOP,
            addiu(3, 0, 1),
            BREAK,
        ]
    }
    const PASS_STEPS: u64 = 5;

    fn program(words: &[u32]) -> CachedImemProgram {
        let mut imem = [0; IMEM_BYTES];
        for (slot, word) in imem.chunks_exact_mut(4).zip(words) {
            slot.copy_from_slice(&word.to_be_bytes());
        }
        CachedImemProgram::from_be_bytes(&imem)
    }

    /// Run `words` for one slice and return the counted wait it stopped at.
    fn watch(words: &[u32]) -> (InterpreterResult, Option<RspSliceWait>) {
        program(words).run_watched_slice(0, &mut RspMachine::new(&mut []), BUDGET, 0)
    }

    #[test]
    fn a_counted_wait_is_found_early_and_its_passes_can_be_skipped() {
        let program = program(&wait(10_000));
        let mut machine = RspMachine::new(&mut []);
        let (found, wait) = program.run_watched_slice(0, &mut machine, BUDGET, 0);
        let Some(RspSliceWait::Counted(wait)) = wait else {
            panic!("not found: {found:?}");
        };
        assert!(found.steps < 100, "{found:?}");
        assert_eq!((wait.counter, wait.delta), (S1 as u8, -1));
        assert_eq!(wait.pass_steps, PASS_STEPS);
        assert_eq!(wait.passes + (found.steps / PASS_STEPS), 10_000 - 1);
        for passes in [0, 1, 2, 1_000, wait.passes] {
            let mut skipped = machine.snapshot_state();
            skipped.skip_passes(&wait, passes);
            let mut ran = RspMachine::new(&mut []);
            ran.restore_state(machine.snapshot_state());
            if passes != 0 {
                let run = run_cached_imem(&program, found.pc, &mut ran, passes * wait.pass_steps);
                assert_eq!((run.reason, run.pc), (RspExitReason::StepLimit, found.pc));
                // The restored pipeline is empty, which can cost the first pass less.
                let cycles = passes * wait.pass_cycles;
                assert!((cycles - 8..=cycles).contains(&run.rsp_cycles), "{run:?} {cycles}");
            }
            assert_eq!(skipped, ran.snapshot_state(), "{passes} passes");
        }
        // The count is over: the next pass leaves the loop.
        let mut last = machine.snapshot_state();
        last.skip_passes(&wait, wait.passes);
        machine.restore_state(last);
        let end = run_cached_imem(&program, found.pc, &mut machine, PASS_STEPS + 2);
        assert_eq!(end.reason, RspExitReason::Broke);
        assert_eq!((machine.reg(S1 as u8), machine.reg(3)), (0, 1));
    }

    /// Whatever the counter does and however the branch back tests it, the passes
    /// left are those that run.
    #[test]
    fn every_bounded_count_ends_where_it_says() {
        let regimm = |op: u32| 0x0400_0000 | S1 << 21 | op << 16 | 0xfffa;
        let blez = 0x1800_0000 | S1 << 21 | 0xfffa;
        let (bltz, bgez) = (regimm(0), regimm(1));
        for (from, by, back) in [
            (100, -1, bgtz(S1, -6)),
            (100, -3, bgtz(S1, -6)),
            (99, -3, bgtz(S1, -6)),
            (99, -3, bne(S1, -6)),
            (-99, 3, bne(S1, -6)),
            (100, -3, bgez),
            (99, -3, bgez),
            (-100, 3, bltz),
            (-99, 3, bltz),
            (-100, 3, blez),
            (-99, 3, blez),
        ] {
            // Counted in the loop, and in the slot of the branch back.
            for at in [STEP, BACK_SLOT] {
                let mut words = wait(from);
                words[STEP] = NOP;
                words[at] = addiu(S1, S1, by);
                words[BACK] = back;
                let case = format!("{from} by {by} {back:#x} at {at}");
                let (found, wait) = watch(&words);
                let Some(RspSliceWait::Counted(wait)) = wait else {
                    panic!("{case}: {found:?}");
                };
                let whole = run_imem(&words, 0, &mut RspMachine::new(&mut []), BUDGET);
                assert_eq!(whole.reason, RspExitReason::Broke, "{case}");
                // Behind the passes that come back are the rest of the last one and
                // the two words after the loop.
                let last = whole.steps - found.steps - wait.passes * PASS_STEPS;
                assert!((3..=PASS_STEPS + 2).contains(&last), "{case}: {last}");
                assert_eq!(wait.pass_steps, PASS_STEPS, "{case}");
            }
        }
    }

    #[test]
    fn a_wait_that_starts_late_is_found_within_a_paced_slice() {
        for lead in [100, 3_000, 20_000] {
            let mut words = vec![addiu(4, 0, lead), addiu(4, 4, -1), bgtz(4, -2), NOP];
            words.extend(wait(30_000));
            let (found, wait) = watch(&words);
            assert!(matches!(wait, Some(RspSliceWait::Counted(_))), "{found:?}");
            let began = 2 * lead as u64 + 3;
            let late = began.clamp(64, 4_096) + 2 * PASS_STEPS + 1;
            assert!((began..=began + late).contains(&found.steps), "{began} {found:?}");
        }
    }

    /// One thing in the loop differs from a wait. The run must be the one that never
    /// looked, to the step, and stop nowhere before.
    #[test]
    fn anything_but_a_counted_wait_runs_on() {
        let base = wait(30_000);
        let edit = |edits: &[(usize, u32)]| {
            let mut words = base;
            edits.iter().for_each(|&(at, word)| words[at] = word);
            words.to_vec()
        };
        let dma_length = 2;
        let cases: Vec<(&str, Vec<u32>)> = vec![
            // Reading SP_STATUS alone does not prove a wait (`poll.rs`).
            ("no exit and no bound", vec![mfc0(2, 4), 0x1000_fffe, addiu(3, 3, 1)]),
            ("no input", edit(&[(READ, NOP)])),
            ("another register", edit(&[(READ, mfc0(S0, 11))])),
            ("the semaphore", edit(&[(READ, mfc0(S0, 7))])),
            ("the semaphore too", edit(&[(EXIT_SLOT, mfc0(5, 7))])),
            ("no mask", edit(&[(MASK, NOP)])),
            ("a mask of DMA busy", edit(&[(MASK, andi(S0, S0, 1 << 2))])),
            ("a mask of a signal and DMA busy", edit(&[(MASK, andi(S0, S0, SIG1 | 1 << 2))])),
            ("a mask of nothing", edit(&[(MASK, andi(S0, S0, 0))])),
            ("a mask of another register", edit(&[(MASK, andi(S0, 5, SIG1))])),
            ("a masked value nobody tests", edit(&[(EXIT, bne(5, 4))])),
            ("no exit", edit(&[(EXIT, NOP)])),
            ("an exit into the loop", edit(&[(EXIT, bne(S0, 1))])),
            ("a DMA in a slot", edit(&[(EXIT_SLOT, mtc0(0, dma_length))])),
            ("a status write", edit(&[(EXIT_SLOT, mtc0(0, 4))])),
            ("a store", edit(&[(EXIT_SLOT, 0xac00_0100)])),
            ("a load", edit(&[(EXIT_SLOT, 0x8c05_0100)])),
            ("a second counter", edit(&[(BACK_SLOT, addiu(5, 5, 1))])),
            ("a counter that starts over", edit(&[(BACK_SLOT, addiu(S1, 0, 100))])),
            ("a sum of two registers", edit(&[(STEP, 0x0225_8821)])),
            ("no count", edit(&[(STEP, NOP)])),
            ("a count of zero", edit(&[(STEP, addiu(S1, S1, 0))])),
            ("a count away from the end", edit(&[(STEP, addiu(S1, S1, 1))])),
            ("a count past the end", edit(&[(STEP, addiu(S1, S1, -7)), (BACK, bne(S1, -6))])),
            ("a bound nobody tests", edit(&[(BACK, 0x1000_fffa)])),
            ("a bound on another register", edit(&[(COUNT, addiu(5, 0, 30_000)), (BACK, bgtz(5, -6))])),
        ];
        for (name, words) in cases {
            for budget in [512, 4_096, 4_097, 8_192, BUDGET] {
                let program = program(&words);
                let [mut watched, mut plain] = [[0; 16]; 2];
                let mut watched = RspMachine::new(&mut watched);
                let mut plain = RspMachine::new(&mut plain);
                let seen = program.run_watched_slice(0, &mut watched, budget, 0);
                let (expected, poll) = program.run_pollable_slice(0, &mut plain, budget);
                assert_eq!(seen, (expected, poll.map(RspSliceWait::Poll)), "{name} {budget}");
                assert_eq!(watched.snapshot_state(), plain.snapshot_state(), "{name} {budget}");
            }
        }
    }

    /// The signal is there already, or the count is almost over: nothing to wait for.
    #[test]
    fn a_wait_that_is_over_is_not_entered() {
        for (count, status) in [(30_000, SIG1), (13, 0)] {
            let words = wait(count);
            let mut machine = RspMachine::new(&mut []);
            machine.set_sp_status_raw(status);
            let (result, wait) = program(&words).run_watched_slice(0, &mut machine, BUDGET, 0);
            assert_eq!((result.reason, wait), (RspExitReason::Broke, None));
        }
        // The signal comes while the RSP is anywhere in its loop.
        let words = wait(30_000);
        let program = program(&words);
        for steps in 300..300 + PASS_STEPS {
            let mut machine = RspMachine::new(&mut []);
            let before = run_cached_imem(&program, 0, &mut machine, steps);
            machine.set_sp_status_raw(SIG1);
            let (result, wait) = program.run_watched_slice(before.pc, &mut machine, BUDGET, 0);
            assert_eq!((result.reason, wait), (RspExitReason::Broke, None), "{before:?}");
        }
    }
}

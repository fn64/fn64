//! What a span of the exact issue clock may run (#1087).
//!
//! Nothing outside the CPU can happen or be seen while a span lasts. So it stops
//! before a word that reaches a device, that changes what the span was checked
//! against, that raises, or that might not end in time. The stepper runs that
//! word. The dynamic lane and the generated runners both ask here.

use crate::cpi::{self, ICacheLine, TransferPolicy};
use crate::execution::{BankId, BlockExit, BlockRun, ExecutionKey, GuestPc, InstructionBudget};
use crate::runtime::{with_execution, DataAccessKind, RecompContext};
use crate::{decode, Instruction};

/// Let `run` dispatch generated code for a span that has `room` cycles, counted
/// from the start of its slice. `None` is no span.
pub fn within<R>(room: Option<u32>, run: impl FnOnce() -> R) -> R {
    struct Restore(Option<u32>);
    impl Drop for Restore {
        fn drop(&mut self) {
            with_execution(|execution| execution.clock.room.set(self.0));
        }
    }
    let _restore = Restore(with_execution(|execution| {
        execution.clock.room.replace(room)
    }));
    run()
}

/// Let `run` be a span that starts with `status`, for which nothing interrupts
/// the first word: no line is pending that it admits, and no thread switch waits
/// for it. No line changes before the span ends, so the same holds later for
/// each Status that admits no other line ([`may_write_status`]).
pub fn sampled<R>(status: u32, run: impl FnOnce() -> R) -> R {
    struct Restore(u32);
    impl Drop for Restore {
        fn drop(&mut self) {
            with_execution(|execution| execution.clock.sampled_lines.set(self.0));
        }
    }
    let _restore = Restore(with_execution(|execution| {
        execution
            .clock
            .sampled_lines
            .replace(admitted_lines(status))
    }));
    run()
}

/// The bits of Status.IM that `status` lets through (UM 6.3).
fn admitted_lines(status: u32) -> u32 {
    const IE_EXL_ERL: u32 = 0b111;
    if status & IE_EXL_ERL == 1 {
        status & 0xff << 8
    } else {
        0
    }
}

/// Whether a span may write `value` to Status: it changes only IE and IM, and
/// after it no interrupt or thread switch can come that the span did not ask for
/// when it started.
#[inline]
pub fn may_write_status(ctx: &RecompContext, value: u32) -> bool {
    const IE_IM: u32 = 0xff01;
    (ctx.cop0_status ^ value) & !IE_IM == 0
        && admitted_lines(value) & !with_execution(|execution| execution.clock.sampled_lines.get())
            == 0
}

/// The register that `instr` writes to Status.
pub fn written_to_status(instr: Instruction) -> Option<u8> {
    match instr {
        Instruction::Mtc0 { rt, cop0d: 12 } => Some(rt),
        _ => None,
    }
}

/// The cycles that are left to the span at the start of a turn, or `None`
/// outside a span.
#[inline]
pub fn room() -> Option<u32> {
    with_execution(room_left)
}

#[inline]
fn room_left(execution: &crate::runtime::ExecutionState) -> Option<u32> {
    let room = execution.clock.room.get()?;
    let elapsed = u32::try_from(execution.elapsed_cycles()).unwrap_or(u32::MAX);
    Some(room.saturating_sub(elapsed))
}

/// Whether no span may run `instr`: it changes something a span is checked
/// against when it starts, or it does nothing but raise.
pub fn never_runs(instr: Instruction) -> bool {
    use Instruction::*;
    match instr {
        // CTC1 can select another rounding mode and then raise.
        Ctc1 { .. } => true,
        // EPC is read only by ERET. Status: see `may_write_status`.
        Mtc0 { cop0d, .. } => !matches!(cop0d, 12 | 14),
        Dmtc0 { .. } | Tlbwi | Tlbwr | Tlbr | Eret => true,
        Syscall { .. } | Break { .. } | Unknown { .. } => true,
        // It can raise, and it reads and writes TagLo and the lines a span counts on.
        Cache { .. } => true,
        instr => instr.optional_coprocessor() == Some(2),
    }
}

/// [`never_runs`] for a slot. Its branch may still change what an MTC0 there
/// writes. Another branch there has its own slot elsewhere.
pub fn never_runs_in_slot(instr: Instruction) -> bool {
    never_runs(instr) || instr.has_delay_slot() || matches!(instr, Instruction::Mtc0 { .. })
}

/// The kind and width in bytes of the data access `instr` makes.
pub fn data_access(instr: Instruction) -> Option<(DataAccessKind, u64)> {
    use DataAccessKind::{Load, Store};
    use Instruction::*;
    Some(match instr {
        Lb { .. } | Lbu { .. } => (Load, 1),
        Lh { .. } | Lhu { .. } => (Load, 2),
        Lw { .. } | Lwu { .. } | Lwl { .. } | Lwr { .. } | Ll { .. } | Lwc1 { .. } => (Load, 4),
        Ld { .. } | Ldl { .. } | Ldr { .. } | Lld { .. } | Ldc1 { .. } => (Load, 8),
        Sb { .. } => (Store, 1),
        Sh { .. } => (Store, 2),
        Sw { .. } | Swl { .. } | Swr { .. } | Sc { .. } | Swc1 { .. } => (Store, 4),
        Sd { .. } | Sdl { .. } | Sdr { .. } | Scd { .. } | Sdc1 { .. } => (Store, 8),
        _ => return None,
    })
}

/// Base, displacement, required alignment and direction for the interpreter
/// and generated address guards. Byte and merge operations need no guard.
#[inline(always)]
pub fn aligned_memory_access(instr: Instruction) -> Option<(u8, i16, u64, DataAccessKind)> {
    use Instruction::*;
    Some(match instr {
        Lh { base, off, .. } | Lhu { base, off, .. } => (base, off, 2, DataAccessKind::Load),
        Lw { base, off, .. }
        | Lwu { base, off, .. }
        | Ll { base, off, .. }
        | Lwc1 { base, off, .. } => (base, off, 4, DataAccessKind::Load),
        Ld { base, off, .. } | Lld { base, off, .. } | Ldc1 { base, off, .. } => {
            (base, off, 8, DataAccessKind::Load)
        }
        Sh { base, off, .. } => (base, off, 2, DataAccessKind::Store),
        Sw { base, off, .. } | Sc { base, off, .. } | Swc1 { base, off, .. } => {
            (base, off, 4, DataAccessKind::Store)
        }
        Sd { base, off, .. } | Scd { base, off, .. } | Sdc1 { base, off, .. } => {
            (base, off, 8, DataAccessKind::Store)
        }
        _ => return None,
    })
}

/// Whether a load or store takes any address, aligned or not.
pub fn takes_any_alignment(instr: Instruction) -> bool {
    use Instruction::*;
    matches!(
        instr,
        Lwl { .. }
            | Lwr { .. }
            | Swl { .. }
            | Swr { .. }
            | Ldl { .. }
            | Ldr { .. }
            | Sdl { .. }
            | Sdr { .. }
    )
}

/// The base register of a load or store. All of them encode it alike.
pub fn encoded_base(word: u32) -> u8 {
    (word >> 21 & 31) as u8
}

/// The register `branch` writes its return address to.
pub fn link_register(branch: Instruction) -> Option<u8> {
    use Instruction::*;
    match branch {
        Jalr { rd, .. } => Some(rd),
        Jal { .. } | Bltzal { .. } | Bgezal { .. } | Bltzall { .. } | Bgezall { .. } => Some(31),
        _ => None,
    }
}

/// Whether `instr` can raise once its data access has been checked.
pub fn can_raise(instr: Instruction) -> bool {
    !crate::semantic::is_register_only(instr)
        && (data_access(instr).is_none() || instr.optional_coprocessor().is_some())
}

/// The most cycles that a turn entered at each of `words` can take, without the
/// interlock with the word before it. `None` is more than the table holds. The
/// words lie at `start`, and a turn ends behind the first branch and its slot.
pub fn turn_costs(start: u32, words: &[u32]) -> Vec<Option<u16>> {
    let uncached = cpi::fetch_is_uncached(start);
    let mut costs = vec![None; words.len()];
    // From each word on, with its line resident unless it is the line's first.
    let mut rest: Option<u32> = Some(0);
    for (index, &word) in words.iter().enumerate().rev() {
        let next = words.get(index + 1).copied();
        let starts_line = (start + 4 * index as u32).is_multiple_of(cpi::ICACHE_LINE_BYTES);
        let fetch = |starts_line| match (uncached, starts_line) {
            (true, _) => cpi::UNCACHED_FETCH_EXTRA_CYCLES,
            (false, true) => cpi::ICACHE_MISS_CYCLES,
            (false, false) => 0,
        };
        let after = if decode(word).has_delay_slot() {
            next.map(|slot| {
                let at = start + 4 * index as u32 + 4;
                1 + cpi::own_stall(slot) + fetch(at.is_multiple_of(cpi::ICACHE_LINE_BYTES))
            })
            .or(Some(0))
        } else {
            rest
        };
        let own =
            1 + cpi::own_stall(word) + next.map_or(0, |next| cpi::interlock_stall(word, next));
        rest = after.map(|after| after.saturating_add(own + fetch(starts_line)));
        // An entry in the middle of a line has to fetch it.
        let entry = fetch(true) - fetch(starts_line);
        costs[index] = rest
            .map(|cost| cost.saturating_add(entry))
            .and_then(|cost| u16::try_from(cost).ok());
    }
    costs
}

/// The entry of a generated turn: how far it may go before its span ends, or
/// `None` if its first word might end too late. `cost` is the bound that
/// [`turn_costs`] gave this entry, `incoming` the interlock of its first word.
#[inline]
pub fn turn_budget(
    budget: InstructionBudget,
    room: u32,
    pc: u32,
    words: &[u32],
    cost: u16,
    incoming: u32,
) -> Option<InstructionBudget> {
    if cost != UNBOUNDED && u32::from(cost) + incoming <= room {
        return Some(budget);
    }
    near_the_end(budget, room, pc, words, incoming)
}

/// Stands for `None` in an emitted table of [`turn_costs`].
pub const UNBOUNDED: u16 = u16::MAX;

/// Fewer lines than the cache has, so none of them displaces another.
const MAX_SPAN_WORDS: usize = 4 * 1024 - 8;

#[cold]
#[inline(never)]
fn near_the_end(
    budget: InstructionBudget,
    room: u32,
    pc: u32,
    words: &[u32],
    incoming: u32,
) -> Option<InstructionBudget> {
    let uncached = cpi::fetch_is_uncached(pc);
    let mut spent = incoming;
    let mut previous: Option<u32> = None;
    let mut line = None;
    let mut fitting = 0;
    for &word in words.iter().take(MAX_SPAN_WORDS) {
        let at = pc + 4 * fitting;
        let next_line = ICacheLine::new(at & 0x1fff_ffff);
        if uncached {
            spent += cpi::UNCACHED_FETCH_EXTRA_CYCLES;
        } else if line.replace(next_line) != Some(next_line) {
            spent += cpi::line_cost(at, next_line);
        }
        spent += 1 + cpi::instruction_stall(previous, word);
        if spent > room {
            return InstructionBudget::new(fitting.min(budget.get()));
        }
        fitting += 1;
        if previous
            .replace(word)
            .is_some_and(|branch| decode(branch).has_delay_slot())
        {
            return Some(budget);
        }
    }
    let whole = words.len() <= MAX_SPAN_WORDS;
    InstructionBudget::new(if whole {
        budget.get()
    } else {
        budget.get().min(fitting)
    })
}

/// What the clock has to know about the words of a generated bank, one entry a
/// word: the static stalls from the first word up to this one, without the
/// latency of the word itself; that latency; and what [`turn_costs`] says.
pub fn word_costs(start: u32, words: &[u32]) -> Vec<u64> {
    let mut before = 0u32;
    let mut previous = None;
    let turns = turn_costs(start, words).into_iter();
    turns
        .zip(words)
        .map(|(turn, &word)| {
            let own = cpi::own_stall(word);
            // Only differences count, so the sum may wrap.
            before = before.wrapping_add(cpi::instruction_stall(previous.replace(word), word));
            let turn = turn.unwrap_or(UNBOUNDED);
            u64::from(before.wrapping_sub(own)) | u64::from(own) << 32 | u64::from(turn) << 48
        })
        .collect()
}

fn stalls_before(cost: u64) -> u32 {
    cost as u32
}

fn own_stalls(cost: u64) -> u32 {
    (cost >> 32) as u16 as u32
}

/// The cycle account of one turn of generated code. A turn runs in a line from
/// its entry and nothing sees the clock before it ends, so all of it is paid
/// when it leaves. Only a word that reads Count or Random pays earlier.
pub struct TurnAccount {
    entry: ExecutionKey,
    /// The words from the entry on, and [`word_costs`] of each.
    words: &'static [u32],
    costs: &'static [u64],
    /// Added to `stalls_before` of a word, what the turn owes ahead of it.
    owed: u32,
    /// Words whose fetch is paid.
    fetched: u32,
    /// Words that Random has counted.
    counted: u32,
}

impl TurnAccount {
    /// Open the account of the turn at `entry`, and say how far it may go, or
    /// `None` if its first word might end too late or if its loads would be missed.
    #[inline]
    pub fn open(
        entry: ExecutionKey,
        budget: InstructionBudget,
        words: &'static [u32],
        costs: &'static [u64],
    ) -> Option<(Self, InstructionBudget)> {
        let (room, predecessor, observed) = with_execution(|execution| {
            let predecessor = execution.clock.predecessor.get();
            (
                room_left(execution),
                predecessor,
                execution.reads_are_observed(),
            )
        });
        let room = room.unwrap_or_else(|| outside_a_span(entry));
        if observed {
            return None;
        }
        let mut account = Self {
            entry,
            words,
            costs,
            owed: 0,
            fetched: 0,
            counted: 0,
        };
        let (Some(&first), Some(&cost)) = (words.first(), costs.first()) else {
            // The runner has no such word and says so.
            return Some((account, budget));
        };
        let incoming = predecessor.map_or(0, |word| cpi::interlock_stall(word, first));
        account.owed = incoming.wrapping_sub(stalls_before(cost));
        let bound = (cost >> 48) as u16;
        let budget = turn_budget(budget, room, entry.pc.get(), words, bound, incoming)?;
        Some((account, budget))
    }

    /// Pay up to the word after `retired`, so that it can read Count or Random.
    /// It is the last of `fetched` words, and has no latency.
    #[inline(never)]
    pub fn pay_for_a_read(&mut self, ctx: &mut RecompContext, fetched: u32, retired: u32) {
        let before = stalls_before(self.costs[fetched as usize - 1]);
        with_execution(|execution| {
            let fetches = self.fetch_up_to(execution, fetched);
            execution.charge_stall_cycles(self.owed.wrapping_add(before) + fetches);
        });
        self.owed = before.wrapping_neg();
        crate::runtime::set_mmio_turn_retired(retired);
        ctx.advance_cop0_random(retired - self.counted);
        self.counted = retired;
    }

    /// Pay for the turn. The slot of its last branch was fetched and annulled if
    /// `annulled` is 1, and then the branch is the word before the next one.
    #[inline]
    pub fn close(
        mut self,
        exit: BlockExit,
        executed: u32,
        annulled: u32,
        policy: TransferPolicy,
        ctx: &mut RecompContext,
    ) -> BlockRun {
        let mut run = BlockRun::new(exit, executed);
        let request = with_execution(|execution| {
            if executed != 0 {
                let last = (executed - 1 - annulled) as usize;
                let cost = self.costs[last];
                let stalls = self.owed.wrapping_add(stalls_before(cost)) + own_stalls(cost);
                let fetches = self.fetch_up_to(execution, executed);
                execution.charge_stall_cycles(stalls + fetches);
                let kept = policy == TransferPolicy::Carry || !self.ends_in_a_transfer(last);
                execution
                    .clock
                    .predecessor
                    .set(kept.then_some(self.words[last]));
            }
            execution.block_exit_request_pending()
        });
        ctx.advance_cop0_random(executed - self.counted);
        if request {
            crate::execution::finalize_executable_write_run(self.entry.bank, &mut run);
        }
        run
    }

    /// Leave before the word at `pc`, which raised, or before the branch there
    /// whose slot did. The stepper has to raise it, on its own cycle. `fcsr` and
    /// `link` are what the word noted if it leaves [`Traces`].
    #[cold]
    #[inline(never)]
    pub fn abandon_word(
        self,
        pc: u32,
        fcsr: u32,
        link: u64,
        policy: TransferPolicy,
        ctx: &mut RecompContext,
    ) -> BlockRun {
        let executed = (pc - self.entry.pc.get()) / 4;
        let at = executed as usize;
        let slot = self.words.get(at + 1).copied().map(decode);
        let Some(traces) = Traces::of(decode(self.words[at]), slot) else {
            panic!("the span word at {pc:#010x} raised but was not expected to");
        };
        if traces.fcsr {
            ctx.restore_held_fcsr(fcsr);
        }
        if let Some(register) = traces.link {
            ctx.set_r(register, link);
        }
        let next = ExecutionKey::new(self.entry.bank, GuestPc::new(pc));
        self.close(BlockExit::Checkpoint(next), executed, 0, policy, ctx)
    }

    #[inline]
    fn fetch_up_to(&mut self, execution: &crate::runtime::ExecutionState, words: u32) -> u32 {
        let va = self.entry.pc.get() + 4 * self.fetched;
        let new = words - self.fetched;
        self.fetched = words;
        execution.clock.fetch(va, va & 0x1fff_ffff, new)
    }

    fn ends_in_a_transfer(&self, last: usize) -> bool {
        let is_branch = |at: usize| decode(self.words[at]).has_delay_slot();
        is_branch(last) || last > 0 && is_branch(last - 1)
    }
}

#[cold]
#[inline(never)]
fn outside_a_span(entry: ExecutionKey) -> ! {
    panic!("generated code of the issue clock entered at {entry:?} outside a span")
}

/// What a word may have changed when it raises, or a branch when its slot does.
/// The generated word notes these before it starts. Its data access is no
/// reason to raise, because the word checked it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Traces {
    pub fcsr: bool,
    /// The register that the branch wrote its return address to.
    pub link: Option<u8>,
}

impl Traces {
    /// `None` if neither can raise. `slot` is the word behind `instr`.
    pub fn of(instr: Instruction, slot: Option<Instruction>) -> Option<Self> {
        let on_fcsr = |instr: Instruction| {
            instr.optional_coprocessor() == Some(1) && data_access(instr).is_none()
        };
        if !instr.has_delay_slot() {
            let fcsr = on_fcsr(instr);
            return can_raise(instr).then_some(Self { fcsr, link: None });
        }
        if let Some(slot) = slot.filter(|&slot| can_raise(slot)) {
            return Some(Self {
                fcsr: on_fcsr(slot),
                link: link_register(instr),
            });
        }
        // It raises before its slot, if at all.
        let guarded = instr.requires_cop0() || instr.optional_coprocessor().is_some();
        guarded.then_some(Self {
            fcsr: false,
            link: None,
        })
    }
}

/// Whether an instruction that is no store ends the turn there. Only a store
/// can owe the dispatcher more than its budget.
#[inline(always)]
pub fn exit_after_plain_word(
    source_bank: BankId,
    next_pc: GuestPc,
    executed: u32,
    budget: InstructionBudget,
    may_continue_locally: bool,
) -> Option<BlockExit> {
    if cfg!(feature = "diagnostic-targeted-checkpoint") {
        return crate::execution::post_straight_instruction_exit(
            source_bank,
            next_pc,
            executed,
            budget,
            may_continue_locally,
        );
    }
    (may_continue_locally && executed >= budget.get())
        .then(|| BlockExit::Checkpoint(ExecutionKey::new(source_bank, next_pc)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::Rdram;

    const START: u32 = 0x8000_2000;
    const LW_T0: u32 = 0x8fa8_0000; // lw t0,0(sp)
    const ADDU_T0: u32 = 0x0108_4821; // addu t1,t0,t0
    const DDIV: u32 = 0x0108_001e; // ddiv t0,t0
    const B: u32 = 0x1000_0001;

    fn budget(room: u32, pc: u32, words: &[u32], incoming: u32) -> Option<u32> {
        let cost = turn_costs(pc, words)[0].unwrap_or(UNBOUNDED);
        let whole = InstructionBudget::new(4096).unwrap();
        turn_budget(whole, room, pc, words, cost, incoming).map(InstructionBudget::get)
    }

    /// What the words really cost, in a cold cache.
    fn cost(pc: u32, words: &[u32], incoming: u32) -> u32 {
        cpi::reset_icache();
        let stalls = cpi::cumulative_static_stalls(words.iter().copied());
        let fetch = cpi::block_fetch_cost(pc, pc & 0x1fff_ffff, words.len() as u32);
        cpi::reset_icache();
        incoming + words.len() as u32 + stalls[words.len() - 1] + fetch
    }

    #[test]
    fn a_span_opens_only_the_lines_it_found_quiet() {
        const IE: u32 = 1;
        const EXL: u32 = 2;
        const RCP: u32 = 1 << 10;
        const TIMER: u32 = 1 << 15;
        const CU1: u32 = 1 << 29;
        let mut ctx = RecompContext::new();
        let mut may = |start: u32, from: u32, to: u32| {
            ctx.cop0_status = from;
            sampled(start, || may_write_status(&ctx, to))
        };
        let on = IE | RCP;
        for (start, from, to, want) in [
            (on, on, RCP, true),
            (on, RCP, on, true),
            (on, on, IE | RCP | TIMER, false),
            (on, on, RCP | TIMER, true),
            (on, RCP | TIMER, IE | TIMER, false),
            (on | TIMER, 0, IE | TIMER, true),
            // Shut when the span began, so nobody asked for the line.
            (RCP, RCP, on, false),
            (on | EXL, on | EXL, on | TIMER | EXL, true),
            (RCP, RCP, RCP | TIMER, true),
            // More than IE and IM.
            (on, on, on | EXL, false),
            (on | EXL, on | EXL, on, false),
            (on, on, on | CU1, false),
            (on | CU1, on | CU1, on, false),
            (on, on, on | 4, false),
            (on, on, on | 0x18, false),
            (on, on, on | 1 << 16, false),
        ] {
            assert_eq!(may(start, from, to), want, "{start:#x} {from:#x} {to:#x}");
        }
        ctx.cop0_status = RCP;
        sampled(0, || {
            sampled(on, || assert!(may_write_status(&ctx, on)));
            assert!(!may_write_status(&ctx, on));
        });
        sampled(on, || ());
        assert!(!may_write_status(&ctx, on), "outside a span");
    }

    #[test]
    fn a_slot_leaves_every_mtc0_to_the_stepper() {
        for cop0d in 0..32 {
            let write = Instruction::Mtc0 { rt: 31, cop0d };
            assert!(never_runs_in_slot(write), "{cop0d}");
            assert_eq!(never_runs(write), !matches!(cop0d, 12 | 14), "{cop0d}");
        }
    }

    /// The dispatcher has to see a store that changed code before it enters
    /// anything else, also one in a slot.
    #[test]
    fn a_turn_hands_over_the_request_of_its_store() {
        const WORDS: &[u32] = &[B, 0];
        let costs: &[u64] = Box::leak(word_costs(START, WORDS).into_boxed_slice());
        let key = ExecutionKey::new(BankId::new(1), GuestPc::new(START));
        let changed = |_| crate::runtime::GuestWriteBoundary::ExecutableChanged;
        crate::runtime::set_guest_write_boundary_observer(Some(changed));
        let mut bytes = [0; 16];
        let mut mem = Rdram::new(&mut bytes);
        for stored in [false, true] {
            let mut ctx = RecompContext::new();
            let end = InstructionBudget::new(4096).unwrap();
            let run = within(Some(u32::MAX), || {
                let (account, _) = TurnAccount::open(key, end, WORDS, costs).unwrap();
                if stored {
                    mem.store_w(0xffff_ffff_8000_0008, 1);
                }
                let exit = BlockExit::Transfer(key);
                account.close(exit, 2, 0, TransferPolicy::Carry, &mut ctx)
            });
            let handed_over =
                matches!(run.exit, BlockExit::ExecutableWrite { resume, .. } if resume == key);
            assert_eq!(handed_over, stored, "{:?}", run.exit);
            assert!(!with_execution(
                |execution| execution.block_exit_request_pending()
            ));
        }
        crate::runtime::set_guest_write_boundary_observer(None);
        cpi::reset_icache();
    }

    #[test]
    fn a_turn_gets_the_words_that_end_in_time() {
        let words = [0, LW_T0, ADDU_T0, DDIV, 0, 0, 0, 0, 0, 0, B, DDIV];
        for pc in [START, START + 12, START | 0x2000_0000] {
            for incoming in [0, 1] {
                for cut in 1..=words.len() {
                    let room = cost(pc, &words[..cut], incoming);
                    let whole = cut == words.len();
                    let fitting = if whole { 4096 } else { cut as u32 };
                    assert_eq!(
                        budget(room, pc, &words, incoming),
                        Some(fitting),
                        "{pc:#x} {cut}"
                    );
                    let less = (cut > 1).then_some(cut as u32 - 1);
                    assert_eq!(
                        budget(room - 1, pc, &words, incoming),
                        less,
                        "{pc:#x} {cut}"
                    );
                }
            }
        }
    }

    /// The table must never promise less than a turn can take. Its bound is exact
    /// for a cold cache.
    #[test]
    fn a_table_entry_is_the_cost_of_a_cold_turn() {
        let words = [0, LW_T0, ADDU_T0, DDIV, 0, 0, 0, 0, 0, B, DDIV, 0, 0];
        for pc in [START, START + 12, START | 0x2000_0000] {
            let costs = turn_costs(pc, &words);
            for (entry, &bound) in costs.iter().enumerate() {
                let end = if entry <= 9 { 11 } else { words.len() };
                let at = pc + 4 * entry as u32;
                let real = cost(at, &words[entry..end], 0);
                assert_eq!(bound.map(u32::from), Some(real), "{at:#x}");
            }
        }
        assert_eq!(turn_costs(START, &[DDIV; 2000])[0], None);
    }

    /// From every entry to every end, and wherever a word on the way reads Count.
    #[test]
    fn an_account_pays_for_what_ran_and_no_more() {
        const WORDS: &[u32] = &[0, LW_T0, ADDU_T0, DDIV, 0, LW_T0, 0, 0, ADDU_T0, B, DDIV];
        let branch = WORDS.len() - 2;
        let end = InstructionBudget::new(4096).unwrap();
        for start in [START, START | 0x2000_0000] {
            let costs: &[u64] = Box::leak(word_costs(start, WORDS).into_boxed_slice());
            for (entry, &first) in WORDS.iter().enumerate() {
                for last in entry..WORDS.len() {
                    // A slot that a turn enters is its first word, not its branch's.
                    let annuls = last > branch && entry <= branch;
                    let pc = start + 4 * entry as u32;
                    let ran = &WORDS[entry..=last];
                    let executed = ran.len() as u32;
                    for (annulled, read) in [false, annuls].into_iter().flat_map(|annulled| {
                        let reads = (entry..=last).filter(|&at| cpi::own_stall(WORDS[at]) == 0);
                        std::iter::once(None)
                            .chain(reads.map(Some))
                            .map(move |read| (annulled, read))
                    }) {
                        let case = format!("{pc:#x} {executed} {annulled} {read:?}");
                        let incoming = cpi::interlock_stall(LW_T0, first);
                        let paid = cost(pc, ran, incoming);
                        let slot = cpi::instruction_stall(Some(B), DDIV);
                        let want = paid - executed - if annulled { slot } else { 0 };
                        cpi::retire_straight(LW_T0);
                        let mut ctx = RecompContext::new();
                        let key = ExecutionKey::new(BankId::new(1), GuestPc::new(pc));
                        let run = within(Some(u32::MAX), || {
                            let (mut account, _) =
                                TurnAccount::open(key, end, &WORDS[entry..], &costs[entry..])
                                    .unwrap();
                            if let Some(at) = read {
                                let before = (at - entry) as u32;
                                account.pay_for_a_read(&mut ctx, before + 1, before);
                                let seen = crate::mmio_elapsed_cycles();
                                assert_eq!(ctx.cop0_random(), 31 - before, "{case}");
                                let tags = cpi::icache_tags();
                                let until = cost(pc, &WORDS[entry..=at], incoming) - 1;
                                assert_eq!(seen, u64::from(until), "{case}");
                                cpi::restore_icache_tags(&tags);
                            }
                            let exit = BlockExit::Checkpoint(key);
                            let policy = TransferPolicy::Carry;
                            account.close(exit, executed, annulled.into(), policy, &mut ctx)
                        });
                        assert_eq!(run.instructions, executed, "{case}");
                        assert_eq!(crate::take_mmio_stall_cycles(), want, "{case}");
                        assert_eq!(ctx.cop0_random(), 31 - executed, "{case}");
                        let kept = if annulled { B } else { WORDS[last] };
                        assert_eq!(cpi::predecessor(), Some(kept), "{case}");
                    }
                }
            }
        }
        cpi::reset_icache();
    }

    #[test]
    fn a_resident_line_costs_nothing_near_the_end() {
        cpi::reset_icache();
        cpi::fetch_lines(START, &[ICacheLine::new(START & 0x1fff_ffff)]);
        assert_eq!(budget(8, START, &[0; 16], 0), Some(8));
        assert_eq!(budget(7, START, &[0; 16], 0), Some(7));
        assert_eq!(budget(0, START, &[0; 16], 0), None);
        assert_eq!(
            budget(8 + cpi::ICACHE_MISS_CYCLES, START, &[0; 16], 0),
            Some(8)
        );
        cpi::reset_icache();
    }

    /// The cold first line displaces the resident one 512 lines on.
    #[test]
    fn a_turn_ends_before_it_displaces_its_own_lines() {
        cpi::reset_icache();
        let words = [0; 4096 + 8];
        let last = START + 4 * 4096;
        cpi::fetch_lines(last, &[ICacheLine::new(last & 0x1fff_ffff)]);
        let end = cost(START, &words, 0);
        cpi::reset_icache();
        cpi::fetch_lines(last, &[ICacheLine::new(last & 0x1fff_ffff)]);
        assert_eq!(
            budget(end - 1, START, &words, 0),
            Some(MAX_SPAN_WORDS as u32)
        );
        cpi::reset_icache();
    }

    #[test]
    fn the_room_shrinks_by_what_the_slice_has_spent() {
        assert_eq!(room(), None);
        within(Some(100), || {
            crate::with_mmio_turn(30, || {
                crate::with_mmio_turn(5, || {
                    crate::charge_cpu_stall_cycles(10);
                    assert_eq!(room(), Some(55));
                    crate::charge_cpu_stall_cycles(90);
                    assert_eq!(room(), Some(0));
                });
            });
            crate::take_mmio_stall_cycles();
        });
        assert_eq!(room(), None);
    }

    /// The place that a span accesses is the one the word translates to, and it
    /// has none exactly where the word would raise or reach something else.
    #[test]
    fn a_span_accesses_what_the_word_does() {
        use crate::runtime::TranslatedDataAddress::{Direct, DirectPhysical, Mapped};
        const LEN: usize = 0x3000;
        const VALID: u32 = 0b11;
        const DIRTY: u32 = 0b111;
        let mut bytes: Vec<u8> = (0..LEN).map(|at| (at * 7 + at / 251) as u8).collect();
        let mem = Rdram::new(&mut bytes);
        let mut ctx = RecompContext::new();
        ctx.initialize_invalid_tlb_entries();
        let pages = [
            (1, (3 << 3) | DIRTY),
            (2, (2 << 3) | VALID),
            (0, 0),
            (3, (2 << 3) | DIRTY),
        ]
        .map(|(page, bits)| page << 6 | bits);
        for (index, pair) in pages.chunks(2).enumerate() {
            let entry = crate::TlbEntryRaw {
                page_mask: 0,
                entry_hi: 0x0040_0000 + 0x2000 * index as u64,
                entry_lo0: pair[0] | 1,
                entry_lo1: pair[1] | 1,
            };
            ctx.tlb_entries.write(index, entry);
        }
        let kseg0 = 0xffff_ffff_8000_0000u64;
        let bases = [
            kseg0,
            kseg0 + LEN as u64,
            kseg0 + 0x2000_0000,
            kseg0 + 0x2000_0000 + LEN as u64,
            kseg0 + 0x4000_0000,
            0x8000_0000,
            0x0040_1000,
            0x0040_2000,
            0x0040_3000,
            0x0040_4000,
            0x9000_0000_0000_0000,
            0x9000_0000_0000_0000 + LEN as u64,
            0x9800_0000_0000_0000,
        ];
        let mut allowed = [0; 2];
        for status in [0, 1 << 7, 1 << 4, 1 << 4 | 1 << 1, 1 << 3, 1 << 2] {
            ctx.cop0_status = status;
            for addr in bases
                .iter()
                .flat_map(|&base| (0..24).map(move |at| base - 12 + at))
            {
                for (kind, width) in [1, 2, 4, 8].into_iter().flat_map(|width| {
                    [
                        (DataAccessKind::Load, width),
                        (DataAccessKind::Store, width),
                    ]
                }) {
                    let below = addr & (width - 1);
                    let aligned = addr - below;
                    let translated = match ctx.translate_data_address(aligned, kind) {
                        Ok(Direct(address)) => Some((address & 0x1fff_ffff, address)),
                        Ok(DirectPhysical(physical)) => {
                            let physical = u64::from(physical);
                            let kx_xkphys = (status & (1 << 7)) != 0 && (aligned >> 62) == 0b10;
                            let uncached =
                                !kx_xkphys || (((aligned >> 59) as u32) & 0b111) == 2;
                            let base = if uncached {
                                0xffff_ffff_a000_0000
                            } else {
                                kseg0
                            };
                            Some((physical, base | physical))
                        }
                        Ok(Mapped(physical)) => {
                            let physical = u64::from(physical);
                            let vpn = ((aligned - 0x0040_0000) >> 12) as usize;
                            let uncached = ((pages[vpn] >> 3) & 0b111) == 2;
                            let base = if uncached {
                                0xffff_ffff_a000_0000
                            } else {
                                kseg0
                            };
                            Some((physical, base | physical))
                        }
                        Err(_) => None,
                    };
                    let want = translated
                        .filter(|(physical, _)| physical + width <= LEN as u64)
                        .map(|(physical, address)| match kind {
                            DataAccessKind::Load => kseg0 | physical | below,
                            DataAccessKind::Store => address | below,
                        });
                    let case = format!("{status:#x} {addr:#x} {kind:?} {width}");
                    assert_eq!(
                        mem.span_address(&ctx, addr, kind, width, true),
                        want,
                        "{case}"
                    );
                    let want = want.filter(|_| below == 0);
                    let place = mem.span_address(&ctx, addr, kind, width, false);
                    assert_eq!(place, want, "{case}");
                    allowed[usize::from(place.is_some())] += 1;
                    if let (Some(at), DataAccessKind::Load, 4) = (place, kind, width) {
                        assert_eq!(mem.try_load_w_translated(&ctx, addr), Ok(mem.load_w(at)));
                    }
                }
            }
        }
        assert!(allowed.iter().all(|&count| count > 500), "{allowed:?}");
    }

    #[test]
    fn no_turn_starts_while_somebody_observes_the_loads() {
        let words = &[LW_T0, 0];
        let costs: &[u64] = Box::leak(word_costs(START, words).into_boxed_slice());
        let key = ExecutionKey::new(BankId::new(1), GuestPc::new(START));
        let whole = InstructionBudget::new(4096).unwrap();
        let open = || {
            within(Some(1000), || {
                TurnAccount::open(key, whole, words, costs).is_some()
            })
        };
        assert!(open());
        let before = crate::set_read_observer(Some(|_| ()));
        assert!(!open());
        crate::set_read_observer(before);
        assert!(open());
    }
}

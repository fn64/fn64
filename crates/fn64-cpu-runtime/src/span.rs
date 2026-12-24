//! What a span of the exact issue clock may run (#1087).
//!
//! Nothing outside the CPU can happen or be seen while a span lasts. So it stops
//! before a word that reaches a device, that changes what the span was checked
//! against, that raises, or that might not end in time. The stepper runs that
//! word. The dynamic lane and the generated runners both ask here.

use std::cell::Cell;

use crate::cpi::{self, FetchUnit, ICacheLine, TransferPolicy, TurnTail};
use crate::execution::{
    BlockExit, BlockRun, CpuFault, CpuFaultKind, ExecutionKey, GuestPc, InstructionBudget,
};
use crate::runtime::{BeforeAttempt, DataAccessKind, Rdram, RecompContext};
use crate::{decode, Instruction};

thread_local! {
    static ROOM: Cell<Option<u32>> = const { Cell::new(None) };
}

/// Let `run` dispatch generated code for a span that has `room` cycles, counted
/// from the start of its slice. `None` is no span.
pub fn within<R>(room: Option<u32>, run: impl FnOnce() -> R) -> R {
    struct Restore(Option<u32>);
    impl Drop for Restore {
        fn drop(&mut self) {
            ROOM.set(self.0);
        }
    }
    let _restore = Restore(ROOM.replace(room));
    run()
}

/// The cycles that are left to the span at the start of a turn, or `None`
/// outside a span.
#[inline]
pub fn room() -> Option<u32> {
    let room = ROOM.get()?;
    let elapsed = u32::try_from(crate::runtime::mmio_elapsed_cycles()).unwrap_or(u32::MAX);
    Some(room.saturating_sub(elapsed))
}

/// Whether no span may run `instr`: it changes something a span is checked
/// against when it starts, or it does nothing but raise.
pub fn never_runs(instr: Instruction) -> bool {
    use Instruction::*;
    match instr {
        // CTC1 can select another rounding mode and then raise.
        Mtc0 { .. } | Dmtc0 { .. } | Tlbwi | Tlbwr | Tlbr | Eret | Ctc1 { .. } => true,
        Syscall { .. } | Break { .. } | Unknown { .. } => true,
        Cache { op, .. } => cpi::is_icache_op(op),
        instr => instr.optional_coprocessor() == Some(2),
    }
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

/// Whether a span may make this data access: it succeeds, and only RDRAM sees it.
#[inline]
pub fn may_access(
    ctx: &RecompContext,
    mem: &Rdram<'_>,
    addr: u64,
    access: DataAccessKind,
    width: u64,
    any_alignment: bool,
) -> bool {
    (any_alignment || addr & (width - 1) == 0) && mem.is_rdram_access(ctx, addr, access, width)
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
            .map(|cost| cost + entry)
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
        let next_line = ICacheLine::new((pc + 4 * fitting) & 0x1fff_ffff);
        if uncached {
            spent += cpi::UNCACHED_FETCH_EXTRA_CYCLES;
        } else if line.replace(next_line) != Some(next_line) {
            spent += cpi::line_cost(next_line);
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

/// Whether a generated turn leaves because its word raises. The stepper has to
/// raise it, on its own cycle.
#[inline(always)]
pub fn raises(exit: &BlockExit) -> bool {
    matches!(
        exit,
        BlockExit::Fault(CpuFault {
            kind: CpuFaultKind::Exception { .. },
            ..
        })
    )
}

/// Leave a generated turn before the word at `pc`, which raised, or before the
/// branch there whose slot did. `attempt` is the word that noted last what the
/// context held before it.
#[cold]
#[inline(never)]
pub fn abandon_word(
    entry: ExecutionKey,
    pc: u32,
    ctx: &mut RecompContext,
    attempt: Option<(u32, BeforeAttempt)>,
    fetch: FetchUnit,
    tail: TurnTail,
    policy: Option<TransferPolicy>,
) -> BlockRun {
    let Some((_, before)) = attempt.filter(|&(at, _)| at == pc) else {
        panic!("the span word at {pc:#010x} raised but was not expected to");
    };
    ctx.undo_attempt(before);
    let executed = (pc - entry.pc.get()) / 4;
    tail.finish(policy, entry.pc.get(), executed, fetch.rollback());
    let next = ExecutionKey::new(entry.bank, GuestPc::new(pc));
    BlockRun::new(BlockExit::Checkpoint(next), executed)
}

/// A generated word checks its data access before it starts. After that the
/// access cannot fail.
#[cold]
#[inline(never)]
pub fn checked_access_failed(pc: u32) -> ! {
    panic!("the span at {pc:#010x} made a data access that its own check had refused")
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn a_resident_line_costs_nothing_near_the_end() {
        cpi::reset_icache();
        cpi::fetch_lines(&[ICacheLine::new(START & 0x1fff_ffff)]);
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
        cpi::fetch_lines(&[ICacheLine::new(last & 0x1fff_ffff)]);
        let end = cost(START, &words, 0);
        cpi::reset_icache();
        cpi::fetch_lines(&[ICacheLine::new(last & 0x1fff_ffff)]);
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
}

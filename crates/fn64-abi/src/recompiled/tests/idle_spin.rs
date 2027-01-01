use super::*;

use std::cell::Cell;

const SPIN_BANK: BankId = BankId::new(0x5717);
const SPIN_VECTOR: GuestPc = GuestPc::new(0x8000_0180);
const SPIN_ENTRY: GuestPc = GuestPc::new(0x8000_0200);
const B_SELF: u32 = 0x1000_FFFF;
const NOP: u32 = 0;
const ADDIU_T0_T0_1: u32 = 0x2508_0001;
/// Odd, so a per-iteration run crosses it one cycle late, at 1002.
const TIMER_DEADLINE: u64 = 1001;
const FIRST_ITERATION_AT_OR_PAST_DEADLINE: u64 = 1002;

thread_local! {
    /// Status the spin's entry slice writes before reaching `b self`, as an
    /// `MTC0 Status` just ahead of the loop would.
    static STATUS_ON_ENTRY: Cell<Option<u32>> = const { Cell::new(None) };
    static VECTORED_AT: Cell<Option<u64>> = const { Cell::new(None) };
    /// Device-read stall the spin's entry slice takes before `b self`.
    static STALL_ON_ENTRY: Cell<u32> = const { Cell::new(0) };
}

fn spin_runner(
    entry: ExecutionKey,
    _budget: InstructionBudget,
    ctx: &mut RsContext,
    _mem: &mut Rdram<'_>,
) -> BlockRun {
    match entry.pc {
        SPIN_ENTRY => {
            if let Some(status) = STATUS_ON_ENTRY.with(Cell::take) {
                ctx.cop0_status = status;
            }
            fn64_cpu_runtime::charge_mmio_stall_cycles(STALL_ON_ENTRY.with(Cell::take));
            ctx.advance_cop0_random(2);
            BlockRun::new(BlockExit::Yield(ExecutionKey::new(SPIN_BANK, SPIN_ENTRY)), 2)
        }
        SPIN_VECTOR => {
            VECTORED_AT.with(|at| at.set(Some(crate::sim_time())));
            BlockRun::new(BlockExit::ThreadReturn, 1)
        }
        pc => panic!("spin program has no block at {pc}"),
    }
}

fn spin_lookup(pc: GuestPc) -> Result<ExecutionKey, CpuFault> {
    assert!(matches!(pc, SPIN_ENTRY | SPIN_VECTOR), "{pc}");
    Ok(ExecutionKey::new(SPIN_BANK, pc))
}

fn spin_transfer_lookup(_source: BankId, pc: GuestPc) -> Result<ExecutionKey, CpuFault> {
    spin_lookup(pc)
}

/// Boot one priority-10 thread spinning `b self` over `delay`.
fn boot_spin(bytes: &mut [u8], delay: u32, budget: u32) -> ThreadId {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    {
        let mut mem = Rdram::new(bytes);
        mem.store_w(0xFFFF_FFFF_0000_0000 | u64::from(SPIN_ENTRY.get()), B_SELF);
        mem.store_w(0xFFFF_FFFF_0000_0000 | u64::from(SPIN_ENTRY.get() + 4), delay);
    }
    let mut program = BlockProgram::new();
    program
        .register(
            CodeBank::new(SPIN_BANK, SPIN_VECTOR, {
                let mut words = vec![0; 32];
                words.extend([B_SELF, delay]);
                words
            })
            .unwrap(),
            GeneratedBankRunner::new(SPIN_BANK, spin_runner),
        )
        .unwrap();
    let thread_id = 0x5717;
    // SAFETY: callers keep `bytes` alive for every step they drive; the next
    // test replaces the executor that owns the thread.
    unsafe {
        boot_thread0_block_program(
            bytes.as_mut_ptr(),
            bytes.len(),
            program,
            ExecutionKey::new(SPIN_BANK, SPIN_ENTRY),
            test_boot_context(SPIN_ENTRY),
            spin_lookup,
            spin_transfer_lookup,
            InstructionBudget::new(budget).unwrap(),
            thread_id,
            10,
        );
    }
    thread_id
}

/// [`boot_spin`] with an OS timer due at [`TIMER_DEADLINE`]; counts the
/// scheduler steps until virtual time reaches it. Returns `(steps, time when
/// it was reached)`.
fn steps_to_timer_deadline(delay: u32, budget: u32) -> (u32, u64) {
    let mut bytes = crate::test_support::process_lifetime_rdram_with_len(0x1000);
    let thread_id = boot_spin(&mut bytes, delay, budget);
    let start = crate::sim_time();
    with_executor(|executor| {
        executor.set_timer(
            TIMER_DEADLINE - start,
            0,
            fn64_runtime::RdramAddr::from_offset(0x800),
            1,
            thread_id,
        );
    });
    let mut steps = 0;
    while crate::sim_time() < TIMER_DEADLINE {
        assert!(crate::run_one_step(), "the spinning thread stays runnable");
        steps += 1;
        assert!(steps <= 1_000, "spin never reached the timer deadline");
    }
    assert_eq!(
        with_executor(|executor| executor.next_timer_deadline()),
        None,
        "the timer fired when time crossed it"
    );
    (steps, crate::sim_time())
}

#[test]
fn an_inert_idle_spin_reaches_the_next_deadline_in_one_step() {
    let (steps, reached) = steps_to_timer_deadline(NOP, 4096);
    assert_eq!(steps, 1, "one checkpoint, not one per iteration");
    assert_eq!(batched_idle_instructions(), reached - 2);
    assert_eq!(
        reached, FIRST_ITERATION_AT_OR_PAST_DEADLINE,
        "the batch ends where the per-iteration run first crosses the deadline"
    );
}

#[test]
fn an_inert_idle_spin_batch_counts_the_entry_slice_device_stall() {
    // An even (RCP register read) stall keeps the per-iteration crossing at
    // the same cycle; the batch must not land a whole stall past it.
    STALL_ON_ENTRY.with(|stall| {
        stall.set(fn64_runtime::device::access_cost::RCP_REGISTER_READ_CYCLES)
    });
    let (steps, reached) = steps_to_timer_deadline(NOP, 4096);
    assert_eq!(steps, 1);
    assert_eq!(reached, FIRST_ITERATION_AT_OR_PAST_DEADLINE);
}

#[test]
fn an_inert_idle_spin_batch_stops_at_the_slice_budget() {
    let (steps, reached) = steps_to_timer_deadline(NOP, 64);
    assert_eq!(steps, FIRST_ITERATION_AT_OR_PAST_DEADLINE.div_ceil(64) as u32);
    assert_eq!(reached, FIRST_ITERATION_AT_OR_PAST_DEADLINE);
}

#[test]
fn a_spin_whose_delay_slot_has_an_effect_runs_every_iteration() {
    let (steps, reached) = steps_to_timer_deadline(ADDIU_T0_T0_1, 4096);
    assert_eq!(u64::from(steps), FIRST_ITERATION_AT_OR_PAST_DEADLINE / 2);
    assert_eq!(batched_idle_instructions(), 0);
    assert_eq!(reached, FIRST_ITERATION_AT_OR_PAST_DEADLINE);
}

#[test]
fn an_interrupt_unmasked_on_the_way_into_the_spin_is_taken_after_one_iteration() {
    let mut bytes = crate::test_support::process_lifetime_rdram_with_len(0x1000);
    let thread_id = boot_spin(&mut bytes, NOP, 4096);
    with_executor(|executor| executor.restore_cp0_clock(0, 0, true));
    STATUS_ON_ENTRY.with(|status| status.set(Some(1 | CpuInterruptLine::TIMER.cause_bit())));
    VECTORED_AT.with(|at| at.set(None));
    let start = crate::sim_time();
    let mut steps = 0;
    while !crate::is_thread_dead(thread_id) {
        assert!(crate::run_one_step(), "executor stalled before the vector");
        steps += 1;
        assert!(steps < 8, "the pending timer interrupt was never taken");
    }
    assert_eq!(
        VECTORED_AT.with(Cell::get),
        Some(start + 2),
        "a per-iteration run takes IP7 at the top of the turn after one iteration"
    );
}

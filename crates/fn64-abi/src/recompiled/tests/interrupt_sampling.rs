//! GuestKernel takes a pending RCP interrupt at the instruction that makes it
//! takeable -- an ERET into an enabled context, or an MI_MASK store that
//! raises IP2 with Status already enabled -- before the code after it runs
//! (#389).

use super::*;

use std::cell::Cell;

const BANK: BankId = BankId::new(0x0389);
const VECTOR: GuestPc = GuestPc::new(0x8000_0180);
const DISPATCH: GuestPc = GuestPc::new(0x8000_0200);
const UNMASK: GuestPc = GuestPc::new(0x8000_0280);
const THREAD: GuestPc = GuestPc::new(0x8000_0300);
const MI_MASK: u64 = 0xffff_ffff_a430_000c;
const MI_MASK_SET_PI: u32 = 1 << 9;
const STATUS_IE: u32 = 1;
const STATUS_EXL: u32 = 1 << 1;
const STATUS_IM2: u32 = 1 << 10;

thread_local! {
    /// Set when the thread body runs; stands for its `osSetEventMesg`.
    static THREAD_RAN: Cell<bool> = const { Cell::new(false) };
    /// `(thread body already ran, EPC)` when the vector was entered.
    static VECTORED: Cell<Option<(bool, u32)>> = const { Cell::new(None) };
}

fn runner(
    entry: ExecutionKey,
    _budget: InstructionBudget,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
) -> BlockRun {
    match entry.pc {
        // The tail of a dispatcher: restore an enabled context, then ERET.
        DISPATCH => {
            ctx.cop0_status = STATUS_IE | STATUS_IM2 | STATUS_EXL;
            ctx.cop0_epc = THREAD.sign_extended();
            let target = ctx.exception_return_pc();
            BlockRun::new(
                BlockExit::ResolveTransfer {
                    source_bank: BANK,
                    target_pc: GuestPc::new(target),
                },
                1,
            )
        }
        // Enable IE|IM2 while MI masks PI, then unmask PI with one store.
        UNMASK => {
            ctx.cop0_status = STATUS_IE | STATUS_IM2;
            assert_eq!(mem.try_store_w_translated(ctx, MI_MASK, MI_MASK_SET_PI), Ok(()));
            BlockRun::new(
                BlockExit::ResolveTransfer {
                    source_bank: BANK,
                    target_pc: THREAD,
                },
                2,
            )
        }
        THREAD => {
            THREAD_RAN.with(|ran| ran.set(true));
            BlockRun::new(BlockExit::ThreadReturn, 1)
        }
        VECTOR => {
            VECTORED.with(|at| at.set(Some((THREAD_RAN.with(Cell::get), ctx.cop0_epc as u32))));
            BlockRun::new(BlockExit::ThreadReturn, 1)
        }
        pc => panic!("interrupt-sampling program has no block at {pc}"),
    }
}

fn lookup(pc: GuestPc) -> Result<ExecutionKey, CpuFault> {
    assert!(matches!(pc, VECTOR | DISPATCH | UNMASK | THREAD), "{pc}");
    Ok(ExecutionKey::new(BANK, pc))
}

fn transfer_lookup(_source: BankId, pc: GuestPc) -> Result<ExecutionKey, CpuFault> {
    lookup(pc)
}

/// Run `entry` under GuestKernel with the given MI mask and MI PI either left
/// pending by an earlier raw DMA or clear, until the thread returns; reports
/// what the vector saw.
fn run_from(entry: GuestPc, mi_mask: u32, pending: bool) -> Option<(bool, u32)> {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    crate::configure_kernel_authority(fn64_runtime::KernelAuthority::guest_kernel());
    with_host(|host| *host = crate::HostState::default());
    THREAD_RAN.with(|ran| ran.set(false));
    VECTORED.with(|at| at.set(None));
    let bytes = crate::test_support::process_lifetime_rdram_with_len(0x1000);
    let boot = test_boot_context(entry);
    crate::pi::set_mi_interrupt_mask(mi_mask);
    if pending {
        crate::pi::raise_device_interrupt(fn64_runtime::InterruptSource::Pi);
    }
    let mut program = BlockProgram::new();
    program
        .register(
            CodeBank::new(BANK, VECTOR, vec![0; 0x80]).unwrap(),
            GeneratedBankRunner::new(BANK, runner),
        )
        .unwrap();
    let thread_id = 0x0389;
    // SAFETY: `bytes` outlives every step driven below; the next test replaces
    // the executor that owns the thread.
    unsafe {
        boot_thread0_block_program(
            bytes.as_mut_ptr(),
            bytes.len(),
            program,
            ExecutionKey::new(BANK, entry),
            boot,
            lookup,
            transfer_lookup,
            InstructionBudget::new(4096).unwrap(),
            thread_id,
            10,
        );
    }
    let mut steps = 0;
    while !crate::is_thread_dead(thread_id) {
        assert!(crate::run_one_step(), "executor stalled");
        steps += 1;
        assert!(steps < 8, "thread never returned");
    }
    VECTORED.with(Cell::get)
}

fn run_with_pi_pending(pending: bool) -> Option<(bool, u32)> {
    run_from(DISPATCH, fn64_runtime::InterruptSource::Pi.bit(), pending)
}

#[test]
fn a_pending_rcp_interrupt_is_taken_at_the_eret_that_unmasks_it() {
    assert_eq!(
        run_with_pi_pending(true),
        Some((false, THREAD.get())),
        "the vector must run before the thread body, with EPC at the ERET target"
    );
}

#[test]
fn an_eret_with_no_pending_line_runs_the_thread_without_an_interrupt() {
    assert_eq!(run_with_pi_pending(false), None);
    assert!(THREAD_RAN.with(Cell::get));
}

#[test]
fn an_mi_mask_store_that_raises_ip2_under_an_enabled_status_is_taken_before_the_next_block() {
    assert_eq!(
        run_from(UNMASK, 0, true),
        Some((false, THREAD.get())),
        "the unmask raised IP2 with IE|IM2 already set; the slice must not run on"
    );
}

#[test]
fn session_reset_clears_the_interrupt_window_probes() {
    fn line_high() -> bool {
        true
    }
    fn64_cpu_runtime::set_rcp_interrupt_line(Some(line_high));
    fn64_cpu_runtime::set_held_thread_switch(Some(line_high));

    crate::recompiled::reset_for_session();

    assert!(fn64_cpu_runtime::set_rcp_interrupt_line(None).is_none());
    assert!(fn64_cpu_runtime::set_held_thread_switch(None).is_none());
}

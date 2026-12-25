// Runs one program in one lane. The interpreter test includes this file, and so
// does the source that the native test compiles.

const VRAM: u32 = 0x8000_1000;
/// A page of KUSEG that entry 0 maps to physical 0x2000.
const MAPPED: u64 = 0x0040_0000;
/// A KUSEG address that entry 1 maps to physical 0x7fff_fff8.
const PI_END_MAPPED: u64 = 0x0060_0ff8;

thread_local! {
    static SENT: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

fn device_read(vaddr: u64) -> Option<u32> {
    Some(vaddr as u32)
}

fn device_write(vaddr: u64, value: u32) -> bool {
    SENT.with_borrow_mut(|sent| *sent += &format!(", {value:#x} sent to {vaddr:#x}"));
    true
}

/// A context whose read-only and hardware-owned bits are not zero.
fn context(status: u32, args: [u64; 4]) -> RecompContext {
    let mut ctx = RecompContext::new();
    ctx.set_r(2, 0x2222_2222_2222_2222);
    ctx.set_r(3, 0x3333_3333_3333_3333);
    for (reg, value) in (4..).zip(args) {
        ctx.set_r(reg, value);
    }
    ctx.set_r(8, 31);
    ctx.set_r(31, 0xffff_ffff_8000_9000);
    ctx.cop0_status = status;
    ctx.cop0_context = 0x0055_5550;
    ctx.cop0_badvaddr = 0x4444_3333_2222_1111;
    ctx.cop0_cause = 0xb000_fc7c;
    ctx.cop0_xcontext = 0x0000_0001_5555_5550;
    ctx.tlb_entries.write(
        0,
        TlbEntryRaw {
            page_mask: 0,
            entry_hi: MAPPED,
            entry_lo0: 0x2 << 6 | 0b111,
            entry_lo1: 0x3 << 6 | 0b111,
        },
    );
    ctx.tlb_entries.write(
        1,
        TlbEntryRaw {
            page_mask: 0,
            entry_hi: PI_END_MAPPED & !0x1fff,
            entry_lo0: 0x7_ffff << 6 | 0b111,
            entry_lo1: 0x7_ffff << 6 | 0b111,
        },
    );
    ctx
}

/// How the run ended, then all registers, on one line each.
fn report<E: std::fmt::Debug>(
    status: u32,
    args: [u64; 4],
    words: &[u32],
    run: impl FnOnce(
        ExecutionKey,
        InstructionBudget,
        &mut RecompContext,
        &mut Rdram,
    ) -> Result<BlockRun, E>,
) -> (String, String) {
    let mut ctx = context(status, args);
    let mut storage = vec![0u8; 0x4000];
    for (vaddr, &word) in (0xffff_ffff_0000_0000 | u64::from(VRAM)..)
        .step_by(4)
        .zip(words)
    {
        Rdram::new(&mut storage).store_w(vaddr, word);
    }
    fn64_cpu_runtime::set_mmio_hooks(Some(device_read), Some(device_write));
    SENT.take();
    // The program is in the instruction cache, because the interpreter does not
    // charge the fetches that other lanes do.
    fn64_cpu_runtime::cpi::reset_icache();
    fn64_cpu_runtime::cpi::block_fetch_cost(VRAM, VRAM & 0x1fff_ffff, 16);
    // A read of Count sees the stalls that earlier runs in this thread booked.
    fn64_cpu_runtime::runtime::take_mmio_stall_cycles();
    let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run(
            ExecutionKey::new(BankId::new(BANK), GuestPc::new(VRAM)),
            InstructionBudget::new(128).unwrap(),
            &mut ctx,
            &mut Rdram::new(&mut storage),
        )
    }));
    let registers = format!("{:?}", ctx.evidence_snapshot_v1());
    let written = match ctx.take_cop0_timing_writes() {
        (_, Some(compare)) if compare.cycles != 0 => {
            format!(
                " with Compare {:#x} after {}",
                compare.value, compare.cycles
            )
        }
        _ => String::new(),
    };
    let stalled = fn64_cpu_runtime::runtime::take_mmio_stall_cycles();
    let written = format!("{written}{} stalled {stalled}", SENT.take());
    let end = match ended {
        Ok(Ok(run)) => match run.exit {
            BlockExit::ResolveTransfer { target_pc, .. }
            | BlockExit::Transfer(ExecutionKey { pc: target_pc, .. }) => {
                format!(
                    "{:#x} {:#x} to {:#x}{written}",
                    ctx.r(2),
                    ctx.r(3),
                    target_pc.get()
                )
            }
            BlockExit::WideTransfer { .. } => format!(
                "{:#x} {:#x} to {:#x} with ra {:#x}{written}",
                ctx.r(2),
                ctx.r(3),
                ctx.wide_pc.unwrap().get(),
                ctx.r(31)
            ),
            BlockExit::ResolveCall {
                target_pc, resume, ..
            } => format!(
                "{:#x} calls {:#x} from {:#x} with ra {:#x}{written}",
                ctx.r(2),
                target_pc.get(),
                resume.pc.get(),
                ctx.r(31)
            ),
            BlockExit::Fault(
                fault @ CpuFault {
                    at,
                    kind:
                        CpuFaultKind::Exception {
                            exception,
                            epc,
                            coprocessor,
                            ..
                        },
                },
            ) => {
                fault.enter_exception(&mut ctx);
                let fcsr = match exception {
                    CpuException::FloatingPoint => format!(" fcsr {:#x}", ctx.read_fcr(31)),
                    _ => String::new(),
                };
                format!(
                    "{exception:?} {coprocessor:?} at {:#x} epc {:#x} cause {:#x} after {}{fcsr}{written}",
                    at.pc.get(),
                    epc.get(),
                    ctx.cop0_cause,
                    run.instructions
                )
            }
            exit => format!("{exit:?}"),
        },
        Ok(Err(error)) => format!("{error:?}"),
        Err(_) => "host panic".to_owned(),
    };
    (end, registers)
}

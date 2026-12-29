// Runs one program in one lane. The interpreter test includes this file, and so
// does the source that the native test compiles.

const VRAM: u32 = 0x8000_1000;
/// A page of KUSEG that entry 0 maps to physical 0x2000.
const MAPPED: u64 = 0x0040_0000;
/// A KUSEG address that entry 1 maps to physical 0x7fff_fff8.
const PI_END_MAPPED: u64 = 0x0060_0ff8;
/// Where entry 2 maps [`VRAM`], for code outside kernel mode.
#[allow(dead_code)]
const MAPPED_VRAM: u32 = 0x0050_3000;
/// Pages of entries 3 up, all mapped to physical 0x2000. Each entry matches
/// other upper bits of an address.
const UPPER_PAGES: [u64; 6] = [
    0xffff_ffff_0042_0000,
    0x4000_0000_0044_0000,
    0x0000_0001_0046_0000,
    0x1234_5678_0048_0000,
    0xffff_ffff_c000_2000,
    0x0000_0000_c000_4000,
];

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
    let pages = [(MAPPED_VRAM.into(), 0x0)]
        .into_iter()
        .chain(UPPER_PAGES.map(|page| (page, 0x2)));
    for (index, (page, frame)) in (2..).zip(pages) {
        ctx.tlb_entries.write(
            index,
            TlbEntryRaw {
                page_mask: 0,
                entry_hi: page & 0xc000_00ff_ffff_e000,
                entry_lo0: frame << 6 | 0b111,
                entry_lo1: (frame + 1) << 6 | 0b111,
            },
        );
    }
    ctx
}

/// How the run ended, then all registers, on one line each.
fn report<E: std::fmt::Debug>(
    status: u32,
    args: [u64; 4],
    words: &[u32],
    mut run: impl FnMut(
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
        let mut mem = Rdram::new(&mut storage);
        let first = run(
            ExecutionKey::new(BankId::new(BANK), GuestPc::new(VRAM)),
            InstructionBudget::new(128).unwrap(),
            &mut ctx,
            &mut mem,
        )?;
        // A Count write now returns to the clock. Keep the same instruction
        // origin for the register probes that follow it in this program.
        if let BlockExit::Checkpoint(next) = first.exit {
            if ctx.evidence_snapshot_v1().cop0_count_write.is_some() {
                ctx.settle_count_write_turn();
                return fn64_cpu_runtime::with_mmio_turn(first.instructions, || {
                    run(next, InstructionBudget::new(128 - first.instructions).unwrap(), &mut ctx, &mut mem)
                });
            }
        }
        Ok(first)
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
                            bad_vaddr,
                            ..
                        },
                },
            ) => {
                fault.enter_exception(&mut ctx);
                let fcsr = match exception {
                    CpuException::FloatingPoint => format!(" fcsr {:#x}", ctx.read_fcr(31)),
                    _ => String::new(),
                };
                let fields = match bad_vaddr {
                    Some(_) => format!(
                        " fields {:#x} {:#x} {:#x} {:#x}",
                        ctx.cop0_badvaddr, ctx.cop0_context, ctx.cop0_xcontext, ctx.cop0_entry_hi
                    ),
                    None => String::new(),
                };
                format!(
                    "{exception:?} {coprocessor:?} at {:#x} epc {:#x} cause {:#x} after {}{fcsr}{written}{fields}",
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

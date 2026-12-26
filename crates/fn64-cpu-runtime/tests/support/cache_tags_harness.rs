use fn64_cpu_runtime::step::{CodeAddress, Stepped, SteppedWord};
use fn64_cpu_runtime::{
    cpi, BankId, BlockExit, BlockProgram, BlockRun, CodeBank, CpuException, CpuFault,
    CpuFaultKind, DynamicMappedUnitCatalogV1, ExecutionKey, GeneratedBankRunner, GuestPc,
    InstructionBudget, ProgramError, Rdram, RecompContext, TlbEntryRaw,
};

type AotRunner = fn(ExecutionKey, InstructionBudget, &mut RecompContext, &mut Rdram) -> BlockRun;
type Fault = Option<(CpuException, u64, u32, bool)>;

/// Where the program returns to: nothing is there.
const RETURN: u32 = 0x8000_3000;
const BANK: BankId = BankId::new(1);

#[derive(Clone, Copy, Debug)]
enum Lane {
    Interpreter,
    Dynamic,
    Generated(AotRunner),
    Fixed(AotRunner, bool),
    Stepper,
}

#[derive(Debug, PartialEq)]
struct Outcome {
    /// `$t0`, `$t1`, TagLo.
    result: [u32; 3],
    fault: Fault,
    /// A chain of jumps books an instruction as a stall cycle.
    cycles: u32,
    count: Option<u32>,
    random: u32,
    tags: Vec<u32>,
}

fn context(operands: [u64; 4]) -> RecompContext {
    let mut ctx = RecompContext::new();
    ctx.initialize_invalid_tlb_entries();
    ctx.tlb_entries.write(
        0,
        TlbEntryRaw {
            page_mask: 0,
            entry_hi: 0x0040_2000,
            // Valid, writable, cached, global.
            entry_lo0: 0x5 << 6 | 3 << 3 | 7,
            entry_lo1: 0x5 << 6 | 3 << 3 | 7,
        },
    );
    ctx.set_r(4, operands[0]);
    ctx.set_r(5, operands[1]);
    ctx.set_r(8, operands[2]);
    ctx.cop0_tag_lo = operands[3] as u32;
    ctx.set_r32(31, RETURN as i32);
    ctx
}

fn fault_of(fault: CpuFault) -> Fault {
    match fault.kind {
        CpuFaultKind::Exception { exception, epc, branch_delay, bad_vaddr, .. } => {
            Some((exception, bad_vaddr.unwrap(), epc.get(), branch_delay))
        }
        other => panic!("not an exception: {other:?}"),
    }
}

fn next_pc(exit: &BlockExit) -> u32 {
    match *exit {
        BlockExit::Checkpoint(key) | BlockExit::Transfer(key) => key.pc.get(),
        BlockExit::ResolveTransfer { target_pc, .. } => target_pc.get(),
        ref other => panic!("unexpected exit {other:?}"),
    }
}

fn run(lane: Lane, words: &[u32], operands: [u64; 4]) -> Outcome {
    run_at(PC, lane, words, operands)
}

fn run_at(entry: u32, lane: Lane, words: &[u32], operands: [u64; 4]) -> Outcome {
    execute(entry, lane, words, operands, None)
}

fn execute(entry: u32, lane: Lane, words: &[u32], operands: [u64; 4], mut cuts: Option<u32>) -> Outcome {
    let mut storage = vec![0u8; 0x8000];
    for (k, word) in words.iter().enumerate() {
        let at = (PC & 0x1FFF_FFFF) as usize + 4 * k;
        storage[at..at + 4].copy_from_slice(&word.to_le_bytes());
    }
    let mut mem = Rdram::new(&mut storage);
    let mut ctx = context(operands);
    let mut catalog = DynamicMappedUnitCatalogV1::new([0x5A; 32]).unwrap();
    cpi::set_issue_timing(matches!(lane, Lane::Stepper).then_some(cpi::TransferPolicy::Clear));
    cpi::reset_caches();
    fn64_cpu_runtime::take_mmio_stall_cycles();
    let mut code = fn64_cpu_runtime::CodeCatalog::new();
    if cuts.is_some() {
        // run_bank has no fetch model. Hold the code hot in every lane so
        // the only stalls in these independent loads are data transfers.
        cpi::block_fetch_cost(PC, PC & 0x1fff_ffff, words.len() as u32);
        code.register(CodeBank::new(BANK, GuestPc::new(PC), words.to_vec()).unwrap()).unwrap();
    }
    let (mut pc, mut instructions, mut stall, mut fault) = (entry, 0, 0, None);
    let mut fixed_native_turns = 0u32;
    let mut slot = None;
    while pc != RETURN {
        let entry = ExecutionKey::new(BANK, GuestPc::new(pc));
        let budget = InstructionBudget::new(cuts.as_mut().map_or(128, |seed| {
            *seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            2 + (*seed >> 16) % 5
        })).unwrap();
        let run = match lane {
            Lane::Interpreter => fn64_cpu_runtime::run_bank(
                &code, BANK, entry, budget, &mut ctx, &mut mem,
            ).unwrap(),
            Lane::Dynamic => {
                catalog
                    .activate_and_run_basic_block_view(
                        entry, budget, &mut ctx, &mut mem, |_| false, |_| false,
                    )
                    .unwrap()
                    .run
            }
            Lane::Generated(runner) => runner(entry, budget, &mut ctx, &mut mem),
            Lane::Fixed(runner, _) => {
                let run = runner(entry, budget, &mut ctx, &mut mem);
                if matches!(
                    run.exit,
                    BlockExit::Fault(CpuFault {
                        kind: CpuFaultKind::MissingAotEntry,
                        ..
                    })
                ) {
                    catalog
                        .activate_and_run_basic_block_view(
                            entry, budget, &mut ctx, &mut mem, |_| false, |_| false,
                        )
                        .unwrap()
                        .run
                } else {
                    fixed_native_turns += 1;
                    run
                }
            }
            Lane::Stepper => {
                let fetched = match slot.take() {
                    Some(slot) => SteppedWord::fetch_slot(&ctx, &mem, slot),
                    None => {
                        let at = CodeAddress::current(&ctx, GuestPc::new(pc));
                        SteppedWord::fetch(&ctx, &mem, BANK, at)
                    }
                };
                let word = match fetched {
                    Ok(word) => word,
                    // The attempt counts as an instruction, as in the other lanes.
                    Err(raised) => {
                        instructions += 1;
                        fault = fault_of(raised);
                        break;
                    }
                };
                stall += word.issue(&ctx, &mem);
                match word.execute(&mut ctx, &mut mem) {
                    Stepped::Done(run) => run,
                    Stepped::Branch(pending) if pending.annulled() => {
                        stall += pending.annulled_refill(&ctx, &mem);
                        instructions += 1;
                        pending.annul(&mut ctx)
                    }
                    Stepped::Branch(pending) => {
                        instructions += 1;
                        slot = Some(pending);
                        continue;
                    }
                }
            }
        };
        instructions += run.instructions;
        if let BlockExit::Fault(raised) = run.exit {
            fault = fault_of(raised);
            break;
        }
        pc = next_pc(&run.exit);
    }
    if let Lane::Fixed(_, expect_native) = lane {
        if expect_native {
            assert!(fixed_native_turns > 0, "fixed-turn shard did not execute natively");
        }
    }
    let count = cuts.map(|_| ctx.read_cop0_count_interior(instructions));
    stall += fn64_cpu_runtime::take_mmio_stall_cycles();
    Outcome {
        result: [ctx.r_u32(8), ctx.r_u32(9), ctx.cop0_tag_lo],
        fault,
        cycles: instructions + stall,
        count,
        random: ctx.cop0_random(),
        tags: cpi::icache_tags().to_vec(),
    }
}

#[allow(clippy::too_many_arguments)]
fn check(
    name: &str,
    words: &[u32],
    operands: [u64; 4],
    result: [u32; 3],
    fault: Fault,
    misses: u32,
    dense: AotRunner,
    sparse: AotRunner,
    fixed: AotRunner,
    fixed_starts_natively: bool,
) {
    let stepper = run(Lane::Stepper, words, operands);
    println!("{name}");
    assert_eq!(stepper.result, result, "{name}: {:x?}", stepper.result);
    assert_eq!(stepper.fault, fault, "{name}");
    assert_eq!(stepper.cycles / MISS, misses, "{name}: {} cycles", stepper.cycles);
    for lane in [
        Lane::Dynamic,
        Lane::Generated(dense),
        Lane::Generated(sparse),
        Lane::Fixed(fixed, fixed_starts_natively),
    ] {
        assert_eq!(run(lane, words, operands), stepper, "{name}: {lane:?}");
    }
}

/// The same code in KSEG1, where each fetched word costs a bus read and the fetch at
/// a misaligned target costs none. Generated banks here are KSEG0 code.
fn check_uncached(words: &[u32], operands: [u64; 4]) {
    let at = PC | 0x2000_0000;
    let stepper = run_at(at, Lane::Stepper, words, operands);
    assert!(stepper.fault.is_some());
    assert_eq!(run_at(at, Lane::Dynamic, words, operands), stepper, "{words:x?}");
}

fn check_data(words: &[u32], misses: u32, dense: AotRunner, sparse: AotRunner, fixed: AotRunner) {
    let operands = [0xffff_ffff_8000_0200, 0xffff_ffff_a000_0200, 0, 0];
    let expected = words.len() as u32 + misses * 45;
    for seed in 0..32 {
        for lane in [
            Lane::Interpreter, Lane::Dynamic, Lane::Generated(dense),
            Lane::Generated(sparse), Lane::Fixed(fixed, true),
        ] {
            let outcome = execute(PC, lane, words, operands, Some(seed));
            assert_eq!(outcome.fault, None);
            assert_eq!(outcome.count, Some(expected / 2), "{lane:?} seed {seed}: {words:x?}");
            assert_eq!(outcome.cycles, expected, "{lane:?} seed {seed}: {words:x?}");
        }
    }
}

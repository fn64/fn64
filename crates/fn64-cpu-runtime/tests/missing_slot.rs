//! A branch at the end of a mapped page, whose slot is on a page with no valid
//! TLB entry. The branch comes first: it links, and only then does the fetch of
//! the slot raise the TLB exception. An untaken likely branch annuls its slot,
//! so nothing is raised.
//!
//! nemu64-test (MIT) `src/tests/tlb/exceptions.rs` at `747bf57c` ("TLB: Execute
//! mapped branch with has a non-mapped delay slot") has the JALR. The rest
//! follows from the VR4300 User's Manual: 3.2.3 has the branch before its slot,
//! and chapter 16 has each link written whether or not the branch is taken.

use fn64_cpu_runtime::cpi::{set_issue_timing, TransferPolicy};
use fn64_cpu_runtime::{
    run_mapped_bank, run_wide_unit, step, BankId, BlockExit, BlockRun, CpuFault,
    DynamicMappedErrorV1, DynamicMappedUnitCatalogV1, ExecutionKey, GeneratedBankRunner, GuestPc,
    InstructionBudget, MappedAotBlock, PhysicalCodeBank, PhysicalCodeCatalog, Rdram, RecompContext,
    TlbEntryRaw, WidePc,
};

const BANK: BankId = BankId::new(0x1150);
const PC: u32 = 0x0040_0ffc;
/// The same place 4 GB up, where only 64-bit code gets.
const WIDE_PC: u64 = 0x1_0040_0ffc;
const PHYSICAL: u32 = 0x1ffc;
const KX: u32 = 1 << 7;
const RANDOM: u8 = 1;

const RA: u8 = 31;
const A2: u8 = 6;

struct Case {
    name: &'static str,
    word: u32,
    /// The register that gets the link.
    link: Option<u8>,
    end: End,
}

#[derive(Clone, Copy, PartialEq)]
enum End {
    /// The slot raises TLBL.
    SlotFaults,
    Annuls,
    /// COP1 is off, and the branch needs it.
    BranchFaults,
}

const CASES: [Case; 14] = {
    use End::*;
    const fn case(name: &'static str, word: u32, link: Option<u8>, end: End) -> Case {
        Case {
            name,
            word,
            link,
            end,
        }
    }
    [
        case("jalr a2, v1", 0x0060_3009, Some(A2), SlotFaults),
        case("jr v1", 0x0060_0008, None, SlotFaults),
        case("j", 0x0810_0000, None, SlotFaults),
        case("jal", 0x0c10_0000, Some(RA), SlotFaults),
        case("beq, taken", 0x1000_0010, None, SlotFaults),
        case("bne, not taken", 0x1400_0010, None, SlotFaults),
        case("bgezal, taken", 0x0411_0010, Some(RA), SlotFaults),
        case("bltzal, not taken", 0x0410_0010, Some(RA), SlotFaults),
        case("beql, taken", 0x5000_0010, None, SlotFaults),
        case("bgezall, taken", 0x0413_0010, Some(RA), SlotFaults),
        case("bnel, not taken", 0x5400_0010, None, Annuls),
        case("bltzall, not taken", 0x0412_0010, Some(RA), Annuls),
        case("bc1f", 0x4500_0010, None, BranchFaults),
        case("bc1tl", 0x4503_0010, None, BranchFaults),
    ]
};

fn context(slot_is_valid: bool, base: u64) -> RecompContext {
    let mut ctx = RecompContext::new();
    ctx.initialize_invalid_tlb_entries();
    ctx.tlb_entries.write(
        0,
        TlbEntryRaw {
            page_mask: 0,
            entry_hi: base & !0x1fff,
            entry_lo0: 1 << 6 | 0b111,
            entry_lo1: 2 << 6 | 0b101 | u32::from(slot_is_valid) << 1,
        },
    );
    ctx.set_r(3, 0xffff_ffff_8000_2000);
    ctx.set_r(A2, 0x6666);
    ctx.set_r(RA, 0x3131);
    if base >> 32 != 0 {
        ctx.cop0_status = KX;
        ctx.wide_pc = WidePc::new(base);
    }
    ctx
}

fn memory(word: u32) -> Vec<u8> {
    let mut storage = vec![0; 0x4000];
    Rdram::new(&mut storage).store_w(0xffff_ffff_8000_0000 | u64::from(PHYSICAL), word);
    storage
}

fn physical_code(word: u32) -> PhysicalCodeCatalog {
    let mut catalog = PhysicalCodeCatalog::new();
    catalog
        .register(PhysicalCodeBank::new(BANK, PHYSICAL, vec![word, 0]).unwrap())
        .unwrap();
    catalog
}

fn fetch_fault(error: DynamicMappedErrorV1) -> BlockRun {
    match error {
        DynamicMappedErrorV1::Fetch {
            fault,
            attempted_instructions,
        } => BlockRun::new(BlockExit::Fault(fault), attempted_instructions),
        error => panic!("{error}"),
    }
}

/// How the lane left the branch, with the registers it may change.
fn report(run: BlockRun, mut ctx: RecompContext) -> String {
    let random = ctx.read_cop0(RANDOM);
    let registers = format!("ra {:#x} a2 {:#x} random {random}", ctx.r(RA), ctx.r(A2));
    let mut raise = |fault: CpuFault| {
        fault.enter_exception(&mut ctx).unwrap();
        format!(
            "raises {} epc {:#x} badvaddr {:#x} bd {}",
            ctx.cop0_cause >> 2 & 0x1f,
            ctx.cop0_epc,
            ctx.cop0_badvaddr,
            ctx.cop0_cause >> 31
        )
    };
    let end = match run.exit {
        BlockExit::Fault(fault) => raise(fault),
        BlockExit::ResolveTransfer { target_pc: pc, .. }
        | BlockExit::Checkpoint(ExecutionKey { pc, .. }) => {
            format!("goes to {:#x}", pc.sign_extended())
        }
        BlockExit::WideTransfer { .. } => format!("goes to {:#x}", ctx.wide_pc.unwrap().get()),
        exit => format!("{exit:?}"),
    };
    format!("{end} after {}, {registers}", run.instructions)
}

fn expected(case: &Case, pc: u64) -> String {
    let after = pc + 8;
    let (end, instructions, random) = match case.end {
        End::SlotFaults => (
            format!("raises 2 epc {pc:#x} badvaddr {:#x} bd 1", pc + 4),
            2,
            30,
        ),
        End::Annuls => (format!("goes to {after:#x}"), 2, 29),
        End::BranchFaults => (format!("raises 11 epc {pc:#x} badvaddr 0x0 bd 0"), 1, 31),
    };
    let linked = |register, old| {
        if case.link == Some(register) {
            after
        } else {
            old
        }
    };
    format!(
        "{end} after {instructions}, ra {:#x} a2 {:#x} random {random}",
        linked(RA, 0x3131),
        linked(A2, 0x6666),
    )
}

type Lane = fn(u32, InstructionBudget, &mut RecompContext, &mut Rdram<'_>) -> BlockRun;

fn dynamic_block(
    _: u32,
    budget: InstructionBudget,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
) -> BlockRun {
    let mut catalog = DynamicMappedUnitCatalogV1::new([0x5a; 32]).unwrap();
    let at = ExecutionKey::new(BANK, GuestPc::new(PC));
    match catalog.activate_and_run_basic_block_fast(at, budget, ctx, mem, |_| false, |_| false) {
        Ok(block) => {
            assert_eq!(block.unit_index, None);
            block.run
        }
        Err(error) => fetch_fault(error),
    }
}

fn dynamic_block_on_the_issue_clock(
    word: u32,
    budget: InstructionBudget,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
) -> BlockRun {
    set_issue_timing(Some(TransferPolicy::Carry));
    let run = dynamic_block(word, budget, ctx, mem);
    set_issue_timing(None);
    run
}

fn dynamic_unit(
    _: u32,
    budget: InstructionBudget,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
) -> BlockRun {
    let mut catalog = DynamicMappedUnitCatalogV1::new([0x5a; 32]).unwrap();
    let at = ExecutionKey::new(BANK, GuestPc::new(PC));
    let run = catalog
        .activate_and_run(at, budget, ctx, mem, |_| false)
        .map_or_else(fetch_fault, |unit| unit.run);
    if !matches!(run.exit, BlockExit::Fault(_)) {
        // The unit without a slot must not answer for the pair.
        let mut mapped = context(true, PC.into());
        let pair = catalog
            .activate_and_run(at, budget, &mut mapped, mem, |_| false)
            .unwrap();
        assert_eq!(pair.instructions.len(), 2);
    }
    run
}

fn interpreter(
    word: u32,
    budget: InstructionBudget,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
) -> BlockRun {
    run_mapped_bank(&physical_code(word), BANK, GuestPc::new(PC), budget, ctx, mem).unwrap()
}

fn compiled(
    word: u32,
    budget: InstructionBudget,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
) -> BlockRun {
    fn never(
        _: ExecutionKey,
        _: InstructionBudget,
        _: &mut RecompContext,
        _: &mut Rdram<'_>,
    ) -> BlockRun {
        panic!("the compiled pair ran without its slot")
    }
    let catalog = physical_code(word);
    let mapped = context(true, PC.into());
    let runner = GeneratedBankRunner::new(BANK, never);
    MappedAotBlock::new(&catalog, &mapped, BANK, GuestPc::new(PC), &[word, 0], runner)
        .unwrap()
        .run(&catalog, budget, ctx, mem)
}

fn stepper(
    _: u32,
    _: InstructionBudget,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
) -> BlockRun {
    let pc = step::CodeAddress::current(ctx, GuestPc::new(PC));
    let branch = step::SteppedWord::fetch(ctx, mem, BANK, pc).unwrap();
    let slot = match branch.execute(ctx, mem) {
        step::Stepped::Done(run) => return run,
        step::Stepped::Branch(slot) => slot,
    };
    if slot.annulled() {
        let run = slot.annul(ctx);
        return BlockRun::new(run.exit, 1 + run.instructions);
    }
    let fault = step::SteppedWord::fetch_slot(ctx, mem, slot).unwrap_err();
    BlockRun::new(BlockExit::Fault(fault), 2)
}

fn wide_unit(
    _: u32,
    _: InstructionBudget,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
) -> BlockRun {
    run_wide_unit(BANK, ctx, mem)
}

#[test]
fn a_branch_runs_before_the_fetch_of_its_slot_fails() {
    let lanes: [(&str, u64, Lane); 8] = [
        ("dynamic block", PC as u64, dynamic_block),
        (
            "dynamic block on the issue clock",
            PC as u64,
            dynamic_block_on_the_issue_clock,
        ),
        ("dynamic unit", PC as u64, dynamic_unit),
        ("mapped interpreter", PC as u64, interpreter),
        ("mapped compiled code", PC as u64, compiled),
        ("stepper", PC as u64, stepper),
        ("stepper on wide code", WIDE_PC, stepper),
        ("block clock on wide code", WIDE_PC, wide_unit),
    ];
    let mut wrong = String::new();
    for (lane, pc, run) in lanes {
        for case in &CASES {
            let mut storage = memory(case.word);
            let mut ctx = context(false, pc);
            let budget = InstructionBudget::new(16).unwrap();
            let ended = run(case.word, budget, &mut ctx, &mut Rdram::new(&mut storage));
            let (got, want) = (report(ended, ctx), expected(case, pc));
            if got != want {
                wrong += &format!("{lane}, {}: got {got}, want {want}\n", case.name);
            }
        }
    }
    assert!(wrong.is_empty(), "\n{wrong}");
}

#[test]
fn a_budget_of_one_instruction_does_not_start_the_branch() {
    let lanes: [(&str, Lane); 4] = [
        ("dynamic block", dynamic_block),
        (
            "dynamic block on the issue clock",
            dynamic_block_on_the_issue_clock,
        ),
        ("mapped interpreter", interpreter),
        ("mapped compiled code", compiled),
    ];
    for (lane, run) in lanes {
        for case in &CASES {
            let mut storage = memory(case.word);
            let mut ctx = context(false, PC.into());
            let budget = InstructionBudget::new(1).unwrap();
            let ended = run(case.word, budget, &mut ctx, &mut Rdram::new(&mut storage));
            assert_eq!(
                report(ended, ctx),
                format!("goes to {PC:#x} after 0, ra 0x3131 a2 0x6666 random 31"),
                "{lane}, {}",
                case.name
            );
        }
    }
}

//! One block, three CPU lanes, one guest time (#357, #410).
//!
//! The same block runs as a dynamic block, a dense AOT bank runner and a
//! sparse AOT bank runner. Each lane must retire the same instructions, book
//! the same `crate::cpi` stall and so reach the same CP0 Count, cold and
//! warm, cached and uncached.

use std::path::PathBuf;
use std::process::Command;

mod support;
use support::current_dev_interpreter_link_spec;

use fn64_cpu_runtime::BankId;
use fn64_cpu_runtime_codegen::{
    emit_bank_runner, emit_sparse_bank_runner, BankBlockInput, BankInput, LinkCallLowering,
    SparseBankInput,
};

/// Starts six words before a 32-byte line boundary, so it spans two lines,
/// within one 4 KiB page (a dynamic block stops at a page boundary).
const OFFSET: u32 = 0x17E8;
const WORDS: [u32; 10] = [
    0x8FA8_0000, // lw    t0, 0(sp)
    0x0108_4821, // addu  t1, t0, t0   load-use interlock: 1
    0x0109_0018, // mult  t0, t1       5 cycles: 4 extra
    0xAFA9_0004, // sw    t1, 4(sp)
    0x8FAA_0004, // lw    t2, 4(sp)    store, then memory op: 1
    0x240B_0001, // addiu t3, zero, 1
    0x240C_0002, // addiu t4, zero, 2
    0x240D_0003, // addiu t5, zero, 3
    0x1000_0010, // beq   zero, zero, +0x44
    0x016C_0019, // multu t3, t4       delay slot, 4 extra
];
const STATIC_STALL: u32 = 1 + 4 + 1 + 4;
const LINE_MISS: u32 = 19 + 30;
const UNCACHED_WORD: u32 = 9 + 30;

#[test]
fn one_block_books_the_same_guest_time_in_every_cpu_lane() {
    let mut emitted = String::new();
    for (name, base) in [("dense_kseg0", 0x8000_0000u32), ("dense_kseg1", 0xA000_0000)] {
        emitted.push_str(&emit_bank_runner(
            &BankInput {
                name,
                bank: BankId::new(1),
                vram: base | OFFSET,
                words: &WORDS,
            },
            LinkCallLowering::RuntimeResolved,
        ));
    }
    for (name, base) in [("sparse_kseg0", 0x8000_0000u32), ("sparse_kseg1", 0xA000_0000)] {
        emitted.push_str(&emit_sparse_bank_runner(
            &SparseBankInput {
                name,
                bank: BankId::new(1),
                blocks: &[BankBlockInput {
                    vram: base | OFFSET,
                    words: &WORDS,
                }],
                verify_live_words: false,
            },
            LinkCallLowering::RuntimeResolved,
        ));
    }

    let source = format!(
        r#"#![allow(unused_imports)]
use fn64_cpu_runtime::{{
    BankId, BlockExit, BlockProgram, BlockRun, CodeBank, CpuFault, CpuFaultKind, DynamicMappedUnitCatalogV1,
    ExecutionKey, GeneratedBankRunner, GuestPc, InstructionBudget, ProgramError, Rdram,
    RecompContext,
}};

{emitted}

type AotRunner = fn(ExecutionKey, InstructionBudget, &mut RecompContext, &mut Rdram) -> BlockRun;

const OFFSET: u32 = {OFFSET:#X};
const WORDS: [u32; 10] = {WORDS:?};

fn memory() -> Vec<u8> {{
    let mut storage = vec![0u8; 0x4000];
    for (k, word) in WORDS.iter().enumerate() {{
        let at = OFFSET as usize + 4 * k;
        // RDRAM storage is word-swapped: guest byte `a` lives at `a ^ 3`.
        storage[at..at + 4].copy_from_slice(&word.to_le_bytes());
    }}
    storage
}}

fn context() -> RecompContext {{
    let mut ctx = RecompContext::new();
    ctx.set_r(29, 0xFFFF_FFFF_8000_0100);
    ctx
}}

/// (branch target, retired, booked stall, CP0 Count at the block boundary)
type Outcome = (u32, u32, u32, u32);

fn finish(ctx: &RecompContext, run: BlockRun) -> Outcome {{
    let target = match run.exit {{
        BlockExit::Transfer(key) => key.pc.get(),
        BlockExit::ResolveTransfer {{ target_pc, .. }} => target_pc.get(),
        other => panic!("the block must end at its branch, got {{other:?}}"),
    }};
    let count = ctx.read_cop0_count_interior(run.instructions);
    (target, run.instructions, fn64_cpu_runtime::take_mmio_stall_cycles(), count)
}}

fn dynamic(base: u32, catalog: &mut DynamicMappedUnitCatalogV1) -> Outcome {{
    let mut storage = memory();
    let mut mem = Rdram::new(&mut storage);
    let mut ctx = context();
    let entry = ExecutionKey::new(BankId::new(1), GuestPc::new(base | OFFSET));
    let run = catalog
        .activate_and_run_basic_block_view(
            entry,
            InstructionBudget::new(128).unwrap(),
            &mut ctx,
            &mut mem,
            |_| false,
            |_| false,
        )
        .expect("the dynamic lane admits the block")
        .run;
    finish(&ctx, run)
}}

fn aot(base: u32, runner: AotRunner) -> Outcome {{
    let mut storage = memory();
    let mut mem = Rdram::new(&mut storage);
    let mut ctx = context();
    let entry = ExecutionKey::new(BankId::new(1), GuestPc::new(base | OFFSET));
    let run = runner(entry, InstructionBudget::new(128).unwrap(), &mut ctx, &mut mem);
    finish(&ctx, run)
}}

fn main() {{
    let mut catalog = DynamicMappedUnitCatalogV1::new([0x5A; 32]).unwrap();
    let lanes: [(&str, u32, Option<AotRunner>); 6] = [
        ("dynamic kseg0", 0x8000_0000, None),
        ("dense kseg0", 0x8000_0000, Some(dense_kseg0)),
        ("sparse kseg0", 0x8000_0000, Some(sparse_kseg0)),
        ("dynamic kseg1", 0xA000_0000, None),
        ("dense kseg1", 0xA000_0000, Some(dense_kseg1)),
        ("sparse kseg1", 0xA000_0000, Some(sparse_kseg1)),
    ];
    for (name, base, runner) in lanes {{
        let cached = base == 0x8000_0000;
        fn64_cpu_runtime::cpi::reset_caches();
        let run = |catalog: &mut DynamicMappedUnitCatalogV1| match runner {{
            None => dynamic(base, catalog),
            Some(runner) => aot(base, runner),
        }};
        let cold = run(&mut catalog);
        let warm = run(&mut catalog);
        let fetch = |hot: bool| if !cached {{ 10 * {UNCACHED_WORD} }} else if hot {{ 0 }} else {{ 2 * {LINE_MISS} }};
        for (label, outcome, hot) in [("cold", cold, false), ("warm", warm, true)] {{
            let data = if hot {{ 0 }} else {{ fn64_cpu_runtime::cpi::DCACHE_MISS_CYCLES }};
            let stall = {STATIC_STALL} + fetch(hot) + data;
            let target = base | (OFFSET + 8 * 4 + 4 + 0x40);
            assert_eq!(outcome, (target, 10, stall, (10 + stall) / 2), "{{name}} {{label}}");
        }}
    }}
    println!("cpi parity ok");
}}
"#,
        STATIC_STALL = STATIC_STALL,
        LINE_MISS = LINE_MISS,
        UNCACHED_WORD = UNCACHED_WORD,
    );

    run_harness("fn64_cpi_parity", &source, "cpi parity ok");
}

/// A turn that ends early books what it attempted, identically: a data
/// fault charges the faulting load (as the dynamic lane's `attempted` count
/// does), and a checkpoint before a branch pair charges no interlock into it.
#[test]
fn early_exits_book_the_same_guest_time_in_every_cpu_lane() {
    // (name, offset, words, budget, retired, static stall)
    let cases: [(&str, u32, &[u32], u32, u32, u32); 2] = [
        (
            "fault",
            0x1000,
            &[
                0x8FA8_0000, // lw    t0, 0(sp)
                0x0108_4821, // addu  t1, t0, t0   load-use interlock: 1
                0x0109_0018, // mult  t0, t1       4 extra
                0x8D6A_0000, // lw    t2, 0(t3)    TLB refill: t3 is unmapped KUSEG
            ],
            64,
            4,
            1 + 4,
        ),
        (
            "pair_checkpoint",
            0x1100,
            &[
                0x8FA8_0000, // lw    t0, 0(sp)
                0x1100_0004, // beq   t0, zero, +0x14   would interlock: 1
                0x0000_0000, // nop
            ],
            2,
            1,
            0,
        ),
    ];
    let mut emitted = String::new();
    let mut checks = String::new();
    for (name, offset, words, budget, retired, stall) in cases {
        emitted.push_str(&emit_bank_runner(
            &BankInput {
                name: &format!("dense_{name}"),
                bank: BankId::new(1),
                vram: 0x8000_0000 | offset,
                words,
            },
            LinkCallLowering::RuntimeResolved,
        ));
        emitted.push_str(&emit_sparse_bank_runner(
            &SparseBankInput {
                name: &format!("sparse_{name}"),
                bank: BankId::new(1),
                blocks: &[BankBlockInput {
                    vram: 0x8000_0000 | offset,
                    words,
                }],
                verify_live_words: false,
            },
            LinkCallLowering::RuntimeResolved,
        ));
        checks.push_str(&format!(
            "    check(\"{name}\", {offset:#X}, &{words:?}, {budget}, ({retired}, {stall} + {LINE_MISS} + fn64_cpu_runtime::cpi::DCACHE_MISS_CYCLES), dense_{name}, sparse_{name});\n"
        ));
    }
    let source = format!(
        r#"#![allow(unused_imports)]
use fn64_cpu_runtime::{{
    BankId, BlockExit, BlockProgram, BlockRun, CodeBank, CpuException, CpuFault, CpuFaultKind,
    DynamicMappedUnitCatalogV1, ExecutionKey, GeneratedBankRunner, GuestPc, InstructionBudget,
    ProgramError, Rdram, RecompContext,
}};

{emitted}

type AotRunner = fn(ExecutionKey, InstructionBudget, &mut RecompContext, &mut Rdram) -> BlockRun;

fn stop_pc(exit: &BlockExit) -> u32 {{
    match exit {{
        BlockExit::Checkpoint(key) => key.pc.get(),
        BlockExit::Fault(fault) => fault.at.pc.get(),
        other => panic!("expected an early exit, got {{other:?}}"),
    }}
}}

fn lane(offset: u32, words: &[u32], budget: u32, aot: Option<AotRunner>) -> (u32, u32, u32) {{
    let mut storage = vec![0u8; 0x4000];
    for (k, word) in words.iter().enumerate() {{
        let at = offset as usize + 4 * k;
        storage[at..at + 4].copy_from_slice(&word.to_le_bytes());
    }}
    let mut mem = Rdram::new(&mut storage);
    let mut ctx = RecompContext::new();
    ctx.set_r(29, 0xFFFF_FFFF_8000_0100);
    ctx.set_r(11, 0x0040_0000);
    let entry = ExecutionKey::new(BankId::new(1), GuestPc::new(0x8000_0000 | offset));
    let budget = InstructionBudget::new(budget).unwrap();
    fn64_cpu_runtime::cpi::reset_caches();
    let run = match aot {{
        Some(runner) => runner(entry, budget, &mut ctx, &mut mem),
        None => DynamicMappedUnitCatalogV1::new([0x5A; 32])
            .unwrap()
            .activate_and_run_basic_block_view(entry, budget, &mut ctx, &mut mem, |_| false, |_| false)
            .expect("the dynamic lane admits the block")
            .run,
    }};
    (stop_pc(&run.exit), run.instructions, fn64_cpu_runtime::take_mmio_stall_cycles())
}}

fn check(name: &str, offset: u32, words: &[u32], budget: u32, expected: (u32, u32), dense: AotRunner, sparse: AotRunner) {{
    let dynamic = lane(offset, words, budget, None);
    assert_eq!((dynamic.1, dynamic.2), expected, "{{name}} dynamic");
    assert_eq!(lane(offset, words, budget, Some(dense)), dynamic, "{{name}} dense");
    assert_eq!(lane(offset, words, budget, Some(sparse)), dynamic, "{{name}} sparse");
}}

fn main() {{
{checks}    println!("cpi early exits ok");
}}
"#
    );
    run_harness("fn64_cpi_early_exits", &source, "cpi early exits ok");
}

fn run_harness(name: &str, source: &str, ok: &str) {
    let out_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    let source_path = out_dir.join(format!("{name}.rs"));
    let binary_path = out_dir.join(name);
    std::fs::write(&source_path, source).expect("write parity harness source");
    let mut compile = Command::new(std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into()));
    compile.arg("--edition=2021").arg(&source_path);
    current_dev_interpreter_link_spec().apply_to_rustc(&mut compile);
    let compiled = compile
        .arg("-o")
        .arg(&binary_path)
        .output()
        .expect("invoke rustc for the parity harness");
    assert!(
        compiled.status.success(),
        "parity harness did not compile:\n{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let run = Command::new(&binary_path)
        .output()
        .expect("run the parity harness");
    assert!(
        run.status.success() && String::from_utf8_lossy(&run.stdout).contains(ok),
        "parity harness failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
}

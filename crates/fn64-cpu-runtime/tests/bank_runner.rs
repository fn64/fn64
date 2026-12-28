//! Compile-and-run gate for bank-qualified arbitrary-PC emission.

use std::path::PathBuf;
use std::process::Command;

mod support;
use support::current_dev_interpreter_link_spec;

use fn64_cpu_runtime::{BankId, BankWordKind};
use fn64_cpu_runtime_codegen::{
    classify_bank_words, emit_bank_runner, emit_dense_bank_shard_runner_function,
    emit_dense_bank_shard_runner_function_with_guarded_exits, emit_sparse_bank_runner,
    emit_sparse_bank_runner_function, BankBlockInput, BankInput, BankWordCatalog,
    DenseBankShardInput, DenseEmitError, LinkCallLowering, SparseBankInput,
};

const BASE: u32 = 0x8000_1000;
const WORDS: [u32; 6] = [
    0x2402_0001, // addiu $v0,$zero,1
    0x2442_0002, // addiu $v0,$v0,2
    0x1042_0001, // beq   $v0,$v0,0x80001010
    0x2404_0007, // addiu $a0,$zero,7 (delay)
    0x0100_0008, // jr    $t0
    0x2408_1234, // addiu $t0,$zero,0x1234 (delay; must not replace target)
];

#[test]
fn complete_bank_scan_keeps_unknown_and_control_words_explicit() {
    assert_eq!(
        classify_bank_words(&[0x2402_0001, 0x0100_0008, 0x7801_2345]),
        vec![
            BankWordKind::Straight,
            BankWordKind::ControlTransfer,
            BankWordKind::Unknown,
        ]
    );
}

#[test]
fn compact_catalog_resolves_only_aligned_pcs_in_its_bank() {
    let catalog = BankWordCatalog::new(BASE, &[0x2402_0001, 0x0100_0008, 0x7801_2345]);
    assert_eq!(catalog.len(), 3);
    assert_eq!(catalog.kind_at(BASE), Some(BankWordKind::Straight));
    assert_eq!(
        catalog.kind_at(BASE + 4),
        Some(BankWordKind::ControlTransfer)
    );
    assert_eq!(catalog.kind_at(BASE + 8), Some(BankWordKind::Unknown));
    assert_eq!(catalog.kind_at(BASE + 2), None);
    assert_eq!(catalog.kind_at(BASE - 4), None);
    assert_eq!(catalog.kind_at(BASE + 12), None);
    assert_eq!(catalog.kind_at_compact(BASE), Some(BankWordKind::Straight));
    assert_eq!(
        catalog.kind_at_compact(BASE + 4),
        Some(BankWordKind::ControlTransfer)
    );
    assert_eq!(catalog.kind_at_compact(BASE + 2), None);
    assert_eq!(catalog.runs().len(), 3);
}

#[test]
fn every_naturally_aligned_memory_family_emits_an_address_fault_check() {
    let i_type = |op: u32| (op << 26) | (4 << 21) | (2 << 16) | 1;
    let checked_loads = [0x21, 0x25, 0x23, 0x27, 0x30, 0x31, 0x37, 0x34, 0x35];
    let checked_stores = [0x29, 0x2B, 0x38, 0x39, 0x3F, 0x3C, 0x3D];
    let intentionally_unaligned = [
        0x20, 0x24, // LB/LBU
        0x22, 0x26, 0x1A, 0x1B, // LWL/LWR/LDL/LDR
        0x28, // SB
        0x2A, 0x2E, 0x2C, 0x2D, // SWL/SWR/SDL/SDR
    ];
    let words = checked_loads
        .iter()
        .chain(&checked_stores)
        .chain(&intentionally_unaligned)
        .copied()
        .map(i_type)
        .collect::<Vec<_>>();
    let emitted = emit_bank_runner(
        &BankInput {
            name: "run_memory_alignment_audit",
            bank: BankId::new(0xAB),
            vram: 0x8000_C000,
            words: &words,
        },
        LinkCallLowering::Pinned(&[]),
    );

    assert_eq!(
        emitted
            .matches("address_error(FaultSite::straight(expected_bank,")
            .count(),
        checked_loads.len() + checked_stores.len()
    );
    assert_eq!(
        emitted.matches("DataAccessKind::Load").count(),
        checked_loads.len()
    );
    assert_eq!(
        emitted.matches("DataAccessKind::Store").count(),
        checked_stores.len()
    );
    assert_eq!(
        emitted.matches("let effective_address =").count(),
        checked_loads.len() + checked_stores.len()
    );
}

/// Compile one emitted runner in an isolated process and return its stdout.
///
/// The process id separates concurrent test binaries; the monotonic key
/// separates parallel tests inside this binary even when their clocks have the
/// same resolution. Generated files therefore never overwrite one another.
fn compile_and_run(emitted: &str, main_body: &str) -> String {
    let source = format!(
        r#"#![allow(unused_imports)]
use fn64_cpu_runtime::{{
    finalize_executable_write_exit, run_bank, set_guest_write_boundary_observer,
    take_executable_write_boundary, BankId, BlockExit, BlockProgram, BlockRun, CodeBank,
    CodeCatalog, CodeSpan, CpuException, CpuFault, CpuFaultKind, ExecutionKey,
    GeneratedBankRunner, GuestPc, GuestWriteBoundary, GuestWriteEvent, InstructionBudget,
    ProgramError, Rdram, RecompContext, TlbEntryRaw,
}};

{emitted}

fn main() {{
{main_body}
}}
"#
    );

    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let key = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let process = std::process::id();
    let out_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    let source_path = out_dir.join(format!("fn64_bank_runner_{process}_{key}.rs"));
    let binary_path = out_dir.join(format!("fn64_bank_runner_{process}_{key}"));
    std::fs::write(&source_path, source).expect("write isolated bank-runner source");

    let link = current_dev_interpreter_link_spec();
    let mut compile_cmd = Command::new(std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into()));
    compile_cmd.arg("--edition=2021").arg(&source_path);
    link.apply_to_rustc(&mut compile_cmd);
    let compile = compile_cmd
        .arg("-o")
        .arg(&binary_path)
        .output()
        .expect("invoke rustc for isolated bank runner");
    assert!(
        compile.status.success(),
        "isolated bank runner did not compile:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&compile.stdout),
        String::from_utf8_lossy(&compile.stderr)
    );

    let run = Command::new(&binary_path)
        .output()
        .expect("run isolated bank runner");
    assert!(
        run.status.success(),
        "isolated bank runner failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    String::from_utf8_lossy(&run.stdout).into_owned()
}

#[test]
fn contiguous_and_sparse_runners_stop_after_executable_store() {
    let words = [
        0xac88_0000, // sw    $t0,0($a0)
        0x2402_0001, // addiu $v0,$zero,1 -- stale sentinel
        0x03e0_0008, // jr    $ra
        0x0000_0000, // nop
    ];
    let contiguous_bank = BankId::new(0xC100);
    let sparse_bank = BankId::new(0xC200);
    let contiguous = emit_bank_runner(
        &BankInput {
            name: "run_exec_write_contiguous",
            bank: contiguous_bank,
            vram: BASE,
            words: &words,
        },
        LinkCallLowering::Pinned(&[]),
    );
    let sparse_base = BASE + 0x100;
    let sparse = emit_sparse_bank_runner(
        &SparseBankInput {
            name: "run_exec_write_sparse",
            bank: sparse_bank,
            blocks: &[BankBlockInput {
                vram: sparse_base,
                words: &words,
            }],
            verify_live_words: false,
        },
        LinkCallLowering::Pinned(&[]),
    );
    let emitted = format!("{contiguous}\n{sparse}");
    compile_and_run(
        &emitted,
        &format!(
            r#"
fn executable_boundary(event: GuestWriteEvent) -> GuestWriteBoundary {{
    let (start, len) = event.range();
    let end = start + len;
    if start < 0x24 && end > 0x20 {{
        GuestWriteBoundary::ExecutableChanged
    }} else {{
        GuestWriteBoundary::Continue
    }}
}}

let mut bytes = vec![0u8; 0x100];
let mut mem = Rdram::new(&mut bytes);
set_guest_write_boundary_observer(Some(executable_boundary));

let mut contiguous_ctx = RecompContext::new();
contiguous_ctx.set_r(4, 0xffff_ffff_8000_0020);
contiguous_ctx.set_r(8, 0x1122_3344);
contiguous_ctx.set_r(31, 0xffff_ffff_8000_9000);
let stopped = run_exec_write_contiguous(
    ExecutionKey::new(BankId::new({}), GuestPc::new({BASE:#010x})),
    InstructionBudget::new(8).unwrap(),
    &mut contiguous_ctx,
    &mut mem,
);
assert_eq!(stopped.instructions, 1);
assert_eq!(contiguous_ctx.r(2), 0);
assert_eq!(mem.load_w(0xffff_ffff_8000_0020) as u32, 0x1122_3344);
assert_eq!(stopped.exit, BlockExit::ExecutableWrite {{
    source_bank: BankId::new({}),
    resume: ExecutionKey::new(BankId::new({}), GuestPc::new({:#010x})),
}});

// A non-overlapping store remains ordinary and the stale sentinel therefore
// executes in the same runner turn.
let mut ordinary_ctx = RecompContext::new();
ordinary_ctx.set_r(4, 0xffff_ffff_8000_0010);
ordinary_ctx.set_r(8, 0x5566_7788);
ordinary_ctx.set_r(31, 0xffff_ffff_8000_9000);
let ordinary = run_exec_write_contiguous(
    ExecutionKey::new(BankId::new({}), GuestPc::new({BASE:#010x})),
    InstructionBudget::new(8).unwrap(),
    &mut ordinary_ctx,
    &mut mem,
);
assert_eq!(ordinary_ctx.r(2), 1);
assert!(!matches!(ordinary.exit, BlockExit::ExecutableWrite {{ .. }}));

let mut sparse_ctx = RecompContext::new();
sparse_ctx.set_r(4, 0xffff_ffff_8000_0020);
sparse_ctx.set_r(8, 0x99aa_bbcc);
sparse_ctx.set_r(31, 0xffff_ffff_8000_9000);
let sparse_stopped = run_exec_write_sparse(
    ExecutionKey::new(BankId::new({}), GuestPc::new({sparse_base:#010x})),
    InstructionBudget::new(8).unwrap(),
    &mut sparse_ctx,
    &mut mem,
);
assert_eq!(sparse_stopped.instructions, 1);
assert_eq!(sparse_ctx.r(2), 0);
assert_eq!(sparse_stopped.exit, BlockExit::ExecutableWrite {{
    source_bank: BankId::new({}),
    resume: ExecutionKey::new(BankId::new({}), GuestPc::new({:#010x})),
}});
set_guest_write_boundary_observer(None);
"#,
            contiguous_bank.get(),
            contiguous_bank.get(),
            contiguous_bank.get(),
            BASE + 4,
            contiguous_bank.get(),
            sparse_bank.get(),
            sparse_bank.get(),
            sparse_bank.get(),
            sparse_base + 4,
        ),
    );
}

/// A control instruction that follows another control instruction is that
/// instruction's delay slot only when reached through it. Entered directly,
/// for instance as a branch target, it is an ordinary fetch with a delay slot
/// of its own. The dense and sparse runners must agree.
#[test]
fn sparse_and_dense_runners_execute_a_directly_entered_control_word_in_a_delay_slot_position() {
    let jal_target = BASE + 0x40;
    let words = [
        0x1000_0002,                                  // beq $zero,$zero,+2
        0x0c00_0000 | ((jal_target >> 2) & 0x03ff_ffff), // jal jal_target
        0x2404_0007,                                  // addiu $a0,$zero,7 (jal's delay slot)
    ];
    let bank = BankId::new(0xC400);
    let dense = emit_bank_runner(
        &BankInput {
            name: "run_entry_dense",
            bank,
            vram: BASE,
            words: &words,
        },
        LinkCallLowering::Pinned(&[]),
    );
    let sparse = emit_sparse_bank_runner(
        &SparseBankInput {
            name: "run_entry_sparse",
            bank,
            blocks: &[BankBlockInput {
                vram: BASE,
                words: &words,
            }],
            verify_live_words: false,
        },
        LinkCallLowering::Pinned(&[]),
    );
    let emitted = format!("{dense}\n{sparse}");
    compile_and_run(
        &emitted,
        &format!(
            r#"
let mut bytes = vec![0u8; 0x100];
let mut mem = Rdram::new(&mut bytes);
let entry = ExecutionKey::new(BankId::new({bank}), GuestPc::new({jal_pc:#010x}));

let mut dense_ctx = RecompContext::new();
let dense = run_entry_dense(entry, InstructionBudget::new(8).unwrap(), &mut dense_ctx, &mut mem);
let mut sparse_ctx = RecompContext::new();
let sparse = run_entry_sparse(entry, InstructionBudget::new(8).unwrap(), &mut sparse_ctx, &mut mem);

assert_eq!(dense.instructions, 2, "dense: jal and its delay slot retire");
assert_eq!(dense_ctx.r_u32(31), {link:#010x});
assert_eq!(dense_ctx.r_u32(4), 7);
assert!(!matches!(dense.exit, BlockExit::Fault(..)), "dense: {{:?}}", dense.exit);
assert_eq!(sparse.instructions, dense.instructions);
assert_eq!(sparse.exit, dense.exit);
assert_eq!(sparse_ctx.r_u32(31), dense_ctx.r_u32(31));
assert_eq!(sparse_ctx.r_u32(4), dense_ctx.r_u32(4));
"#,
            bank = bank.get(),
            jal_pc = BASE + 4,
            link = BASE + 12,
        ),
    );
}

#[test]
fn emitted_and_interpreted_delay_slot_store_choose_the_same_boundary() {
    let words = [
        0x1000_0002, // beq   $zero,$zero,+2
        0xac88_0000, // sw    $t0,0($a0) -- delay slot
        0x2402_0001, // addiu $v0,$zero,1 -- fallthrough sentinel
        0x2403_0002, // addiu $v1,$zero,2 -- selected target sentinel
    ];
    let bank = BankId::new(0xC300);
    let emitted = emit_bank_runner(
        &BankInput {
            name: "run_exec_write_delay",
            bank,
            vram: BASE,
            words: &words,
        },
        LinkCallLowering::Pinned(&[]),
    );
    compile_and_run(
        &emitted,
        &format!(
            r#"
fn executable_boundary(event: GuestWriteEvent) -> GuestWriteBoundary {{
    let (start, len) = event.range();
    if start < 0x24 && start + len > 0x20 {{
        GuestWriteBoundary::ExecutableChanged
    }} else {{
        GuestWriteBoundary::Continue
    }}
}}

let mut aot_bytes = vec![0u8; 0x100];
let mut aot_mem = Rdram::new(&mut aot_bytes);
let mut aot_ctx = RecompContext::new();
aot_ctx.set_r(4, 0xffff_ffff_8000_0020);
aot_ctx.set_r(8, 0x1122_3344);
set_guest_write_boundary_observer(Some(executable_boundary));
let aot = run_exec_write_delay(
    ExecutionKey::new(BankId::new({}), GuestPc::new({BASE:#010x})),
    InstructionBudget::new(8).unwrap(),
    &mut aot_ctx,
    &mut aot_mem,
);

let mut catalog = CodeCatalog::new();
catalog.register(CodeBank::new(
    BankId::new({}),
    GuestPc::new({BASE:#010x}),
    vec!{words:?},
).unwrap()).unwrap();
let mut interp_bytes = vec![0u8; 0x100];
let mut interp_mem = Rdram::new(&mut interp_bytes);
let mut interp_ctx = RecompContext::new();
interp_ctx.set_r(4, 0xffff_ffff_8000_0020);
interp_ctx.set_r(8, 0x1122_3344);
set_guest_write_boundary_observer(Some(executable_boundary));
let interpreted = run_bank(
    &catalog,
    BankId::new({}),
    ExecutionKey::new(BankId::new({}), GuestPc::new({BASE:#010x})),
    InstructionBudget::new(8).unwrap(),
    &mut interp_ctx,
    &mut interp_mem,
).unwrap();

assert_eq!(aot.instructions, 2);
assert_eq!(aot, interpreted);
assert_eq!(aot_ctx.r(2), interp_ctx.r(2));
assert_eq!(aot_ctx.r(3), interp_ctx.r(3));
assert_eq!(aot_ctx.r(8), interp_ctx.r(8));
assert_eq!(aot_mem.load_w(0xffff_ffff_8000_0020), interp_mem.load_w(0xffff_ffff_8000_0020));
assert_eq!(aot_ctx.r(2), 0);
assert_eq!(aot_ctx.r(3), 0);
assert_eq!(aot.exit, BlockExit::ExecutableWrite {{
    source_bank: BankId::new({}),
    resume: ExecutionKey::new(BankId::new({}), GuestPc::new({:#010x})),
}});
set_guest_write_boundary_observer(None);
"#,
            bank.get(),
            bank.get(),
            bank.get(),
            bank.get(),
            bank.get(),
            bank.get(),
            BASE + 12,
        ),
    );
}

#[test]
fn executable_delay_store_and_unaligned_runtime_transfer_match_across_lanes() {
    let words = [
        0x0120_0008, // jr    $t1
        0xac88_0000, // sw    $t0,0($a0) -- delay slot
        0x0120_8009, // jalr  $s0,$t1
        0xac88_0000, // sw    $t0,0($a0) -- delay slot
    ];
    let bank = BankId::new(0xC301);
    let emitted = emit_bank_runner(
        &BankInput {
            name: "run_exec_write_unaligned",
            bank,
            vram: BASE,
            words: &words,
        },
        LinkCallLowering::Pinned(&[]),
    );
    compile_and_run(
        &emitted,
        &format!(
            r#"
fn executable_boundary(event: GuestWriteEvent) -> GuestWriteBoundary {{
    let (start, len) = event.range();
    if start < 0x24 && start + len > 0x20 {{
        GuestWriteBoundary::ExecutableChanged
    }} else {{
        GuestWriteBoundary::Continue
    }}
}}

let words = vec!{words:?};
for entry_offset in [0u32, 8] {{
    for budget in [2u32, 3] {{
        let mut aot_bytes = vec![0u8; 0x100];
        let mut aot_mem = Rdram::new(&mut aot_bytes);
        let mut aot_ctx = RecompContext::new();
        aot_ctx.set_r(4, 0xffff_ffff_8000_0020);
        aot_ctx.set_r(8, 0x1122_3344);
        aot_ctx.set_r(9, 0xffff_ffff_8000_2002);
        set_guest_write_boundary_observer(Some(executable_boundary));
        let aot = run_exec_write_unaligned(
            ExecutionKey::new(BankId::new({}), GuestPc::new({BASE:#010x} + entry_offset)),
            InstructionBudget::new(budget).unwrap(),
            &mut aot_ctx,
            &mut aot_mem,
        );
        assert!(!take_executable_write_boundary());

        let mut catalog = CodeCatalog::new();
        catalog.register(CodeBank::new(
            BankId::new({}),
            GuestPc::new({BASE:#010x}),
            words.clone(),
        ).unwrap()).unwrap();
        let mut interp_bytes = vec![0u8; 0x100];
        let mut interp_mem = Rdram::new(&mut interp_bytes);
        let mut interp_ctx = RecompContext::new();
        interp_ctx.set_r(4, 0xffff_ffff_8000_0020);
        interp_ctx.set_r(8, 0x1122_3344);
        interp_ctx.set_r(9, 0xffff_ffff_8000_2002);
        set_guest_write_boundary_observer(Some(executable_boundary));
        let interpreted = run_bank(
            &catalog,
            BankId::new({}),
            ExecutionKey::new(BankId::new({}), GuestPc::new({BASE:#010x} + entry_offset)),
            InstructionBudget::new(budget).unwrap(),
            &mut interp_ctx,
            &mut interp_mem,
        ).unwrap();
        assert!(!take_executable_write_boundary());

        assert_eq!(aot, interpreted, "entry offset {{entry_offset}}, budget {{budget}}");
        assert_eq!(aot_ctx.r(16), interp_ctx.r(16));
        assert_eq!(aot_mem.load_w(0xffff_ffff_8000_0020), interp_mem.load_w(0xffff_ffff_8000_0020));
        let target = ExecutionKey::new(BankId::new({}), GuestPc::new(0x8000_2002));
        if budget == 2 {{
            assert_eq!(aot, BlockRun::new(BlockExit::Checkpoint(target), 2));
        }} else {{
            assert_eq!(aot.instructions, 3);
            assert_eq!(aot.exit, BlockExit::ExecutableWriteFault(
                CpuFault::instruction_address_error(target),
            ));
        }}
        if entry_offset == 8 {{
            assert_eq!(aot_ctx.r_u32(16), {:#010x});
        }}
    }}
}}
set_guest_write_boundary_observer(None);
"#,
            bank.get(),
            bank.get(),
            bank.get(),
            bank.get(),
            bank.get(),
            BASE + 16,
        ),
    );
}

#[test]
fn emitted_and_interpreted_tlb_translation_and_faults_are_identical() {
    let words = [
        0x8c82_0000, // lw $v0,0($a0)
        0xac83_0004, // sw $v1,4($a0)
        0x03e0_0008, // jr $ra
        0,
        0x1000_0001, // beq $zero,$zero,+1
        0x8c82_0000, // lw $v0,0($a0) -- delay slot
        0x03e0_0008, // jr $ra
        0,
    ];
    let bank = BankId::new(0xA5);
    let emitted = emit_bank_runner(
        &BankInput {
            name: "run_tlb_data_bank",
            bank,
            vram: BASE,
            words: &words,
        },
        LinkCallLowering::Pinned(&[]),
    );
    let stdout = compile_and_run(
        &emitted,
        r#"
    const WORDS: [u32; 8] = [
        0x8c82_0000, 0xac83_0004, 0x03e0_0008, 0,
        0x1000_0001, 0x8c82_0000, 0x03e0_0008, 0,
    ];
    let bank = BankId::new(0xA5);
    let code = CodeBank::new(bank, GuestPc::new(0x8000_1000), WORDS.to_vec()).unwrap();
    let mut catalog = CodeCatalog::new();
    catalog.register(code).unwrap();
    let budget = InstructionBudget::new(8).unwrap();

    let make_ctx = |entry_lo0: u32, install: bool| {
        let mut ctx = RecompContext::new();
        ctx.set_r(4, 0x0040_0000);
        ctx.set_r(3, 0xa1b2_c3d4);
        ctx.set_r(31, 0xffff_ffff_8000_9000);
        ctx.cop0_entry_hi = 0x0040_002a;
        if install {
            ctx.tlb_entries.write(
                7,
                TlbEntryRaw {
                    page_mask: 0,
                    entry_hi: 0x0040_002a,
                    entry_lo0,
                    entry_lo1: (1 << 6) | 0x6,
                },
            );
        }
        ctx
    };
    let compare = |entry: u32, entry_lo0: u32, install: bool, initial: [u8; 16]| {
        let key = ExecutionKey::new(bank, GuestPc::new(entry));
        let mut ictx = make_ctx(entry_lo0, install);
        let mut actx = make_ctx(entry_lo0, install);
        let mut imem = initial;
        let mut amem = initial;
        let irun = run_bank(
            &catalog,
            bank,
            key,
            budget,
            &mut ictx,
            &mut Rdram::new(&mut imem),
        ).unwrap();
        let arun = run_tlb_data_bank(
            key,
            budget,
            &mut actx,
            &mut Rdram::new(&mut amem),
        );
        assert_eq!(irun, arun);
        assert_eq!(ictx.gprs(), actx.gprs());
        assert_eq!(imem, amem);
        (arun, actx, amem)
    };

    let mut initial = [0u8; 16];
    initial[0..4].copy_from_slice(&0x1122_3344u32.to_ne_bytes());
    let (valid, valid_ctx, valid_mem) = compare(0x8000_1000, 0x6, true, initial);
    assert_eq!(valid.instructions, 4);
    assert_eq!(valid_ctx.r_u32(2), 0x1122_3344);
    assert_eq!(&valid_mem[4..8], &0xa1b2_c3d4u32.to_ne_bytes());

    let (refill, _, _) = compare(0x8000_1000, 0, false, initial);
    assert!(matches!(refill.exit, BlockExit::Fault(CpuFault {
        kind: CpuFaultKind::Exception {
            exception: CpuException::TlbRefillLoad,
            bad_vaddr: Some(0x0040_0000),
            ..
        }, ..
    })));
    assert_eq!(refill.instructions, 1);

    let (invalid, _, _) = compare(0x8000_1000, 0, true, initial);
    assert!(matches!(invalid.exit, BlockExit::Fault(CpuFault {
        kind: CpuFaultKind::Exception {
            exception: CpuException::TlbInvalidLoad,
            ..
        }, ..
    })));

    let (modified, _, unchanged) = compare(0x8000_1004, 0x2, true, initial);
    assert!(matches!(modified.exit, BlockExit::Fault(CpuFault {
        kind: CpuFaultKind::Exception {
            exception: CpuException::TlbModified,
            ..
        }, ..
    })));
    assert_eq!(modified.instructions, 1);
    assert_eq!(unchanged, initial);

    let (delay_refill, _, _) = compare(0x8000_1010, 0, false, initial);
    assert!(matches!(delay_refill.exit, BlockExit::Fault(CpuFault {
        at: ExecutionKey { pc, .. },
        kind: CpuFaultKind::Exception {
            exception: CpuException::TlbRefillLoad,
            epc,
            branch_delay: true,
            ..
        },
    }) if pc == GuestPc::new(0x8000_1014) && epc == GuestPc::new(0x8000_1010)));
    assert_eq!(delay_refill.instructions, 2);
    println!("tlb-data-differential-ok");
"#,
    );
    assert_eq!(stdout.trim(), "tlb-data-differential-ok");
}

#[test]
fn emitted_and_interpreted_extended_address_spaces_are_identical() {
    let words = [
        0x8c82_0000, // lw $v0,0($a0)
        0xac83_0004, // sw $v1,4($a0)
        0x03e0_0008, // jr $ra
        0,
    ];
    let bank = BankId::new(0xA6);
    let emitted = emit_bank_runner(
        &BankInput {
            name: "run_extended_data_bank",
            bank,
            vram: BASE,
            words: &words,
        },
        LinkCallLowering::Pinned(&[]),
    );
    let stdout = compile_and_run(
        &emitted,
        r#"
    const WORDS: [u32; 4] = [0x8c82_0000, 0xac83_0004, 0x03e0_0008, 0];
    const MAPPED: u64 = 0x0000_0012_3456_0000;
    const XKPHYS: u64 = 0x9000_0000_0000_0000;
    let bank = BankId::new(0xA6);
    let code = CodeBank::new(bank, GuestPc::new(0x8000_1000), WORDS.to_vec()).unwrap();
    let mut catalog = CodeCatalog::new();
    catalog.register(code).unwrap();
    let budget = InstructionBudget::new(8).unwrap();

    let make_ctx = |status: u32, address: u64, install: bool| {
        let mut ctx = RecompContext::new();
        ctx.cop0_status = status;
        ctx.cop0_entry_hi = 0x2a;
        ctx.set_r(4, address);
        ctx.set_r(3, 0xa1b2_c3d4);
        ctx.set_r(31, 0xffff_ffff_8000_9000);
        if install {
            ctx.tlb_entries.write(
                7,
                TlbEntryRaw {
                    page_mask: 0,
                    entry_hi: (address & 0xc000_00ff_ffff_e000) | 0x2a,
                    entry_lo0: 0x6,
                    entry_lo1: (1 << 6) | 0x6,
                },
            );
        }
        ctx
    };
    let compare = |status: u32, address: u64, install: bool, initial: [u8; 16]| {
        let key = ExecutionKey::new(bank, GuestPc::new(0x8000_1000));
        let mut ictx = make_ctx(status, address, install);
        let mut actx = make_ctx(status, address, install);
        let mut imem = initial;
        let mut amem = initial;
        let irun = run_bank(
            &catalog,
            bank,
            key,
            budget,
            &mut ictx,
            &mut Rdram::new(&mut imem),
        ).unwrap();
        let arun = run_extended_data_bank(
            key,
            budget,
            &mut actx,
            &mut Rdram::new(&mut amem),
        );
        assert_eq!(irun, arun);
        assert_eq!(ictx.gprs(), actx.gprs());
        assert_eq!(imem, amem);
        (arun, actx, amem)
    };

    let mut initial = [0u8; 16];
    initial[0..4].copy_from_slice(&0x1122_3344u32.to_ne_bytes());

    // User mode plus UX selects mapped XUSEG and compares the full VPN2 tag.
    let (mapped, mapped_ctx, mapped_mem) = compare((2 << 3) | (1 << 5), MAPPED, true, initial);
    assert_eq!(mapped.instructions, 4);
    assert_eq!(mapped_ctx.r_u32(2), 0x1122_3344);
    assert_eq!(&mapped_mem[4..8], &0xa1b2_c3d4u32.to_ne_bytes());

    let (refill, _, _) = compare((2 << 3) | (1 << 5), MAPPED, false, initial);
    assert!(matches!(refill.exit, BlockExit::Fault(CpuFault {
        kind: CpuFaultKind::Exception {
            exception: CpuException::XTlbRefillLoad,
            bad_vaddr: Some(MAPPED),
            ..
        }, ..
    })));
    assert_eq!(refill.instructions, 1);

    // Kernel KX reaches valid XKPHYS directly; the same VA is illegal in user mode.
    let (direct, direct_ctx, direct_mem) = compare(1 << 7, XKPHYS, false, initial);
    assert_eq!(direct.instructions, 4);
    assert_eq!(direct_ctx.r_u32(2), 0x1122_3344);
    assert_eq!(&direct_mem[4..8], &0xa1b2_c3d4u32.to_ne_bytes());

    let (address_error, _, unchanged) = compare((2 << 3) | (1 << 5), XKPHYS, false, initial);
    assert!(matches!(address_error.exit, BlockExit::Fault(CpuFault {
        kind: CpuFaultKind::Exception {
            exception: CpuException::AddressErrorLoad,
            bad_vaddr: Some(XKPHYS),
            ..
        }, ..
    })));
    assert_eq!(address_error.instructions, 1);
    assert_eq!(unchanged, initial);
    println!("extended-data-differential-ok");
"#,
    );
    assert_eq!(stdout.trim(), "extended-data-differential-ok");
}

#[test]
fn emitted_and_interpreted_doubleword_translation_register_moves_are_identical() {
    let words = [
        0x40a4_5000, // dmtc0 $a0,EntryHi
        0x4022_5000, // dmfc0 $v0,EntryHi
        0x40a5_a000, // dmtc0 $a1,XContext
        0x4023_a000, // dmfc0 $v1,XContext
        0x03e0_0008, // jr $ra
        0,
    ];
    let bank = BankId::new(0xA7);
    let emitted = emit_bank_runner(
        &BankInput {
            name: "run_doubleword_cop0_bank",
            bank,
            vram: BASE,
            words: &words,
        },
        LinkCallLowering::Pinned(&[]),
    );
    let stdout = compile_and_run(
        &emitted,
        r#"
    const WORDS: [u32; 6] = [
        0x40a4_5000, 0x4022_5000, 0x40a5_a000,
        0x4023_a000, 0x03e0_0008, 0,
    ];
    let bank = BankId::new(0xA7);
    let code = CodeBank::new(bank, GuestPc::new(0x8000_1000), WORDS.to_vec()).unwrap();
    let mut catalog = CodeCatalog::new();
    catalog.register(code).unwrap();
    let key = ExecutionKey::new(bank, GuestPc::new(0x8000_1000));
    let budget = InstructionBudget::new(8).unwrap();
    let mut ictx = RecompContext::new();
    let mut actx = RecompContext::new();
    for ctx in [&mut ictx, &mut actx] {
        ctx.set_r(4, 0x4000_0088_7654_3f5a);
        ctx.set_r(5, 0x1234_5678_9abc_def0);
        ctx.set_r(31, 0xffff_ffff_8000_9000);
    }
    let mut imem = [];
    let mut amem = [];
    let irun = run_bank(
        &catalog,
        bank,
        key,
        budget,
        &mut ictx,
        &mut Rdram::new(&mut imem),
    ).unwrap();
    let arun = run_doubleword_cop0_bank(
        key,
        budget,
        &mut actx,
        &mut Rdram::new(&mut amem),
    );
    assert_eq!(irun, arun);
    assert_eq!(ictx.gprs(), actx.gprs());
    assert_eq!(ictx.cop0_entry_hi, 0x4000_0088_7654_205a);
    assert_eq!(ictx.cop0_xcontext, 0x1234_5678_0000_0000);
    assert_eq!(ictx.r_u64(2), ictx.cop0_entry_hi);
    assert_eq!(ictx.r_u64(3), ictx.cop0_xcontext);
    println!("doubleword-cop0-differential-ok");
"#,
    );
    assert_eq!(stdout.trim(), "doubleword-cop0-differential-ok");
}

#[test]
fn emitted_random_and_tlbwr_use_explicit_instruction_order() {
    let words = [
        0x2402_001d, // addiu $v0,$zero,29
        0x4082_3000, // mtc0  $v0,Wired
        0x4200_0006, // tlbwr
        0x4003_0800, // mfc0  $v1,Random
        0x03e0_0008, // jr    $ra
        0x0000_0000, // nop
    ];
    let emitted = emit_bank_runner(
        &BankInput {
            name: "run_tlb_random_bank",
            bank: BankId::new(0xA4),
            vram: BASE,
            words: &words,
        },
        LinkCallLowering::Pinned(&[]),
    );
    let stdout = compile_and_run(
        &emitted,
        r#"
    let mut bytes = vec![];
    let mut mem = Rdram::new(&mut bytes);
    let mut ctx = RecompContext::new();
    ctx.set_r(31, 0xffff_ffff_8000_9000);
    ctx.cop0_entry_hi = 0x1234_500a;
    ctx.cop0_entry_lo0 = 0x46;
    ctx.cop0_entry_lo1 = 0x86;
    ctx.cop0_page_mask = 0x6000;
    let run = run_tlb_random_bank(
        ExecutionKey::new(BankId::new(0xA4), GuestPc::new(0x8000_1000)),
        InstructionBudget::new(6).unwrap(),
        &mut ctx,
        &mut mem,
    );
    assert_eq!(run.instructions, 6);
    assert_eq!(ctx.r_u32(3), 29);
    assert_eq!(ctx.tlb_entries[30].entry_hi, 0x1234_100a);
    assert_eq!(ctx.tlb_entries[30].entry_lo0, 0x46);
    assert_eq!(ctx.tlb_entries[30].entry_lo1, 0x86);
    assert_eq!(ctx.tlb_entries[30].page_mask, 0x6000);
    assert_eq!(ctx.read_cop0(1), 29);
    println!("tlb-random-ok");
"#,
    );
    assert_eq!(stdout.trim(), "tlb-random-ok");
}

#[test]
fn emitted_reserved_words_compile_and_raise_precise_ri() {
    let words = [
        0x4c00_0000, // reserved primary opcode 0x13
        0x1000_0001, // beq $zero,$zero,+1
        0x4c00_0000, // reserved delay-slot encoding
        0x0000_0000,
    ];
    let emitted = emit_bank_runner(
        &BankInput {
            name: "run_reserved_bank",
            bank: BankId::new(0xA6),
            vram: BASE,
            words: &words,
        },
        LinkCallLowering::Pinned(&[]),
    );
    let stdout = compile_and_run(
        &emitted,
        r#"
    let mut bytes = vec![];
    let mut mem = Rdram::new(&mut bytes);

    let mut straight_ctx = RecompContext::new();
    let straight = run_reserved_bank(
        ExecutionKey::new(BankId::new(0xA6), GuestPc::new(0x8000_1000)),
        InstructionBudget::new(4).unwrap(),
        &mut straight_ctx,
        &mut mem,
    );
    assert_eq!(straight.instructions, 1);
    let BlockExit::Fault(straight_fault) = straight.exit else { panic!("expected RI fault") };
    assert!(matches!(straight_fault.kind, CpuFaultKind::Exception {
        exception: CpuException::ReservedInstruction,
        epc,
        branch_delay: false,
        ..
    } if epc == GuestPc::new(0x8000_1000)));
    assert_eq!(straight_fault.enter_exception(&mut straight_ctx), Some(GuestPc::new(0x8000_0180)));
    assert_eq!((straight_ctx.cop0_cause >> 2) & 0x1f, 10);

    let mut delay_ctx = RecompContext::new();
    let delay = run_reserved_bank(
        ExecutionKey::new(BankId::new(0xA6), GuestPc::new(0x8000_1004)),
        InstructionBudget::new(4).unwrap(),
        &mut delay_ctx,
        &mut mem,
    );
    assert_eq!(delay.instructions, 2);
    let BlockExit::Fault(delay_fault) = delay.exit else { panic!("expected delay RI fault") };
    assert!(matches!(delay_fault.kind, CpuFaultKind::Exception {
        exception: CpuException::ReservedInstruction,
        epc,
        branch_delay: true,
        ..
    } if epc == GuestPc::new(0x8000_1004)));
    assert_eq!(delay_fault.enter_exception(&mut delay_ctx), Some(GuestPc::new(0x8000_0180)));
    assert_eq!((delay_ctx.cop0_cause >> 2) & 0x1f, 10);
    assert_ne!(delay_ctx.cop0_cause & (1 << 31), 0);
    println!("reserved-instruction-ri-ok");
"#,
    );
    assert_eq!(stdout.trim(), "reserved-instruction-ri-ok");
}

#[path = "bank_runner/arbitrary_pc_gate.rs"]
mod arbitrary_pc_gate;

#[test]
fn in_bank_jalr_keeps_host_first_call_resolution() {
    let bank = BankId::new(0xBA11);
    let words = [
        0x0320_f809, // jalr $ra,$t9
        0x2404_0007, // addiu $a0,$zero,7 (delay)
        0x2405_0009, // resume sentinel
        0x0000_0000, // admitted in-bank target
    ];
    let emitted = emit_bank_runner(
        &BankInput {
            name: "run_in_bank_jalr",
            bank,
            vram: BASE,
            words: &words,
        },
        LinkCallLowering::Pinned(&[]),
    );
    let stdout = compile_and_run(
        &emitted,
        &format!(
            r#"
let mut storage = vec![];
let mut mem = Rdram::new(&mut storage);
let mut ctx = RecompContext::new();
ctx.set_r32(25, {target:#010x}u32 as i32);
let run = run_in_bank_jalr(
    ExecutionKey::new(BankId::new({bank_id}), GuestPc::new({BASE:#010x})),
    InstructionBudget::new(4).unwrap(),
    &mut ctx,
    &mut mem,
);
assert_eq!(ctx.r_u32(4), 7, "JALR delay slot must execute");
assert_eq!(ctx.r_u32(31), {resume:#010x});
assert_eq!(run.instructions, 2);
assert_eq!(run.exit, BlockExit::ResolveCall {{
    source_bank: BankId::new({bank_id}),
    target_pc: GuestPc::new({target:#010x}),
    resume: ExecutionKey::new(BankId::new({bank_id}), GuestPc::new({resume:#010x})),
}});
println!("in-bank-jalr-resolve-call-ok");
"#,
            bank_id = bank.get(),
            target = BASE + 12,
            resume = BASE + 8,
        ),
    );
    assert_eq!(stdout.trim(), "in-bank-jalr-resolve-call-ok");
}

#[test]
fn legacy_function_runner_snapshots_computed_jr_before_delay_slot() {
    let emitted = fn64_cpu_runtime_codegen::emit_function(&fn64_cpu_runtime_codegen::FuncInput {
        name: "jr_snapshot",
        vram: BASE,
        words: &[0x0100_0008, 0x2408_1234],
    });
    let snapshot = emitted
        .find("let _target = ctx.r_u32(8);")
        .expect("computed JR target snapshot");
    let delay_write = emitted
        .find("ctx.set_r32(8, (0i32).wrapping_add(4660));")
        .expect("JR delay-slot write");
    assert!(
        snapshot < delay_write,
        "JR target must be captured before its delay slot:\n{emitted}"
    );
}

#[test]
fn bank_ending_inside_a_delay_slot_is_rejected_loudly() {
    let result = std::panic::catch_unwind(|| {
        emit_bank_runner(
            &BankInput {
                name: "truncated",
                bank: BankId::new(0xCC),
                vram: BASE,
                words: &[0x03E0_0008],
            },
            LinkCallLowering::Pinned(&[]),
        )
    });
    let panic = result.expect_err("truncated delay slot must not be emitted");
    let message = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or("non-string panic");
    assert!(message.contains("omits its delay slot"), "{message}");
}

#[test]
fn dense_shard_control_at_owned_end_uses_lookahead() {
    let bank = BankId::new(0xD001);
    let emitted = emit_dense_bank_shard_runner_function(
        &DenseBankShardInput {
            name: "run_dense_boundary_control",
            bank,
            image_vram_start: BASE,
            image_vram_end: BASE + 0x20,
            artifact_vram_start: BASE,
            artifact_vram_end: BASE + 0x20,
            shard_vram_start: BASE,
            words: &[0x1000_0002],              // beq zero,zero -> BASE+0xc
            delay_lookahead: Some(0x2404_0007), // addiu a0,zero,7
            verify_live_words: true,
        },
        LinkCallLowering::Pinned(&[]),
    )
    .unwrap();
    compile_and_run(
        &emitted,
        &format!(
            r#"
let mut storage = vec![0u8; 0x2000];
let mut mem = Rdram::new(&mut storage);
mem.store_w(0xffff_ffff_0000_0000 | {BASE:#010x}, 0x1000_0002);
mem.store_w(0xffff_ffff_0000_0000 | {:#010x}, 0x2404_0007);
let mut ctx = RecompContext::new();
let run = run_dense_boundary_control(
    ExecutionKey::new(BankId::new({}), GuestPc::new({BASE:#010x})),
    InstructionBudget::new(8).unwrap(),
    &mut ctx,
    &mut mem,
);
assert_eq!(run.instructions, 2);
assert_eq!(ctx.r(4), 7);
assert_eq!(run.exit, BlockExit::Transfer(ExecutionKey::new(
    BankId::new({}), GuestPc::new({:#010x}),
)));
"#,
            BASE + 4,
            bank.get(),
            bank.get(),
            BASE + 12,
        ),
    );
}

#[test]
fn dense_straight_post_steps_use_the_shared_ordered_boundary() {
    let emitted = emit_dense_bank_shard_runner_function(
        &DenseBankShardInput {
            name: "run_dense_shared_post_step",
            bank: BankId::new(0xD00A),
            image_vram_start: BASE,
            image_vram_end: BASE + 16,
            artifact_vram_start: BASE,
            artifact_vram_end: BASE + 16,
            shard_vram_start: BASE,
            words: &[0, 0, 0, 0],
            delay_lookahead: None,
            verify_live_words: false,
        },
        LinkCallLowering::Pinned(&[]),
    )
    .unwrap();

    assert_eq!(
        emitted
            .matches("fn64_cpu_runtime::post_straight_instruction_exit(")
            .count(),
        4,
        "every ordinary arm must use the shared post-step:\n{emitted}"
    );
    assert!(
        !emitted.contains("fn64_cpu_runtime::take_executable_write_boundary()"),
        "generated arms must not reconstruct executable-write priority:\n{emitted}"
    );
    assert!(
        !emitted.contains("if executed >= budget.get()"),
        "generated arms must not reconstruct checkpoint priority:\n{emitted}"
    );
    assert_eq!(
        emitted.matches("BlockExit::ExecutableWrite {").count(),
        0,
        "the shared helper owns executable-write exit construction"
    );
}

#[test]
fn dense_shared_post_step_measurably_compacts_one_subrunner() {
    let words = vec![0u32; 512];
    let emitted = emit_dense_bank_shard_runner_function(
        &DenseBankShardInput {
            name: "run_dense_compaction_metric",
            bank: BankId::new(0xD00B),
            image_vram_start: BASE,
            image_vram_end: BASE + 2048,
            artifact_vram_start: BASE,
            artifact_vram_end: BASE + 2048,
            shard_vram_start: BASE,
            words: &words,
            delay_lookahead: None,
            verify_live_words: false,
        },
        LinkCallLowering::Pinned(&[]),
    )
    .unwrap();

    let mut removed_inline_bytes = 0usize;
    for index in 0..words.len() {
        let next = BASE + (index as u32 + 1) * 4;
        let may_continue_locally = index + 1 < words.len();
        let compact = format!(
            "            if let Some(exit) = fn64_cpu_runtime::post_straight_instruction_exit(expected_bank, GuestPc::new({next:#010X}), executed, budget, {may_continue_locally}) {{ break 'turn exit; }}\n"
        );
        let mut inline = format!(
            "            if fn64_cpu_runtime::take_executable_write_boundary() {{\n                finish!(BlockExit::ExecutableWrite {{ source_bank: expected_bank, resume: ExecutionKey::new(expected_bank, GuestPc::new({next:#010X})) }});\n            }}\n"
        );
        if may_continue_locally {
            inline.push_str(&format!(
                "            if executed >= budget.get() {{\n                finish!(BlockExit::Checkpoint(ExecutionKey::new(expected_bank, GuestPc::new({next:#010X}))));\n            }}\n"
            ));
        }
        assert!(
            emitted.contains(&compact),
            "missing compact post-step at {next:#010X}"
        );
        removed_inline_bytes += inline.len() - compact.len();
    }
    let inline_equivalent_bytes = emitted.len() + removed_inline_bytes;
    eprintln!(
        "dense_source_compaction current_bytes={} inline_equivalent_bytes={} saved_bytes={} saved_percent={:.1}",
        emitted.len(),
        inline_equivalent_bytes,
        removed_inline_bytes,
        100.0 * removed_inline_bytes as f64 / inline_equivalent_bytes as f64,
    );
    assert!(
        emitted.len() * 4 <= inline_equivalent_bytes * 3,
        "shared post-step must remove at least 25% of this ordinary-instruction source"
    );
}

#[test]
fn dense_live_word_verification_is_table_backed_per_subrunner() {
    let words = vec![0u32; 512];
    let emitted = emit_dense_bank_shard_runner_function(
        &DenseBankShardInput {
            name: "run_dense_table_backed_verification",
            bank: BankId::new(0xD00C),
            image_vram_start: BASE,
            image_vram_end: BASE + 2048,
            artifact_vram_start: BASE,
            artifact_vram_end: BASE + 2048,
            shard_vram_start: BASE,
            words: &words,
            delay_lookahead: None,
            verify_live_words: true,
        },
        LinkCallLowering::Pinned(&[]),
    )
    .unwrap();

    assert_eq!(
        emitted
            .matches("fn64_cpu_runtime::verify_precompiled_instruction_word(")
            .count(),
        1,
        "one shared verifier must replace per-arm verification calls"
    );
    assert!(
        emitted.contains("verify_word(expected_bank, mem, 0x80001000, 0x00000000, 0x80001000)"),
        "dense live-word verification must check each straight word before execution"
    );
    assert!(
        emitted.len() < 300_000,
        "a 512-word ordinary subrunner must remain below the measured compact-source ceiling: {} bytes",
        emitted.len()
    );
}

#[test]
fn dense_memory_fault_lowering_stays_shared_and_cold() {
    let words = vec![0x8c82_0000u32; 512]; // lw $v0,0($a0)
    let emitted = emit_dense_bank_shard_runner_function(
        &DenseBankShardInput {
            name: "run_dense_shared_memory_faults",
            bank: BankId::new(0xD00D),
            image_vram_start: BASE,
            image_vram_end: BASE + 2048,
            artifact_vram_start: BASE,
            artifact_vram_end: BASE + 2048,
            shard_vram_start: BASE,
            words: &words,
            delay_lookahead: None,
            verify_live_words: true,
        },
        LinkCallLowering::Pinned(&[]),
    )
    .unwrap();

    assert_eq!(
        emitted.matches("break 'turn address_error(").count(),
        words.len()
    );
    assert_eq!(
        emitted.matches("finish_data_access_error(").count(),
        words.len()
    );
    assert!(!emitted.contains("CpuFaultKind::Exception {"));
    assert!(!emitted.contains("let __architectural"));
    assert!(!emitted.contains(".is_architectural_exception()"));
    assert!(!emitted.contains(".into_cpu_fault_kind("));
    eprintln!("dense_shared_memory_fault_source_bytes={}", emitted.len());
    assert!(
        emitted.len() < 600_000,
        "a 512-word load runner exceeded the shared-fault source ceiling: {} bytes",
        emitted.len()
    );
}

#[test]
fn dense_direct_entry_on_control_shaped_delay_remains_control() {
    let bank = BankId::new(0xD002);
    let target = BASE + 0x18;
    let jump = 0x0800_0000 | ((target & 0x0fff_ffff) >> 2);
    let words = [0x1000_0002, jump, 0x2405_0009];
    let emitted = emit_dense_bank_shard_runner_function(
        &DenseBankShardInput {
            name: "run_dense_control_delay_entry",
            bank,
            image_vram_start: BASE,
            image_vram_end: BASE + 0x20,
            artifact_vram_start: BASE,
            artifact_vram_end: BASE + 0x20,
            shard_vram_start: BASE,
            words: &words,
            delay_lookahead: None,
            verify_live_words: true,
        },
        LinkCallLowering::Pinned(&[]),
    )
    .unwrap();
    compile_and_run(
        &emitted,
        &format!(
            r#"
let mut storage = vec![0u8; 0x2000];
let mut mem = Rdram::new(&mut storage);
mem.store_w(0xffff_ffff_0000_0000 | {BASE:#010x}, 0x1000_0002);
mem.store_w(0xffff_ffff_0000_0000 | {:#010x}, {jump:#010x});
mem.store_w(0xffff_ffff_0000_0000 | {:#010x}, 0x2405_0009);
let mut ctx = RecompContext::new();
let run = run_dense_control_delay_entry(
    ExecutionKey::new(BankId::new({}), GuestPc::new({:#010x})),
    InstructionBudget::new(8).unwrap(),
    &mut ctx,
    &mut mem,
);
assert_eq!(run.instructions, 2);
assert_eq!(ctx.r(5), 9);
assert_eq!(run.exit, BlockExit::Transfer(ExecutionKey::new(
    BankId::new({}), GuestPc::new({target:#010x}),
)));
"#,
            BASE + 4,
            BASE + 8,
            bank.get(),
            BASE + 4,
            bank.get(),
        ),
    );
}

#[test]
fn dense_cross_artifact_fallthrough_uses_active_generation_resolver() {
    let bank = BankId::new(0xD003);
    let emitted = emit_dense_bank_shard_runner_function(
        &DenseBankShardInput {
            name: "run_dense_fallthrough",
            bank,
            image_vram_start: BASE,
            image_vram_end: BASE + 8,
            artifact_vram_start: BASE,
            artifact_vram_end: BASE + 4,
            shard_vram_start: BASE,
            words: &[0x2402_0001],
            delay_lookahead: None,
            verify_live_words: true,
        },
        LinkCallLowering::Pinned(&[]),
    )
    .unwrap();
    compile_and_run(
        &emitted,
        &format!(
            r#"
let mut storage = vec![0u8; 0x2000];
let mut mem = Rdram::new(&mut storage);
mem.store_w(0xffff_ffff_0000_0000 | {BASE:#010x}, 0x2402_0001);
let mut ctx = RecompContext::new();
let run = run_dense_fallthrough(
    ExecutionKey::new(BankId::new({}), GuestPc::new({BASE:#010x})),
    InstructionBudget::new(8).unwrap(),
    &mut ctx,
    &mut mem,
);
assert_eq!(run.instructions, 1);
assert_eq!(ctx.r(2), 1);
assert_eq!(run.exit, BlockExit::ResolveTransfer {{
    source_bank: BankId::new({}),
    target_pc: GuestPc::new({:#010x}),
}});
"#,
            bank.get(),
            bank.get(),
            BASE + 4,
        ),
    );
}

/// `words` at [`BASE`] as `run_dense` and `run_sparse`, both verifying.
fn emit_verifying_runners(bank: BankId, words: &[u32]) -> String {
    let end = BASE + 4 * words.len() as u32;
    let dense = emit_dense_bank_shard_runner_function(
        &DenseBankShardInput {
            name: "run_dense",
            bank,
            image_vram_start: BASE,
            image_vram_end: end,
            artifact_vram_start: BASE,
            artifact_vram_end: end,
            shard_vram_start: BASE,
            words,
            delay_lookahead: None,
            verify_live_words: true,
        },
        LinkCallLowering::Pinned(&[]),
    )
    .unwrap();
    let sparse = emit_sparse_bank_runner_function(
        &SparseBankInput {
            name: "run_sparse",
            bank,
            blocks: &[BankBlockInput { vram: BASE, words }],
            verify_live_words: true,
        },
        LinkCallLowering::Pinned(&[]),
    );
    dense + &sparse
}

#[test]
fn fetch_identity_ignores_neighbor_data_and_rejects_changed_instruction() {
    let bank = BankId::new(0xD004);
    compile_and_run(
        // addiu v0,zero,1; addiu v1,zero,1
        &emit_verifying_runners(bank, &[0x2402_0001, 0x2403_0001]),
        &format!(
            r#"
for run_bank in [run_dense, run_sparse] {{
    let mut storage = vec![0u8; 0x2000];
    let mut mem = Rdram::new(&mut storage);
    mem.store_w(0xffff_ffff_0000_0000 | {before:#010x}, 0xdead_beef);
    mem.store_w(0xffff_ffff_0000_0000 | {BASE:#010x}, 0x2402_0001);
    mem.store_w(0xffff_ffff_0000_0000 | {second:#010x}, 0x2403_0001);
    mem.store_w(0xffff_ffff_0000_0000 | {behind:#010x}, 0xcafe_babe);
    let mut ctx = RecompContext::new();
    let bank = BankId::new({bank});
    let entry = ExecutionKey::new(bank, GuestPc::new({BASE:#010x}));
    let budget = InstructionBudget::new(2).unwrap();
    let run = run_bank(entry, budget, &mut ctx, &mut mem);
    assert_eq!((run.instructions, ctx.r(2), ctx.r(3)), (2, 1, 1));

    // The entry word, then one that the turn reaches.
    for (retired, changed) in [(0, {BASE:#010x}), (1, {second:#010x})] {{
        let mut ctx = RecompContext::new();
        let at = 0xffff_ffff_0000_0000 | changed;
        let old = mem.load_w(at) as u32;
        mem.store_w(at, old + 1);
        let run = run_bank(entry, budget, &mut ctx, &mut mem);
        mem.store_w(at, old);
        assert_eq!((run.instructions, ctx.r(2), ctx.r(3)), (retired, u64::from(retired), 0));
        match run.exit {{
            BlockExit::ImageChanged {{ at, miss }} => {{
                assert_eq!(at, ExecutionKey::new(bank, GuestPc::new(changed as u32)));
                assert_eq!(miss.va_start, at.pc);
                assert_eq!(miss.byte_len, 4);
            }}
            other => panic!("changed instruction did not fail closed: {{other:?}}"),
        }}
    }}
}}
"#,
            before = BASE - 4,
            second = BASE + 4,
            behind = BASE + 8,
            bank = bank.get(),
        ),
    );
}

#[test]
fn a_changed_slot_is_refused_before_its_branch_unless_it_is_annulled() {
    let bank = BankId::new(0xD005);
    compile_and_run(
        &emit_verifying_runners(
            bank,
            &[
                0x5002_0001, // beql zero,v0,+1
                0x2404_0007, // addiu a0,zero,7
                0x0411_0001, // bal +1
                0x2404_0007, // addiu a0,zero,7
                0,
            ],
        ),
        &format!(
            r#"
for run_bank in [run_dense, run_sparse] {{
    let mut storage = vec![0u8; 0x2000];
    let mut mem = Rdram::new(&mut storage);
    let live = [0x5002_0001, 0x2404_0008, 0x0411_0001, 0x2404_0008, 0u32];
    for (index, word) in live.into_iter().enumerate() {{
        mem.store_w(0xffff_ffff_0000_0000 | {BASE:#010x} + 4 * index as u64, word);
    }}
    let bank = BankId::new({bank});
    let budget = InstructionBudget::new(2).unwrap();
    for (branch, v0, refused) in [({BASE:#010x}, 1, false), ({BASE:#010x}, 0, true), ({bal:#010x}, 1, true)] {{
        let entry = ExecutionKey::new(bank, GuestPc::new(branch));
        let mut ctx = RecompContext::new();
        ctx.set_r32(2, v0);
        let run = run_bank(entry, budget, &mut ctx, &mut mem);
        assert_eq!((ctx.r(4), ctx.r(31)), (0, 0), "{{entry}}");
        if refused {{
            assert_eq!(run.instructions, 0, "{{entry}}");
            assert!(matches!(run.exit, BlockExit::ImageChanged {{ at, miss }}
                if at == entry && miss.va_start == GuestPc::new(branch + 4)), "{{run:?}}");
        }} else {{
            assert_eq!(run.instructions, 2);
            assert_eq!(run.exit, BlockExit::Transfer(ExecutionKey::new(bank, GuestPc::new({bal:#010x}))));
        }}
    }}
}}
"#,
            bank = bank.get(),
            bal = BASE + 8,
        ),
    );
}

#[test]
fn dense_final_control_without_delay_is_typed_error() {
    let error = emit_dense_bank_shard_runner_function(
        &DenseBankShardInput {
            name: "run_dense_missing_delay",
            bank: BankId::new(0xD006),
            image_vram_start: BASE,
            image_vram_end: BASE + 4,
            artifact_vram_start: BASE,
            artifact_vram_end: BASE + 4,
            shard_vram_start: BASE,
            words: &[0x03e0_0008],
            delay_lookahead: None,
            verify_live_words: true,
        },
        LinkCallLowering::Pinned(&[]),
    )
    .unwrap_err();
    assert_eq!(
        error,
        DenseEmitError::MissingArchitecturalDelayWord { pc: BASE }
    );
}

/// A target on an earlier control transfer's delay slot executes that slot as
/// an ordinary instruction without separating the architectural pair.
#[test]
fn branch_into_delay_slot_keeps_control_and_delay_as_one_unit() {
    const BASE: u32 = 0x8000_2000;
    let block_words = [
        0x1000_0002, // beq $zero,$zero,+2 -> 0x8000_200c
        0x2404_0007, // addiu $a0,$zero,7 (delay slot and entry target)
        0x03E0_0008, // jr $ra
        0x0000_0000, // nop
    ];
    let blocks = [BankBlockInput {
        vram: BASE,
        words: &block_words,
    }];
    let emitted = emit_sparse_bank_runner(
        &SparseBankInput {
            name: "run_hazard_bank",
            bank: BankId::new(0xB1),
            blocks: &blocks,
            verify_live_words: false,
        },
        LinkCallLowering::Pinned(&[]),
    );
    assert!(
        emitted.contains("0x80002004..=0x80002008 => {") && emitted.contains("// 0x80002004:"),
        "{emitted}"
    );

    let stdout = compile_and_run(
        &emitted,
        r#"    let mut storage = vec![0u8; 64];
    let mut mem = Rdram::new(&mut storage);
    let mut ctx = RecompContext::new();
    let run = run_hazard_bank(
        ExecutionKey::new(BankId::new(0xB1), GuestPc::new(0x8000_2004)),
        InstructionBudget::new(64).unwrap(),
        &mut ctx,
        &mut mem,
    );
    assert_eq!(ctx.r(4), 7, "delay slot ran as an ordinary instruction");
    println!("hazard entry ran addiu: a0={}", ctx.r(4));
    let _ = run;
"#,
    );
    assert!(stdout.contains("hazard entry ran addiu: a0=7"), "{stdout}");
}

/// Control-shaped bytes admitted as a delay slot remain a loud runtime trap;
/// they never become a nested transfer requiring another delay slot.
#[test]
fn control_shaped_delay_slot_emits_a_trap_and_compiles() {
    const BASE: u32 = 0x8000_3000;
    let block_words = [
        0x03E0_0008, // jr $ra
        0x0226_8008, // jr $s1, interpreted only as the delay-slot payload
    ];
    let blocks = [BankBlockInput {
        vram: BASE,
        words: &block_words,
    }];
    let emitted = emit_sparse_bank_runner(
        &SparseBankInput {
            name: "run_trap_bank",
            bank: BankId::new(0xB2),
            blocks: &blocks,
            verify_live_words: false,
        },
        LinkCallLowering::Pinned(&[]),
    );
    assert!(
        emitted.contains("has no admitted delay slot")
            || emitted.contains("architecturally UNPREDICTABLE"),
        "control-shaped delay slot must emit a trap:\n{emitted}"
    );

    let stdout = compile_and_run(
        &emitted,
        r#"    let mut storage = vec![0u8; 64];
    let mut mem = Rdram::new(&mut storage);
    let mut ctx = RecompContext::new();
    let run = run_trap_bank(
        ExecutionKey::new(BankId::new(0xDEAD), GuestPc::new(0x8000_3000)),
        InstructionBudget::new(64).unwrap(),
        &mut ctx,
        &mut mem,
    );
    assert!(matches!(run.exit, BlockExit::Fault(CpuFault { kind: CpuFaultKind::UnknownBank, .. })));
    println!("trap bank compiled and ran: exit={:?}", run.exit);
"#,
    );
    assert!(stdout.contains("trap bank compiled and ran"), "{stdout}");
}

/// Ahead-of-time code runs the same with the write watch never armed, armed,
/// and armed then cleared: the same exits, charges, registers, memory and
/// write epoch at every budget. Armed, it names each store and its bytes.
#[test]
fn a_write_watch_changes_nothing_ahead_of_time_code_sees() {
    let words = [
        0xac88_0000, // sw    $t0,0($a0)
        0xa889_0001, // swl   $t1,1($a0)
        0xb889_0006, // swr   $t1,6($a0)
        0xb08a_0009, // sdl   $t2,9($a0)
        0xb48a_0016, // sdr   $t2,0x16($a0)
        0xa088_001b, // sb    $t0,0x1b($a0)
        0x1000_0002, // beq   $zero,$zero,+2
        0xa488_001c, // sh    $t0,0x1c($a0) (delay)
        0x0000_0000, // nop
        0xaca8_0000, // sw    $t0,0($a1) -- executable
        0xfc8a_0020, // sd    $t2,0x20($a0)
        0xacc8_0010, // sw    $t0,0x10($a2) -- not watched
        0x8c83_0002, // lw    $v1,2($a0) -- address error
        0x0000_0000, // nop
    ];
    let bank = BankId::new(0xD010);
    let end = BASE + 4 * words.len() as u32;
    let emitted = emit_dense_bank_shard_runner_function(
        &DenseBankShardInput {
            name: "run_watched_stores",
            bank,
            image_vram_start: BASE,
            image_vram_end: end,
            artifact_vram_start: BASE,
            artifact_vram_end: end,
            shard_vram_start: BASE,
            words: &words,
            delay_lookahead: None,
            verify_live_words: true,
        },
        LinkCallLowering::Pinned(&[]),
    )
    .unwrap();
    let stdout = compile_and_run(
        &emitted,
        &format!(
            r#"
use fn64_cpu_runtime::{{set_write_watch, StoreSite, WatchedWrite, WriteWatchHooks}};
use std::cell::RefCell;

thread_local! {{
    static SEEN: RefCell<Vec<WatchedWrite>> = const {{ RefCell::new(Vec::new()) }};
}}
const KSEG0: u64 = 0xffff_ffff_8000_0000;
const WORDS: [u32; {count}] = {words:?};
const HOOKS: WriteWatchHooks = WriteWatchHooks {{
    in_translated_code: || true,
    stored: |storage, start, len| {{
        assert!(storage.len() >= (start + len) as usize);
        true
    }},
    observe: |write| SEEN.with(|seen| seen.borrow_mut().push(write)),
}};

fn executable_boundary(event: GuestWriteEvent) -> GuestWriteBoundary {{
    let (start, len) = event.range();
    if start < 0x404 && start + len > 0x400 {{
        GuestWriteBoundary::ExecutableChanged
    }} else {{
        GuestWriteBoundary::Continue
    }}
}}

fn arm() {{
    set_write_watch(&[(0x400, 0x404), (0x800, 0x840)], Some(HOOKS));
}}

/// Runs to the fault and returns everything the guest and its host can see.
fn run(prepare: fn(), budget: u32) -> (String, Vec<WatchedWrite>) {{
    std::thread::spawn(move || {{
        prepare();
        let mut storage = vec![0u8; 0x2000];
        for (index, word) in WORDS.iter().enumerate() {{
            storage[0x1000 + 4 * index..][..4].copy_from_slice(&word.to_ne_bytes());
        }}
        let mut mem = Rdram::new(&mut storage);
        set_guest_write_boundary_observer(Some(executable_boundary));
        let mut ctx = RecompContext::new();
        for (register, value) in [
            (4, KSEG0 | 0x800),
            (5, KSEG0 | 0x400),
            (6, KSEG0 | 0x600),
            (8, 0x1122_3344),
            (9, 0x5566_7788),
            (10, 0x99aa_bbcc_ddee_ff01),
        ] {{
            ctx.set_r(register, value);
        }}
        let mut log = String::new();
        let mut key = ExecutionKey::new(BankId::new({bank}), GuestPc::new({BASE:#010x}));
        for turn in 0.. {{
            assert!(turn < 64, "no progress: {{log}}");
            let budget = InstructionBudget::new(budget).unwrap();
            let run = run_watched_stores(key, budget, &mut ctx, &mut mem);
            log += &format!("{{run:?}} {{:?}}\n", ctx.evidence_snapshot_v1());
            key = match run.exit {{
                BlockExit::Checkpoint(next) | BlockExit::Transfer(next) => next,
                BlockExit::ExecutableWrite {{ resume, .. }} => resume,
                BlockExit::Fault(fault) => {{
                    fault.enter_exception(&mut ctx);
                    break;
                }}
                other => panic!("unexpected exit {{other:?}}"),
            }};
        }}
        log += &format!(
            "{{:?}} epoch={{:?}} {{:?}}",
            ctx.evidence_snapshot_v1(),
            fn64_cpu_runtime::guest_write_epoch(),
            mem.as_slice(),
        );
        (log, SEEN.with(RefCell::take))
    }})
    .join()
    .unwrap()
}}

for budget in [2, 3, 64] {{
    let (off, unseen) = run(|| {{}}, budget);
    assert!(unseen.is_empty());
    let (cleared, unseen) = run(|| {{ arm(); set_write_watch(&[], None); }}, budget);
    assert!(unseen.is_empty());
    let (on, seen) = run(arm, budget);
    assert_eq!(off, cleared);
    assert_eq!(off, on);
    let at = |index: u32| StoreSite::Exact(GuestPc::new({BASE:#010x} + 4 * index));
    let seen: Vec<_> = seen
        .iter()
        .map(|write| (write.physical_offset, write.len, write.store_site.unwrap()))
        .collect();
    assert_eq!(seen, [
        (0x800, 4, at(0)),
        (0x801, 3, at(1)),
        (0x804, 3, at(2)),
        (0x809, 7, at(3)),
        (0x810, 7, at(4)),
        (0x81b, 1, at(5)),
        (0x81c, 2, StoreSite::DelaySlotBefore(GuestPc::new({BASE:#010x} + 4 * 9))),
        (0x400, 4, at(9)),
        (0x820, 8, at(10)),
    ]);
    println!("{{off}}");
}}
"#,
            count = words.len(),
            bank = bank.get(),
        ),
    );
    // Three budgets, each to the address error.
    assert_eq!(stdout.matches("AddressErrorLoad").count(), 3, "{stdout}");
}

#[test]
fn guarded_unmapped_exit_runs_native_for_zero_and_fails_closed_on_nonzero_dma_alias_or_alt_entry() {
    const BASE: u32 = 0x8000_1000;
    const GUARD_PA: u32 = 0x1040;
    const UNMAPPED_TARGET: u32 = 0x8040_2400;
    let jal_target = 0x0C00_0000 | ((UNMAPPED_TARGET >> 2) & 0x03FF_FFFF);
    let j_target = 0x0800_0000 | ((UNMAPPED_TARGET >> 2) & 0x03FF_FFFF);
    // Program layout at BASE (0x8000_1000):
    //   0x1000: lui   $v0, 0x8000
    //   0x1004: lw    $v0, 0x1040($v0)        ; real live load of resident guard word
    //   0x1008: beq   $v0, $zero, 0x1018      ; (+3 words from 0x100c) skip when guard == 0
    //   0x100C: addiu $t1, $zero, 0x11        ; branch delay slot (always runs)
    //   0x1010: jal   0x8040_2400             ; guarded fail-closed exit (links $ra = 0x1018)
    //   0x1014: addiu $t2, $t2, 1             ; call delay slot (must run exactly once)
    //   0x1018: addiu $t3, $zero, 0x77        ; post-branch native continuation
    //   0x101C: jr    $ra                     ; thread return when $ra == sentinel
    //   0x1020: nop
    //   0x1024: j     0x8040_2400             ; non-linking guarded jump (alternate site)
    //   0x1028: addiu $t4, $t4, 5             ; jump delay slot (runs once)
    //   0x102C: nop
    let words = [
        0x3C02_8000u32,
        0x8C42_1040,
        0x1040_0003,
        0x2409_0011,
        jal_target,
        0x254A_0001,
        0x240B_0077,
        0x03E0_0008,
        0x0000_0000,
        j_target,
        0x258C_0005,
        0x0000_0000,
    ];
    let bank = BankId::new(0xE701);
    let end = BASE + 4 * words.len() as u32;
    let emitted = emit_dense_bank_shard_runner_function_with_guarded_exits(
        &DenseBankShardInput {
            name: "run_guarded_bank",
            bank,
            image_vram_start: BASE,
            image_vram_end: end,
            artifact_vram_start: BASE,
            artifact_vram_end: end,
            shard_vram_start: BASE,
            words: &words,
            delay_lookahead: None,
            verify_live_words: true,
        },
        false,
        LinkCallLowering::RuntimeResolved,
        &[UNMAPPED_TARGET],
    )
    .unwrap();

    let stdout = compile_and_run(
        &emitted,
        &format!(
            r#"
const WORDS: [u32; {count}] = {words:?};
const BANK: BankId = BankId::new({bank});
const BASE: u32 = {BASE:#010x};
const GUARD_PA: u32 = {GUARD_PA:#010x};
const UNMAPPED: u32 = {UNMAPPED_TARGET:#010x};
const SENTINEL_RA: u32 = 0xFFFF_FFFC;

fn fresh_storage() -> Vec<u8> {{
    let mut storage = vec![0u8; 0x2000];
    for (index, word) in WORDS.iter().enumerate() {{
        storage[0x1000 + 4 * index..][..4].copy_from_slice(&word.to_ne_bytes());
    }}
    storage
}}

fn run_from(start_pc: u32, mutate: impl FnOnce(&mut Rdram<'_>)) -> (BlockExit, u32, RecompContext) {{
    let mut storage = fresh_storage();
    let mut mem = Rdram::new(&mut storage);
    mutate(&mut mem);
    let mut ctx = RecompContext::new();
    ctx.set_r32(31, SENTINEL_RA as i32);
    ctx.set_thread_return_pc(Some(SENTINEL_RA));
    let mut key = ExecutionKey::new(BANK, GuestPc::new(start_pc));
    let mut total = 0u32;
    for _ in 0..32 {{
        let run = run_guarded_bank(key, InstructionBudget::new(64).unwrap(), &mut ctx, &mut mem);
        total += run.instructions;
        match run.exit {{
            BlockExit::Transfer(next) if next.bank == BANK => key = next,
            exit => return (exit, total, ctx),
        }}
    }}
    panic!("did not terminate within 32 turns");
}}

// 1. Guard == 0: 100% native execution reaches post-branch continuation and returns cleanly.
let (exit0, retired0, ctx0) = run_from(BASE, |_| {{}});
assert_eq!(exit0, BlockExit::ThreadReturn);
assert_eq!(ctx0.r_u32(9), 0x11, "branch delay slot executed");
assert_eq!(ctx0.r_u32(10), 0, "guarded JAL delay slot must NOT run when guard == 0");
assert_eq!(ctx0.r_u32(11), 0x77, "post-branch continuation executed natively");
assert_eq!(ctx0.r_u32(31), SENTINEL_RA);
assert_eq!(retired0, 7);

// 2. Guard == 1 via KSEG0 CPU store: takes guarded JAL and returns exact typed fail-closed exit.
let (exit1, retired1, ctx1) = run_from(BASE, |mem| {{
    mem.store_w(0xFFFF_FFFF_8000_0000 | u64::from(GUARD_PA), 1);
}});
assert_eq!(
    exit1,
    BlockExit::Fault(CpuFault {{
        at: ExecutionKey::new(BANK, GuestPc::new(UNMAPPED)),
        kind: CpuFaultKind::GuardedUnmappedTransfer {{
            transfer_pc: GuestPc::new(BASE + 0x10),
            link_register: Some(31),
            delay_slot_executed: true,
        }},
    }})
);
assert_eq!(ctx1.r_u32(2), 1, "loaded live guard value preserved");
assert_eq!(ctx1.r_u32(9), 0x11, "branch delay slot preserved");
assert_eq!(ctx1.r_u32(10), 1, "JAL delay slot executed exactly once");
assert_eq!(ctx1.r_u32(11), 0, "post-branch continuation must not run");
assert_eq!(ctx1.r_u32(31), BASE + 0x18, "$ra linked to JAL + 8");
assert_eq!(retired1, 6);

// 3. Guard == 2 via KSEG1 uncached alias store: exact same fail-closed exit.
let (exit2, retired2, ctx2) = run_from(BASE, |mem| {{
    mem.store_w(0xFFFF_FFFF_A000_0000 | u64::from(GUARD_PA), 2);
}});
assert_eq!(exit2, exit1);
assert_eq!(ctx2.r_u32(2), 2);
assert_eq!(ctx2.r_u32(10), 1);
assert_eq!(ctx2.r_u32(31), BASE + 0x18);
assert_eq!(retired2, 6);

// 4. Guard == 2 via real physical PI DMA byte transfer (bypassing CPU store_w) + notification:
//    verified through set_write_observer seeing GuestWriteEvent::PiDma, exact same fail-closed exit.
let (exit_dma, retired_dma, ctx_dma) = run_from(BASE, |mem| {{
    use std::cell::Cell;
    thread_local! {{
        static SAW_PI_DMA: Cell<bool> = const {{ Cell::new(false) }};
    }}
    fn obs(event: GuestWriteEvent) {{
        if matches!(
            event,
            GuestWriteEvent::Range {{
                channel: fn64_cpu_runtime::WriterChannel::PiDma,
                physical_offset: GUARD_PA,
                len: 4,
            }}
        ) {{
            SAW_PI_DMA.with(|flag| flag.set(true));
        }}
    }}
    fn64_cpu_runtime::set_write_observer(Some(obs));
    let raw = mem.as_mut_slice();
    for (offset, &byte) in 2u32.to_be_bytes().iter().enumerate() {{
        raw[(GUARD_PA as usize + offset) ^ 3] = byte;
    }}
    fn64_cpu_runtime::notify_pi_dma_write(GUARD_PA, 4);
    fn64_cpu_runtime::set_write_observer(None);
    assert!(SAW_PI_DMA.with(Cell::get), "expected PiDma write observer event");
}});
assert_eq!(exit_dma, exit1);
assert_eq!(ctx_dma.r_u32(2), 2);
assert_eq!(ctx_dma.r_u32(10), 1);
assert_eq!(ctx_dma.r_u32(31), BASE + 0x18);
assert_eq!(retired_dma, 6);

// 5. Alternate direct entry at JAL PC bypassing the guard (even with guard == 0 in RAM!):
//    still hits the exact fail-closed exit with $ra and delay-slot effect committed once.
let (exit_alt, retired_alt, ctx_alt) = run_from(BASE + 0x10, |_| {{}});
assert_eq!(exit_alt, exit1);
assert_eq!(ctx_alt.r_u32(10), 1);
assert_eq!(ctx_alt.r_u32(31), BASE + 0x18);
assert_eq!(retired_alt, 2);

// 6. Non-linking J site targeting the same guarded unmapped address: link_register == None.
let (exit_j, retired_j, ctx_j) = run_from(BASE + 0x24, |_| {{}});
assert_eq!(
    exit_j,
    BlockExit::Fault(CpuFault {{
        at: ExecutionKey::new(BANK, GuestPc::new(UNMAPPED)),
        kind: CpuFaultKind::GuardedUnmappedTransfer {{
            transfer_pc: GuestPc::new(BASE + 0x24),
            link_register: None,
            delay_slot_executed: true,
        }},
    }})
);
assert_eq!(ctx_j.r_u32(12), 5, "J delay slot executed exactly once");
assert_eq!(ctx_j.r_u32(31), SENTINEL_RA, "non-linking J must not clobber $ra");
assert_eq!(retired_j, 2);

println!("ALL_GUARDED_EXITS_VERIFIED");
"#,
            count = words.len(),
            bank = bank.get(),
        ),
    );
    assert!(stdout.contains("ALL_GUARDED_EXITS_VERIFIED"), "{stdout}");
}

#[test]
fn guarded_unmapped_direct_conditional_and_branch_likely_execute_natively_or_trap() {
    // Place bank right below an unmapped page boundary so PC-relative BNE / BNEL
    // directly target UNMAPPED_TARGET = 0x8040_2000 while keeping distinct in-bank
    // fallthrough continuations.
    const BASE: u32 = 0x8040_1FC8;
    const GUARD_PA: u32 = 0x1040;
    const UNMAPPED_TARGET: u32 = 0x8040_2000;
    // Layout:
    //   0x8040_1FC8: lui   $v0, 0x8000
    //   0x8040_1FCC: lw    $v0, 0x1040($v0)
    //   0x8040_1FD0: bne   $v0, $zero, +11 (0x8040_1FD4 + 44 = 0x8040_2000)
    //   0x8040_1FD4: addiu $t0, $t0, 3     (delay slot: always runs on BNE)
    //   0x8040_1FD8: jr    $ra
    //   0x8040_1FDC: nop
    //   0x8040_1FE0: lui   $v0, 0x8000
    //   0x8040_1FE4: lw    $v0, 0x1040($v0)
    //   0x8040_1FE8: bnel  $v0, $zero, +5  (0x8040_1FEC + 20 = 0x8040_2000)
    //   0x8040_1FEC: addiu $t1, $t1, 9     (delay slot: annulled when guard == 0, runs once when guard != 0)
    //   0x8040_1FF0: jr    $ra
    //   0x8040_1FF4: nop
    let words = [
        0x3C02_8000u32,
        0x8C42_1040,
        0x1440_000B,
        0x2508_0003,
        0x03E0_0008,
        0x0000_0000,
        0x3C02_8000,
        0x8C42_1040,
        0x5440_0005,
        0x2529_0009,
        0x03E0_0008,
        0x0000_0000,
    ];
    let bank = BankId::new(0xE702);
    let end = BASE + 4 * words.len() as u32;
    let emitted = emit_dense_bank_shard_runner_function_with_guarded_exits(
        &DenseBankShardInput {
            name: "run_guarded_branch",
            bank,
            image_vram_start: BASE,
            image_vram_end: end,
            artifact_vram_start: BASE,
            artifact_vram_end: end,
            shard_vram_start: BASE,
            words: &words,
            delay_lookahead: None,
            verify_live_words: false,
        },
        false,
        LinkCallLowering::RuntimeResolved,
        &[UNMAPPED_TARGET],
    )
    .unwrap();

    let stdout = compile_and_run(
        &emitted,
        &format!(
            r#"
const BANK: BankId = BankId::new({bank});
const BASE: u32 = {BASE:#010x};
const GUARD_PA: u32 = {GUARD_PA:#010x};
const UNMAPPED: u32 = {UNMAPPED_TARGET:#010x};
const SENTINEL_RA: u32 = 0xFFFF_FFFC;

fn run(start_pc: u32, guard_val: u32) -> (BlockExit, RecompContext) {{
    let mut storage = vec![0u8; 0x2000];
    let mut mem = Rdram::new(&mut storage);
    mem.store_w(0xFFFF_FFFF_8000_0000 | u64::from(GUARD_PA), guard_val);
    let mut ctx = RecompContext::new();
    ctx.set_r32(31, SENTINEL_RA as i32);
    ctx.set_thread_return_pc(Some(SENTINEL_RA));
    let mut key = ExecutionKey::new(BANK, GuestPc::new(start_pc));
    for _ in 0..8 {{
        let run = run_guarded_branch(key, InstructionBudget::new(64).unwrap(), &mut ctx, &mut mem);
        match run.exit {{
            BlockExit::Transfer(next) if next.bank == BANK => key = next,
            exit => return (exit, ctx),
        }}
    }}
    panic!("did not terminate");
}}

// BNE guard == 0: falls through natively to jr $ra, delay slot ran once.
let (exit_bne0, ctx_bne0) = run(BASE, 0);
assert_eq!(exit_bne0, BlockExit::ThreadReturn);
assert_eq!(ctx_bne0.r_u32(8), 3);

// BNE guard == 1: takes guarded branch and traps post-delay with link_register: None.
let (exit_bne1, ctx_bne1) = run(BASE, 1);
assert_eq!(
    exit_bne1,
    BlockExit::Fault(CpuFault {{
        at: ExecutionKey::new(BANK, GuestPc::new(UNMAPPED)),
        kind: CpuFaultKind::GuardedUnmappedTransfer {{
            transfer_pc: GuestPc::new(BASE + 8),
            link_register: None,
            delay_slot_executed: true,
        }},
    }})
);
assert_eq!(ctx_bne1.r_u32(8), 3);
assert_eq!(ctx_bne1.r_u32(31), SENTINEL_RA);

// BNEL guard == 0: untaken branch-likely annuls delay slot ($t1 stays 0) and returns natively.
let (exit_bnel0, ctx_bnel0) = run(BASE + 0x18, 0);
assert_eq!(exit_bnel0, BlockExit::ThreadReturn);
assert_eq!(ctx_bnel0.r_u32(9), 0, "untaken BNEL must annul delay slot");

// BNEL guard == 1: taken branch-likely runs delay slot once and traps with GuardedUnmappedTransfer.
let (exit_bnel1, ctx_bnel1) = run(BASE + 0x18, 1);
assert_eq!(
    exit_bnel1,
    BlockExit::Fault(CpuFault {{
        at: ExecutionKey::new(BANK, GuestPc::new(UNMAPPED)),
        kind: CpuFaultKind::GuardedUnmappedTransfer {{
            transfer_pc: GuestPc::new(BASE + 0x20),
            link_register: None,
            delay_slot_executed: true,
        }},
    }})
);
assert_eq!(ctx_bnel1.r_u32(9), 9, "taken BNEL delay slot must run exactly once");

println!("DIRECT_BRANCHES_VERIFIED");
"#,
            bank = bank.get(),
        ),
    );
    assert!(stdout.contains("DIRECT_BRANCHES_VERIFIED"), "{stdout}");
}

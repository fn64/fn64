//! DIV, DIVU, DDIV and DDIVU with a zero divisor and at the overflow case, in
//! the interpreter and in compiled native code.
//!
//! Both lanes are held to a table of values, because comparing them with each
//! other cannot find a wrong result that they share. The zero-divisor rows and
//! the two overflow rows are those of n64-systemtest (MIT)
//! `src/tests/arithmetic/div.rs` at `196f5421`, plus the extreme dividends.
//! `docs/HARDWARE-AMBIGUITY.md` ("Integer division by zero") has the sources.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::Command;

mod support;
use support::current_dev_interpreter_link_spec;

use fn64_cpu_runtime::{
    run_bank, BankId, CodeBank, CodeCatalog, ExecutionKey, GuestPc, InstructionBudget, Rdram,
    RecompContext,
};
use fn64_cpu_runtime_codegen::{emit_bank_runner, BankInput, LinkCallLowering};

const BASE: u32 = 0x8000_1000;
const BANK: BankId = BankId::new(0x1139);
const BUDGET: u32 = 5;
const MINUS_ONE: u64 = u64::MAX;

/// `(dividend, divisor, LO, HI)`.
type Row = (u64, u64, u64, u64);

struct Operation {
    name: &'static str,
    /// `<op> $a0, $a1`
    word: u32,
    rows: &'static [Row],
}

impl Operation {
    fn words(&self) -> [u32; BUDGET as usize] {
        [
            self.word,
            0x0000_1012, // mflo v0
            0x0000_1810, // mfhi v1
            0x03E0_0008, // jr   ra
            0x0000_0000, // nop
        ]
    }
}

const OPERATIONS: [Operation; 4] = [
    Operation {
        name: "div",
        word: 0x0085_001A,
        rows: &[
            (0x0123_4567, 0, MINUS_ONE, 0x0123_4567),
            (0, 0, MINUS_ONE, 0),
            (0xFFFF_FFFF_F123_4567, 0, 1, 0xFFFF_FFFF_F123_4567),
            (0x7FFF_FFFF, 0, MINUS_ONE, 0x7FFF_FFFF),
            (0xFFFF_FFFF_8000_0000, 0, 1, 0xFFFF_FFFF_8000_0000),
            // Only the low word of a dividend that is not sign-extended counts.
            (0x1234_5678_0123_4567, 0, MINUS_ONE, 0x0123_4567),
            (0x0000_0000_F123_4567, 0, 1, 0xFFFF_FFFF_F123_4567),
            (0xFFFF_FFFF_8000_0000, MINUS_ONE, 0xFFFF_FFFF_8000_0000, 0),
            (7, MINUS_ONE - 1, MINUS_ONE - 2, 1),
            (MINUS_ONE - 6, 2, MINUS_ONE - 2, MINUS_ONE),
            // VR4300 r2.2 signed word division divisor sign quirk (nemu64-test
            // c7fcb553 DIVVR4300R22Quirk): non-sign-extended 64-bit rt.
            (0x0000_0000_0000_0007, 0x0000_0000_C000_0000, 0xFFFF_FFFF_AAAA_AAAB, 0xFFFF_FFFF_C000_0007),
            (0x0000_0000_0000_000A, 0x0000_0000_C000_0000, 0xFFFF_FFFF_AAAA_AAAB, 0xFFFF_FFFF_C000_000A),
            (0x0000_0000_0000_0064, 0x0000_0000_C000_0000, 0xFFFF_FFFF_AAAA_AAAB, 0xFFFF_FFFF_C000_0064),
            (0x0000_0000_1234_5678, 0x0000_0000_C000_0000, 0xFFFF_FFFF_AAAA_AAAB, 0xFFFF_FFFF_D234_5678),
            (0x0000_0000_7FFF_FFFF, 0x0000_0000_C000_0000, 0xFFFF_FFFF_AAAA_AAAB, 0x0000_0000_3FFF_FFFF),
            (0xFFFF_FFFF_FFFF_FFFF, 0x0000_0000_C000_0000, 0x0000_0000_5555_5555, 0x0000_0000_3FFF_FFFF),
            (0xFFFF_FFFF_FFFF_FFF6, 0x0000_0000_C000_0000, 0x0000_0000_5555_5555, 0x0000_0000_3FFF_FFF6),
            (0xFFFF_FFFF_8000_0000, 0x0000_0000_C000_0000, 0x0000_0000_5555_5555, 0xFFFF_FFFF_C000_0000),
            (0x0000_0000_0000_0000, 0x0000_0000_FFFF_FFFE, 0xFFFF_FFFF_AAAA_AAAB, 0x0000_0000_5555_5556),
            (0x0000_0000_0000_0001, 0x0000_0000_FFFF_FFFE, 0xFFFF_FFFF_AAAA_AAAB, 0x0000_0000_5555_5557),
            (0x0000_0000_0000_0007, 0x0000_0000_FFFF_FFFE, 0xFFFF_FFFF_AAAA_AAAB, 0x0000_0000_5555_555D),
            (0x0000_0000_1234_5678, 0x0000_0000_FFFF_FFFE, 0xFFFF_FFFF_AAAA_AAAB, 0x0000_0000_6789_ABCE),
            (0x0000_0000_7FFF_FFFF, 0x0000_0000_FFFF_FFFE, 0xFFFF_FFFF_AAAA_AAAB, 0xFFFF_FFFF_D555_5555),
            (0xFFFF_FFFF_FFFF_FFFF, 0x0000_0000_FFFF_FFFE, 0x0000_0000_5555_5555, 0xFFFF_FFFF_AAAA_AAA9),
            (0xFFFF_FFFF_8000_0000, 0x0000_0000_FFFF_FFFE, 0x0000_0000_5555_5555, 0x0000_0000_2AAA_AAAA),
            (0x0000_0000_0000_000A, 0xFFFF_FFFF_0000_0002, 0x0000_0000_5555_5555, 0x0000_0000_5555_5560),
            (0xFFFF_FFFF_FFFF_FFF6, 0xFFFF_FFFF_0000_0002, 0xFFFF_FFFF_AAAA_AAAB, 0xFFFF_FFFF_AAAA_AAA0),
            (0x0000_0000_07FF_FFFF, 0xFFFF_FFFF_0000_0002, 0x0000_0000_5555_5555, 0x0000_0000_5D55_5555),
            (0x0000_0000_0000_000A, 0xFFFF_FFFF_0000_0003, 0x0000_0000_5555_5555, 0x0000_0000_0000_000B),
            (0x0000_0000_0000_0000, 0xFFFF_FFFF_0000_0002, 0x0000_0000_5555_5555, 0x0000_0000_5555_5556),
            (0x0000_0000_0000_0001, 0x0000_0000_8000_0002, 0xFFFF_FFFF_AAAA_AAAB, 0x0000_0000_2AAA_AAAB),
            (0x0000_000A_0000_000A, 0x0000_0000_0000_0002, 0x0000_0000_0000_0005, 0x0000_0000_0000_0000),
            (0x0000_0000_0000_000A, 0x0000_0001_0000_0000, 0x0000_0000_0000_0000, 0x0000_0000_0000_000A),
        ],
    },
    Operation {
        name: "divu",
        word: 0x0085_001B,
        rows: &[
            (0x0123_4567, 0, MINUS_ONE, 0x0123_4567),
            (0, 0, MINUS_ONE, 0),
            (0xFFFF_FFFF_F123_4567, 0, MINUS_ONE, 0xFFFF_FFFF_F123_4567),
            (0xFFFF_FFFF_8000_0000, 0, MINUS_ONE, 0xFFFF_FFFF_8000_0000),
            (0xFFFF_FFFF_8000_0000, MINUS_ONE, 0, 0xFFFF_FFFF_8000_0000),
            (MINUS_ONE, 2, 0x7FFF_FFFF, 1),
        ],
    },
    Operation {
        name: "ddiv",
        word: 0x0085_001E,
        rows: &[
            (0x0123_4567_89AB_CDEF, 0, MINUS_ONE, 0x0123_4567_89AB_CDEF),
            (0, 0, MINUS_ONE, 0),
            (0xF123_4567_89AB_CDEF, 0, 1, 0xF123_4567_89AB_CDEF),
            (0x7FFF_FFFF_FFFF_FFFF, 0, MINUS_ONE, 0x7FFF_FFFF_FFFF_FFFF),
            (0x8000_0000_0000_0000, 0, 1, 0x8000_0000_0000_0000),
            (0x8000_0000_0000_0000, MINUS_ONE, 0x8000_0000_0000_0000, 0),
            (MINUS_ONE - 6, 2, MINUS_ONE - 2, MINUS_ONE),
        ],
    },
    Operation {
        name: "ddivu",
        word: 0x0085_001F,
        rows: &[
            (0x0123_4567_89AB_CDEF, 0, MINUS_ONE, 0x0123_4567_89AB_CDEF),
            (0, 0, MINUS_ONE, 0),
            (0xF123_4567_89AB_CDEF, 0, MINUS_ONE, 0xF123_4567_89AB_CDEF),
            (0x8000_0000_0000_0000, MINUS_ONE, 0, 0x8000_0000_0000_0000),
            (MINUS_ONE, 2, 0x7FFF_FFFF_FFFF_FFFF, 1),
        ],
    },
];

/// Every row whose result is not the table's, so one run shows all of them.
fn mismatches(lane: &str, mut result: impl FnMut(&Operation, Row) -> (u64, u64)) -> String {
    let mut wrong = String::new();
    for operation in &OPERATIONS {
        for &row in operation.rows {
            let (dividend, divisor, lo, hi) = row;
            let got = result(operation, row);
            if got != (lo, hi) {
                writeln!(
                    wrong,
                    "{lane} {} {dividend:#x} / {divisor:#x}: \
                     got lo {:#x} hi {:#x}, want lo {lo:#x} hi {hi:#x}",
                    operation.name, got.0, got.1
                )
                .unwrap();
            }
        }
    }
    wrong
}

#[test]
fn the_interpreter_divides_like_the_hardware_tests() {
    let wrong = mismatches("interpreter", |operation, (dividend, divisor, ..)| {
        let mut catalog = CodeCatalog::new();
        catalog
            .register(CodeBank::new(BANK, GuestPc::new(BASE), operation.words().to_vec()).unwrap())
            .unwrap();
        let mut ctx = RecompContext::new();
        ctx.set_r(4, dividend);
        ctx.set_r(5, divisor);
        let run = run_bank(
            &catalog,
            BANK,
            ExecutionKey::new(BANK, GuestPc::new(BASE)),
            InstructionBudget::new(BUDGET).unwrap(),
            &mut ctx,
            &mut Rdram::new(&mut []),
        )
        .unwrap();
        assert_eq!(run.instructions, BUDGET);
        (ctx.r(2), ctx.r(3))
    });
    assert!(wrong.is_empty(), "\n{wrong}");
}

#[test]
fn native_code_divides_like_the_hardware_tests() {
    let mut source = String::from(
        "#![allow(unused_imports)]\nuse fn64_cpu_runtime::*;\n\
         type Runner = fn(ExecutionKey, InstructionBudget, &mut RecompContext, &mut Rdram) -> BlockRun;\n",
    );
    let mut calls = String::new();
    for operation in &OPERATIONS {
        source.push_str(&emit_bank_runner(
            &BankInput {
                name: operation.name,
                bank: BANK,
                vram: BASE,
                words: &operation.words(),
            },
            LinkCallLowering::RuntimeResolved,
        ));
        for (dividend, divisor, ..) in operation.rows {
            writeln!(calls, "    run({}, {dividend}, {divisor});", operation.name).unwrap();
        }
    }
    writeln!(
        source,
        "fn run(runner: Runner, dividend: u64, divisor: u64) {{
    let mut ctx = RecompContext::new();
    ctx.set_r(4, dividend);
    ctx.set_r(5, divisor);
    let bank = BankId::new({:#x});
    let run = runner(
        ExecutionKey::new(bank, GuestPc::new({BASE:#x})),
        InstructionBudget::new({BUDGET}).unwrap(),
        &mut ctx,
        &mut Rdram::new(&mut []),
    );
    assert_eq!(run.instructions, {BUDGET});
    println!(\"{{}} {{}}\", ctx.r(2), ctx.r(3));
}}
fn main() {{
{calls}}}",
        BANK.get()
    )
    .unwrap();

    let out = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    let (source_path, binary) = (
        out.join("fn64_integer_division.rs"),
        out.join("fn64_integer_division"),
    );
    std::fs::write(&source_path, source).unwrap();
    let mut rustc = Command::new(std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into()));
    rustc.arg("--edition=2021").arg(&source_path);
    current_dev_interpreter_link_spec().apply_to_rustc(&mut rustc);
    let compiled = rustc.arg("-o").arg(&binary).output().unwrap();
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let ran = Command::new(&binary).output().unwrap();
    assert!(
        ran.status.success(),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );

    let printed = String::from_utf8(ran.stdout).unwrap();
    let mut results = printed.lines().map(|line| {
        let (lo, hi) = line.split_once(' ').unwrap();
        (lo.parse().unwrap(), hi.parse().unwrap())
    });
    let wrong = mismatches("native", |_, _| results.next().unwrap());
    assert!(wrong.is_empty(), "\n{wrong}");
    assert!(results.next().is_none());
}

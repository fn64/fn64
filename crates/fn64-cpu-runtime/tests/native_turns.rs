//! A native turn must be one dynamic basic block (#1041).
//!
//! Real emitted shards run beside the dynamic lane, which takes every entry
//! they refuse. Each turn must retire the same instructions, book the same
//! stall, leave through the same exit and leave the same registers and memory.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::Command;

mod support;
use support::current_dev_interpreter_link_spec;

use fn64_cpu_runtime::BankId;
use fn64_cpu_runtime_codegen::{LinkCallLowering, TurnBank, TurnBlock};

const HARNESS: &str = include_str!("support/native_turns_harness.rs");

const LW_T0: u32 = 0x8FA8_0000; // lw t0, 0(sp)
const LW_T0_AGAIN: u32 = 0x8FA8_0004; // lw t0, 4(sp)
const ADDU_T1: u32 = 0x0108_4821; // addu t1, t0, t0
const ADDIU_T1: u32 = 0x2529_0005; // addiu t1, t1, 5
const JR_RA: u32 = 0x03E0_0008;
const NOP: u32 = 0;
const B_SELF: u32 = 0x1000_FFFF; // b .
const LINE_MISS: u32 = 19 + 30;

/// Code to run, and the part of it that is compiled.
struct Program {
    name: String,
    code_va: u32,
    code: Vec<u32>,
    compiled: std::ops::Range<usize>,
    /// The word behind the compiled part is proven code.
    code_follows: bool,
    /// The compiled part may look at the word behind it.
    lookahead: bool,
    fr: bool,
}

impl Program {
    fn new(name: &str, code_va: u32, code: &[u32], compiled: std::ops::Range<usize>) -> Self {
        Self {
            name: name.to_owned(),
            code_va,
            code: code.to_vec(),
            compiled,
            code_follows: false,
            lookahead: false,
            fr: false,
        }
    }

    fn va(&self, index: usize) -> u32 {
        self.code_va + 4 * index as u32
    }

    /// Append the runners to `out` and the table entry to `table`.
    fn emit(&self, target_words: usize, out: &mut String, table: &mut String) {
        let block = TurnBlock {
            start_va: self.va(self.compiled.start),
            words: &self.code[self.compiled.clone()],
            next_word: self
                .code
                .get(self.compiled.end)
                .copied()
                .filter(|_| self.lookahead),
            code_follows: self.code_follows,
        };
        let bank = TurnBank {
            bank: BankId::new(1),
            extent: self.va(self.compiled.start)..self.va(self.compiled.end),
            calls: LinkCallLowering::RuntimeResolved,
        };
        let shards = block
            .emit(&bank, target_words, |shard| {
                format!("{}_{shard}", self.name)
            })
            .unwrap();
        let proven = self.code_follows.then(|| self.va(self.compiled.end));
        write!(
            table,
            "    Program {{ name: {:?}, code_va: {:#X}, code: &{:?}, proven_va: {proven:?}, fr: {}, shards: &[",
            self.name, self.code_va, self.code, self.fr
        )
        .unwrap();
        for (index, shard) in shards.iter().enumerate() {
            out.push_str(&shard.source);
            write!(
                table,
                "Shard {{ start: {:#X}, end: {:#X}, run: {}_{index} }}, ",
                self.va(self.compiled.start + shard.words.start),
                self.va(self.compiled.start + shard.words.end),
                self.name
            )
            .unwrap();
        }
        table.push_str("] },\n");
    }
}

fn harness(name: &str, programs: &[Program], target_words: usize, main: &str) -> String {
    let (mut runners, mut table) = (String::new(), String::new());
    for program in programs {
        program.emit(target_words, &mut runners, &mut table);
    }
    let source = format!(
        "{HARNESS}\n{runners}\nstatic PROGRAMS: &[Program] = &[\n{table}];\n\nfn main() {{\n{main}\n}}\n"
    );
    let out_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    let source_path = out_dir.join(format!("{name}.rs"));
    let binary_path = out_dir.join(name);
    std::fs::write(&source_path, source).expect("write the native turn harness");
    let mut compile = Command::new(std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into()));
    compile
        .args(["--edition=2021", "-Cdebuginfo=0", "-Awarnings"])
        .arg(&source_path);
    current_dev_interpreter_link_spec().apply_to_rustc(&mut compile);
    let compiled = compile
        .arg("-o")
        .arg(&binary_path)
        .output()
        .expect("invoke rustc");
    assert!(
        compiled.status.success(),
        "the native turn harness did not compile:\n{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let run = Command::new(&binary_path)
        .output()
        .expect("run the native turn harness");
    let stdout = String::from_utf8_lossy(&run.stdout).into_owned();
    assert!(
        run.status.success(),
        "native turns differ from dynamic blocks:\n{stdout}\n{}",
        String::from_utf8_lossy(&run.stderr)
    );
    stdout
}

#[test]
fn a_turn_is_never_split_between_the_lanes() {
    // An image that ends in a load whose use lies behind it, unproven code with
    // proven code behind it, and code whose branch pair can be patched.
    let image = Program::new(
        "image",
        0x8000_0500,
        &[JR_RA, NOP, LW_T0, ADDU_T1, NOP],
        0..3,
    );
    let gap = Program {
        code_follows: true,
        lookahead: true,
        ..Program::new("gap", 0x8000_0600, &[LW_T0, NOP, NOP, LW_T0], 0..3)
    };
    let pair = Program::new(
        "pair",
        0x8000_0700,
        &[LW_T0, ADDU_T1, JR_RA, NOP, NOP],
        0..4,
    );
    // Under FR=0 `ft` names the physical register, so f3 is not the high word
    // of f2, and a double loaded into f26 leaves f27 alone (#980).
    let fr0 = Program::new(
        "fr0",
        0x8000_0800,
        &[
            0xD7BA_0008, // ldc1  f26, 8(sp)
            0x4603_0100, // add.s f4, f0, f3
            0x461B_2100, // add.s f4, f4, f27
            0xE7A4_0020, // swc1  f4, 32(sp)
            0x8FA9_0020, // lw    t1, 32(sp)
            JR_RA,
            NOP,
        ],
        0..7,
    );
    // The dynamic block limit is 64, and the pair would be 64 and 65.
    let mut long = vec![ADDIU_T1; 63];
    long.extend([JR_RA, NOP]);
    let long = Program::new("long", 0x8000_0900, &long, 0..65);
    let spin = Program::new("spin", 0x8000_0B00, &[LW_T0, B_SELF, ADDIU_T1, NOP], 0..3);
    let case = |program, name, entry: u32, instructions, patches: &[(u32, u32)], expected| {
        let (stall, t1, native_turns): (u32, u32, u32) = expected;
        format!(
            "Case {{ program: {program}, name: {name:?}, entry: {entry:#X}, instructions: {instructions}, \
             patches: &{patches:?}, stall: {stall}, t1: {t1}, native_turns: {native_turns} }}"
        )
    };
    let old_t1 = 9 * 0x0101;
    let cases = [
        case(
            0,
            "image ends in a load",
            image.va(2),
            3,
            &[],
            (LINE_MISS + 1, 14, 0),
        ),
        case(
            1,
            "gap as compiled",
            gap.va(0),
            3,
            &[],
            (LINE_MISS, old_t1, 1),
        ),
        case(
            1,
            "patched second word",
            gap.va(0),
            3,
            &[(gap.va(1), ADDU_T1)],
            (LINE_MISS + 1, 14, 0),
        ),
        case(
            1,
            "patched last word",
            gap.va(0),
            3,
            &[(gap.va(2), ADDIU_T1)],
            (LINE_MISS, old_t1 + 5, 0),
        ),
        case(
            2,
            "pair as compiled",
            pair.va(0),
            4,
            &[],
            (LINE_MISS + 1, 14, 1),
        ),
        case(
            2,
            "patched delay slot",
            pair.va(0),
            4,
            &[(pair.va(3), ADDIU_T1)],
            (LINE_MISS + 1, 19, 0),
        ),
        case(
            2,
            "patched second word before a pair",
            pair.va(0),
            4,
            &[(pair.va(1), LW_T0_AGAIN)],
            (LINE_MISS + 1, old_t1, 0),
        ),
        case(
            2,
            "patched word behind the turn",
            pair.va(0),
            4,
            &[(pair.va(4), ADDIU_T1)],
            (LINE_MISS + 1, 14, 1),
        ),
        // 1.0 + 1.375 + 11.0. Two latencies of 2, the second add waits for the
        // first, and the load for the store.
        case(
            3,
            "FR=0 operands",
            fr0.va(0),
            7,
            &[],
            (LINE_MISS + 6, 13.375f32.to_bits(), 1),
        ),
        case(
            4,
            "a pair past the limit",
            long.va(0),
            65,
            &[],
            (9 * LINE_MISS, old_t1 + 5 * 63, 2),
        ),
        // Entered in front of the loop, then twice at the branch.
        case(
            5,
            "a branch to itself",
            spin.va(0),
            7,
            &[],
            (LINE_MISS, old_t1 + 5 * 3, 3),
        ),
    ];
    let main = format!(
        "    run_cases(&[\n        {},\n    ]);",
        cases.join(",\n        ")
    );
    harness(
        "fn64_native_turns",
        &[image, gap, pair, fr0, long, spin],
        128,
        &main,
    );
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, bound: u32) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as u32 % bound
    }
    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len() as u32) as usize]
    }
}

fn i_type(op: u32, rs: u32, rt: u32, imm: u32) -> u32 {
    op << 26 | rs << 21 | rt << 16 | (imm & 0xffff)
}

/// One instruction, not a transfer. `t0` to `t3` keep dependencies common.
fn straight(rng: &mut Rng, fr: bool) -> u32 {
    const SP: u32 = 29;
    let reg = |rng: &mut Rng| 8 + rng.below(4);
    let (rs, rt, rd) = (reg(rng), reg(rng), reg(rng));
    let slot = 8 * rng.below(12);
    match rng.below(28) {
        0..=5 => i_type(rng.pick(&[0x23, 0x23, 0x21, 0x24, 0x37]), SP, rt, slot),
        6..=8 => i_type(rng.pick(&[0x2b, 0x2b, 0x29, 0x3f]), SP, rt, slot),
        // Store an instruction ahead of or behind this one.
        9 => i_type(0x2b, 16, 18 + rng.below(2), 4 * rng.below(110)),
        10..=12 => rs << 21 | rt << 16 | rd << 11 | rng.pick(&[0x21, 0x23, 0x25, 0x2b]),
        13 | 14 => i_type(rng.pick(&[0x09, 0x0a, 0x0c]), rs, rt, rng.below(64)),
        15 => rs << 21 | rt << 16 | rng.pick(&[0x18, 0x19]),
        16 => rd << 11 | rng.pick(&[0x10, 0x12]),
        // mfc0 rt, Count sees the stalls booked so far.
        17 => 0x4000_4800 | rt << 16,
        // mtc0 zero, Compare and an I-cache index invalidate end a block.
        18 => rng.pick(&[0x4080_5800, i_type(0x2f, 16, 0, 4 * slot)]),
        // Singles name any register, doubles an even one under FR=0.
        19 => i_type(rng.pick(&[0x31, 0x39]), SP, rng.below(32), slot),
        20 => i_type(
            rng.pick(&[0x35, 0x3d]),
            SP,
            rng.below(32) & if fr { 31 } else { 30 },
            slot,
        ),
        // Unaligned halves, LL/SC, and an address that may be misaligned.
        21 => i_type(
            rng.pick(&[0x22, 0x26, 0x2a, 0x2e, 0x1a, 0x1b, 0x2c, 0x2d]),
            SP,
            rt,
            rng.below(64),
        ),
        22 => i_type(rng.pick(&[0x30, 0x38]), SP, rt, slot),
        23 => match rng.below(8) {
            0 => i_type(rng.pick(&[0x23, 0x2b, 0x21]), SP, rt, slot + 1),
            // syscall, break, teq, and overflowing add
            1 => rng.pick(&[
                0x0c,
                0x0d,
                rs << 21 | rt << 16 | 0x34,
                rs << 21 | rt << 16 | rd << 11 | 0x20,
            ]),
            // mfc0 rt, Random and Status
            2 | 3 => 0x4000_0800 | rt << 16,
            4 => 0x4000_6000 | rt << 16,
            _ => 0x4400_0000 | rng.pick(&[0, 4]) << 21 | rt << 16 | rng.below(32) << 11,
        },
        _ => {
            let (ft, fs, fd) = (rng.below(32), rng.below(32), rng.below(32));
            match rng.below(6) {
                // mov.s and c.lt.s
                0 => 0x4600_0006 | fs << 11 | fd << 6,
                1 => 0x4600_003c | ft << 16 | fs << 11,
                op => 0x4600_0000 | ft << 16 | fs << 11 | fd << 6 | op % 3,
            }
        }
    }
}

/// Without being a transfer.
fn ends_a_run(word: u32) -> bool {
    let instr = fn64_cpu_runtime::decode(word);
    instr.terminates_dynamic_basic_block() && !instr.has_delay_slot()
}

fn transfer(rng: &mut Rng, at: usize, len: usize, code_va: u32) -> u32 {
    let target = rng.below(len as u32);
    let offset = (target as i32 - at as i32 - 1) as u32;
    let (rs, rt) = (8 + rng.below(4), 8 + rng.below(4));
    match rng.below(12) {
        0..=3 => i_type(rng.pick(&[0x04, 0x05]), rs, rt, offset),
        4 | 5 => i_type(rng.pick(&[0x14, 0x15]), rs, rt, offset),
        6 => i_type(0x01, rs, rng.pick(&[0, 1, 2, 3, 0x11]), offset),
        7 => i_type(0x11, 0x08, rng.below(4), offset),
        8 | 9 => rng.pick(&[2, 3]) << 26 | ((code_va >> 2) + target) & 0x03ff_ffff,
        10 => JR_RA,
        _ => 17 << 21 | 31 << 11 | 0x09, // jalr s1
    }
}

fn generated(index: u64) -> Program {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d ^ index << 40 ^ (index + 1));
    for _ in 0..8 {
        rng.below(2);
    }
    let fr = rng.below(2) == 0;
    // Half of the programs cross a page.
    let code_va = if index % 2 == 0 {
        0x8000_2000
    } else {
        0x8000_1000 - 4 * (20 + rng.below(60))
    };
    let len = 110;
    // A quarter of the programs have runs longer than a dynamic block.
    let spacing = rng.pick(&[4, 7, 12, 90]);
    let long_runs = spacing == 90;
    let mut code: Vec<u32> = Vec::new();
    while code.len() < len {
        let after_transfer = code
            .last()
            .is_some_and(|&word| fn64_cpu_runtime::decode(word).has_delay_slot());
        let word = if !after_transfer && rng.below(spacing) == 0 {
            transfer(&mut rng, code.len(), len, code_va)
        } else {
            straight(&mut rng, fr)
        };
        let word = if long_runs && ends_a_run(word) {
            NOP
        } else {
            word
        };
        code.push(word);
    }
    let compiled = rng.below(12) as usize..len - 1 - rng.below(16) as usize;
    // What the ends of the compiled part are about.
    let last = compiled.end - 1;
    match rng.below(4) {
        0 => (code[last], code[last + 1]) = (LW_T0, ADDU_T1),
        1 => code[last] = JR_RA,
        2 => (code[last - 1], code[last]) = (JR_RA, LW_T0),
        _ => {}
    }
    let gap = rng.below(2) == 0;
    Program {
        code_follows: gap,
        lookahead: gap,
        fr,
        ..Program::new(&format!("generated_{index}"), code_va, &code, compiled)
    }
}

#[test]
fn generated_programs_take_the_same_turns_in_both_lanes() {
    let programs: Vec<_> = (0..24).map(generated).collect();
    assert!(
        programs.iter().any(|program| program.fr) && programs.iter().any(|program| !program.fr)
    );
    let stdout = harness(
        "fn64_native_turns_generated",
        &programs,
        32,
        "    run_generated(200);",
    );
    let counts: Vec<u32> = stdout
        .split_whitespace()
        .filter_map(|word| word.parse().ok())
        .collect();
    let [turns, native] = counts[..] else {
        panic!("no turn counts in {stdout:?}");
    };
    println!("{native} of {turns} turns ran natively");
    // Both lanes must have had real work.
    assert!(native > turns / 3 && native < turns, "{native} of {turns}");
}

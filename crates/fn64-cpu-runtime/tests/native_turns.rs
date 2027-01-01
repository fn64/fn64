//! A native turn must be one dynamic basic block (#1041).
//!
//! Real emitted shards run beside the dynamic lane, which takes every entry
//! they refuse. Each turn must retire the same instructions, book the same
//! stall, leave through the same exit and leave the same registers and memory.
//!
//! The legacy dense resident form runs on to the next transfer
//! (#1122). `support/resident_turns_harness.rs` says how those are compared, and
//! lists the differences that are known.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::Command;

mod support;
use support::current_dev_interpreter_link_spec;

use fn64_cpu_runtime::BankId;
use fn64_cpu_runtime_codegen::{
    emit_dense_bank_shard_runner_function_with_delay_predecessor, DenseBankShardInput,
    LinkCallLowering, TurnBank, TurnBlock,
};

/// The field probe includes both files too, and has no interpreter.
const HARNESS: &str = concat!(
    "use fn64_cpu_runtime::run_bank;\n",
    include_str!("support/native_turns_harness.rs"),
    include_str!("support/resident_turns_harness.rs")
);

/// How native code stands in for the dynamic lane.
#[derive(Clone, Copy, PartialEq)]
enum Form {
    /// Live field builds: every turn is one dynamic block, or is refused.
    Fixed,
    FixedC,
    /// Legacy dense form: a turn runs on to the next transfer.
    Resident,
    ResidentC,
}

const LW_T0: u32 = 0x8FA8_0000; // lw t0, 0(sp)
const LW_T0_AGAIN: u32 = 0x8FA8_0004; // lw t0, 4(sp)
const ADDU_T1: u32 = 0x0108_4821; // addu t1, t0, t0
const ADDIU_T1: u32 = 0x2529_0005; // addiu t1, t1, 5
const JR_RA: u32 = 0x03E0_0008;
const NOP: u32 = 0;
const B_SELF: u32 = 0x1000_FFFF; // b .
const BC1T: u32 = 0x4501_0001;
const J_NOWHERE: u32 = 0x0820_0000; // j 0x80800000
const JAL_NOWHERE: u32 = 0x0C20_0000;
const J_LIMIT: u32 = 0x0800_0800; // j 0x80002000
const LDC2: u32 = 0xD828_4800;
const LWC2: u32 = 0xC808_3800;
const LINE_MISS: u32 = 19 + 30;
const DATA_MISS: u32 = 9 + 30 + 6;
const CU1: u32 = 0x2000_0000;
const CU2: u32 = 0x4000_0000;
const FR: u32 = 0x0400_0000;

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
    /// CP0 Status: COP1 usable, and FR as the program wants it.
    status: u32,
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
            status: CU1,
        }
    }

    fn va(&self, index: usize) -> u32 {
        self.code_va + 4 * index as u32
    }

    /// The compiled words of each shard and its source.
    fn fixed_shards(
        &self,
        target_words: usize,
        c: Option<&mut String>,
    ) -> Vec<(std::ops::Range<usize>, String)> {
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
        if let Some(c) = c {
            return block
                .emit_c(&bank, target_words, |shard| {
                    format!("{}_{shard}", self.name)
                })
                .unwrap()
                .into_iter()
                .map(|shard| {
                    c.push_str(&shard.source);
                    (shard.words, shard.wrapper)
                })
                .collect();
        }
        block
            .emit(&bank, target_words, |shard| {
                format!("{}_{shard}", self.name)
            })
            .unwrap()
            .into_iter()
            .map(|shard| (shard.words, shard.source))
            .collect()
    }

    /// Cut as `gate_rom_recompile` cuts a proven block.
    fn resident_shards(
        &self,
        target_words: usize,
        mut c: Option<&mut String>,
    ) -> Vec<(std::ops::Range<usize>, String)> {
        let words = &self.code[self.compiled.clone()];
        let start = self.va(self.compiled.start);
        let end = self.va(self.compiled.end);
        (0..words.len())
            .step_by(target_words)
            .enumerate()
            .map(|(index, first)| {
                let last = (first + target_words).min(words.len());
                let shard = DenseBankShardInput {
                    name: &format!("{}_{index}", self.name),
                    bank: BankId::new(1),
                    image_vram_start: start,
                    image_vram_end: end,
                    artifact_vram_start: start,
                    artifact_vram_end: end,
                    shard_vram_start: start + 4 * first as u32,
                    words: &words[first..last],
                    delay_lookahead: self.code.get(self.compiled.start + last).copied(),
                    verify_live_words: true,
                };
                let after_transfer =
                    first > 0 && fn64_cpu_runtime::decode(words[first - 1]).has_delay_slot();
                if let Some(c) = c.as_mut() {
                    let generated = fn64_cpu_runtime_codegen::turns::c::resident(
                        &shard,
                        after_transfer,
                        LinkCallLowering::RuntimeResolved,
                    )
                    .unwrap();
                    c.push_str(&generated.source);
                    return (first..last, generated.wrapper);
                }
                let source = emit_dense_bank_shard_runner_function_with_delay_predecessor(
                    &shard,
                    after_transfer,
                    LinkCallLowering::RuntimeResolved,
                );
                (first..last, source.unwrap())
            })
            .collect()
    }

    /// Append the runners to `out` and the table entry to `table`.
    fn emit(
        &self,
        form: Form,
        target_words: usize,
        out: &mut String,
        table: &mut String,
        c: &mut String,
    ) {
        let shards = match form {
            Form::Fixed => self.fixed_shards(target_words, None),
            Form::FixedC => self.fixed_shards(target_words, Some(c)),
            Form::Resident => self.resident_shards(target_words, None),
            Form::ResidentC => self.resident_shards(target_words, Some(c)),
        };
        let proven = self.code_follows.then(|| self.va(self.compiled.end));
        write!(
            table,
            "    Program {{ name: {:?}, bank: BANK, code_va: {:#X}, code: &{:?}, proven_va: {proven:?}, status: {:#X}, shards: &[",
            self.name, self.code_va, self.code, self.status
        )
        .unwrap();
        for (index, (words, source)) in shards.iter().enumerate() {
            out.push_str(source);
            write!(
                table,
                "Shard {{ start: {:#X}, end: {:#X}, run: {}_{index} }}, ",
                self.va(self.compiled.start + words.start),
                self.va(self.compiled.start + words.end),
                self.name
            )
            .unwrap();
        }
        table.push_str("] },\n");
    }
}

fn harness(
    name: &str,
    form: Form,
    programs: &[Program],
    target_words: usize,
    main: &str,
) -> String {
    let (mut runners, mut table) = (String::new(), String::new());
    let mut c = String::new();
    for program in programs {
        program.emit(form, target_words, &mut runners, &mut table, &mut c);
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
    #[cfg(feature = "diagnostic-targeted-checkpoint")]
    compile.args(["--cfg", r#"feature="diagnostic-targeted-checkpoint""#]);
    if !c.is_empty() {
        let path = source_path.with_extension("c");
        let object = path.with_extension("o");
        std::fs::write(&path, c).unwrap();
        assert!(Command::new("clang")
            .args(fn64_cpu_runtime_codegen::turns::c::C_FLAGS)
            .arg(path)
            .arg("-o")
            .arg(&object)
            .status()
            .unwrap()
            .success());
        compile
            .arg("-C")
            .arg(format!("link-arg={}", object.display()));
    }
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
    if form == Form::Resident {
        let c = harness(
            &format!("{name}_c"),
            Form::ResidentC,
            programs,
            target_words,
            main,
        );
        assert_eq!(stdout, c, "C and Rust classified different resident turns");
    }
    stdout
}

/// Fixed scenarios, and the table of [`Case`]s for the harness.
fn scenarios() -> (Vec<Program>, String) {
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
    // The dynamic block limit is 64, and the pair would be 64 and 65. The turn
    // ends after 63 and checks the branch.
    let mut long = vec![ADDIU_T1; 63];
    long.extend([JR_RA, NOP]);
    let long = Program::new("long", 0x8000_0900, &long, 0..65);
    let mut straight = vec![ADDIU_T1; 64];
    straight.extend([JR_RA, NOP]);
    let straight = Program::new("straight", 0x8000_0900, &straight, 0..66);
    let spin = Program::new("spin", 0x8000_0B00, &[LW_T0, B_SELF, ADDIU_T1, NOP], 0..3);
    // Whether a block here ends after 63 or 64 instructions depends on the last
    // of the 64 words, which may be a branch or not.
    let mut limit = vec![NOP; 66];
    limit[62] = LW_T0;
    limit[63] = JR_RA;
    let gap_of = |name: &str, code: &[u32]| Program {
        code_follows: true,
        ..Program::new(name, 0x8000_2000, code, 0..66)
    };
    limit.push(NOP);
    let branch_at_limit = gap_of("branch_at_limit", &limit);
    limit[63] = ADDU_T1;
    let use_at_limit = gap_of("use_at_limit", &limit);
    // Loops back whether word 64 is a branch or not.
    let loop_of = |name: &str, word: u32| {
        let mut code = vec![NOP; 69];
        (code[62], code[63], code[65]) = (LW_T0, word, J_LIMIT);
        Program::new(name, 0x8000_2000, &code, 0..67)
    };
    let loop_branch = loop_of("loop_branch", J_LIMIT);
    let loop_use = loop_of("loop_use", ADDU_T1);
    // A turn that replaces the branch behind it goes on to its end.
    let mut store = vec![NOP; 69];
    (store[10], store[63], store[65]) = (0xAE12_00FC, J_LIMIT, J_LIMIT); // sw s2, 252(s0)
    let store_next = Program::new("store_next", 0x8000_2000, &store, 0..67);
    // Runs of 63 that end at a page, at the last compiled word, and at a branch
    // that is no native form.
    let mut run = vec![ADDIU_T1; 63];
    run.extend([JR_RA, NOP, NOP]);
    let page_edge = Program::new("page_edge", 0x8000_1000 - 4 * 63, &run, 0..65);
    let image_edge = Program {
        lookahead: true,
        ..Program::new("image_edge", 0x8000_2000, &run, 0..63)
    };
    run[63] = J_NOWHERE;
    let nowhere_next = Program::new("nowhere_next", 0x8000_2000, &run, 0..65);
    let short = |name: &str, words: &[u32]| {
        let mut code = words.to_vec();
        code.resize(8, NOP);
        Program::new(name, 0x8000_2000, &code, 0..8)
    };
    let bc1 = short("bc1", &[BC1T, ADDIU_T1]);
    let jump_nowhere = short("jump_nowhere", &[J_NOWHERE, NOP]);
    let call_nowhere = short("call_nowhere", &[JAL_NOWHERE, NOP]);
    let ldc2 = short("ldc2", &[LDC2, JR_RA, NOP]);
    let lwc2 = short("lwc2", &[LWC2, JR_RA, NOP]);
    let full = |program,
                name,
                entry: u32,
                instructions,
                patches: &[(u32, u32)],
                later: &[(usize, u32, u32)],
                status: u32,
                expected| {
        let (stall, t1, native_turns): (u32, u32, u32) = expected;
        format!(
            "Case {{ program: {program}, name: {name:?}, entry: {entry:#X}, instructions: {instructions}, \
             patches: &{patches:?}, later: &{later:?}, status: {status:#X}, stall: {stall}, t1: {t1}, \
             native_turns: {native_turns}, first_budget: None, backed: STORAGE }}"
        )
    };
    let case = |program, name, entry, instructions, patches: &[(u32, u32)], expected| {
        full(
            program,
            name,
            entry,
            instructions,
            patches,
            &[],
            CU1,
            expected,
        )
    };
    // RDRAM ends in front of word 64 of a program at 0x80000900.
    let cut_short = |program, name, expected| {
        case(program, name, 0x8000_0900, 64, &[], expected).replace("STORAGE", "0x9FC")
    };
    let old_t1 = 9 * 0x0101;
    let cases = [
        case(
            0,
            "image ends in a load",
            image.va(2),
            3,
            &[],
            (LINE_MISS + DATA_MISS + 1, 14, 0),
        ),
        case(
            1,
            "gap as compiled",
            gap.va(0),
            3,
            &[],
            (LINE_MISS + DATA_MISS, old_t1, 1),
        ),
        case(
            1,
            "patched second word",
            gap.va(0),
            3,
            &[(gap.va(1), ADDU_T1)],
            (LINE_MISS + DATA_MISS + 1, 14, 0),
        ),
        case(
            1,
            "patched last word",
            gap.va(0),
            3,
            &[(gap.va(2), ADDIU_T1)],
            (LINE_MISS + DATA_MISS, old_t1 + 5, 0),
        ),
        case(
            2,
            "pair as compiled",
            pair.va(0),
            4,
            &[],
            (LINE_MISS + DATA_MISS + 1, 14, 1),
        ),
        case(
            2,
            "patched delay slot",
            pair.va(0),
            4,
            &[(pair.va(3), ADDIU_T1)],
            (LINE_MISS + DATA_MISS + 1, 19, 0),
        ),
        case(
            2,
            "patched second word before a pair",
            pair.va(0),
            4,
            &[(pair.va(1), LW_T0_AGAIN)],
            (LINE_MISS + DATA_MISS + 1, old_t1, 0),
        ),
        case(
            2,
            "patched word behind the turn",
            pair.va(0),
            4,
            &[(pair.va(4), ADDIU_T1)],
            (LINE_MISS + DATA_MISS + 1, 14, 1),
        ),
        // 1.0 + 1.375 + 11.0. Two latencies of 2, the second add waits for the
        // first, and the load for the store.
        case(
            3,
            "FR=0 operands",
            fr0.va(0),
            7,
            &[],
            (LINE_MISS + 2 * DATA_MISS + 6, 13.375f32.to_bits(), 1),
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
            (LINE_MISS + DATA_MISS, old_t1 + 5 * 3, 3),
        ),
        case(
            6,
            "the branch past the limit patched away",
            0x8000_2000,
            66,
            &[(0x8000_20fc, ADDU_T1)],
            (9 * LINE_MISS + DATA_MISS + 1, 14, 1),
        ),
        // Restoring the consumer discards the first pass's 63-word cut.
        // The load and its use now share a turn and incur one interlock.
        full(
            7,
            "the word past a cached block patched back",
            0x8000_2000,
            131,
            &[(0x8000_20fc, J_LIMIT)],
            &[(2, 0x8000_20fc, ADDU_T1)],
            CU1,
            (9 * LINE_MISS + DATA_MISS + 1, 14, 2),
        ),
        // Word 64 flipped both ways. In the passes where it is not the compiled
        // word the first turn is dynamic, from the second time on a cached one.
        case(
            13,
            "a branch at the limit",
            0x8000_2000,
            130,
            &[],
            (9 * LINE_MISS + DATA_MISS, old_t1, 4),
        ),
        case(
            13,
            "a branch at the limit, cold without it",
            0x8000_2000,
            67,
            &[(0x8000_20fc, ADDU_T1)],
            (9 * LINE_MISS + DATA_MISS + 1, 14, 1),
        ),
        full(
            13,
            "a branch at the limit, warm without it",
            0x8000_2000,
            65 + 67 + 65 + 67 + 65,
            &[],
            &[
                (2, 0x8000_20fc, ADDU_T1),
                (4, 0x8000_20fc, J_LIMIT),
                (6, 0x8000_20fc, ADDU_T1),
                (8, 0x8000_20fc, J_LIMIT),
            ],
            CU1,
            (9 * LINE_MISS + DATA_MISS + 2, 14, 8),
        ),
        case(
            14,
            "a run through the limit",
            0x8000_2000,
            134,
            &[],
            (9 * LINE_MISS + DATA_MISS + 2, 14, 4),
        ),
        case(
            14,
            "a run through the limit, cold with a branch",
            0x8000_2000,
            65,
            &[(0x8000_20fc, J_LIMIT)],
            (9 * LINE_MISS + DATA_MISS, old_t1, 0),
        ),
        full(
            14,
            "a run through the limit, warm with a branch",
            0x8000_2000,
            67 + 65 + 67 + 65 + 67,
            &[],
            &[
                (2, 0x8000_20fc, J_LIMIT),
                (4, 0x8000_20fc, ADDU_T1),
                (6, 0x8000_20fc, J_LIMIT),
                (8, 0x8000_20fc, ADDU_T1),
            ],
            CU1,
            (9 * LINE_MISS + DATA_MISS + 3, 14, 6),
        ),
        case(
            15,
            "a turn that replaces the branch behind it",
            0x8000_2000,
            67,
            &[],
            (9 * LINE_MISS + DATA_MISS, old_t1 + 5, 1),
        ),
        // The page ends the block first, so the word behind it is not checked.
        case(
            16,
            "a run to the end of a page",
            page_edge.va(0),
            63,
            &[(page_edge.va(63), ADDIU_T1)],
            (8 * LINE_MISS, old_t1 + 5 * 63, 1),
        ),
        case(
            17,
            "a run to the last compiled word",
            0x8000_2000,
            63,
            &[],
            (8 * LINE_MISS, old_t1 + 5 * 63, 0),
        ),
        case(
            18,
            "a run to a jump to no device",
            0x8000_2000,
            63,
            &[],
            (8 * LINE_MISS, old_t1 + 5 * 63, 1),
        ),
        cut_short(
            4,
            "a branch at the limit that is not in memory",
            (8 * LINE_MISS, old_t1 + 5 * 63, 0),
        ),
        cut_short(
            19,
            "a run through the limit that is not in memory",
            (8 * LINE_MISS, old_t1 + 5 * 63, 0),
        ),
        full(
            8,
            "a COP1 branch without COP1",
            0x8000_2000,
            2,
            &[],
            &[],
            0,
            (LINE_MISS, old_t1, 0),
        ),
        case(
            8,
            "a COP1 branch",
            0x8000_2000,
            2,
            &[],
            (LINE_MISS, old_t1 + 5, 1),
        ),
        // No code runs at a direct-mapped address in user mode.
        full(
            2,
            "a turn in user mode",
            0x8000_0700,
            1,
            &[],
            &[],
            CU1 | 2 << 3,
            (0, old_t1, 0),
        ),
        full(
            2,
            "a turn in user mode with EXL set",
            0x8000_0700,
            4,
            &[],
            &[],
            CU1 | 2 << 3 | 2,
            (LINE_MISS + DATA_MISS + 1, 14, 1),
        ),
        case(
            9,
            "a jump to no device",
            0x8000_2000,
            2,
            &[],
            (LINE_MISS, old_t1, 0),
        ),
        case(
            10,
            "a call to no device",
            0x8000_2000,
            2,
            &[],
            (LINE_MISS, old_t1, 0),
        ),
        full(
            11,
            "an unsupported ldc2",
            0x8000_2000,
            3,
            &[],
            &[],
            CU2,
            (0, old_t1, 0),
        ),
        full(
            12,
            "an unsupported lwc2",
            0x8000_2000,
            3,
            &[],
            &[],
            CU2,
            (0, old_t1, 0),
        ),
    ];
    let programs = vec![
        image,
        gap,
        pair,
        fr0,
        long,
        spin,
        branch_at_limit,
        use_at_limit,
        bc1,
        jump_nowhere,
        call_nowhere,
        ldc2,
        lwc2,
        loop_branch,
        loop_use,
        store_next,
        page_edge,
        image_edge,
        nowhere_next,
        straight,
    ];
    (
        programs,
        format!("&[\n        {},\n    ]", cases.join(",\n        ")),
    )
}

#[test]
fn a_turn_is_never_split_between_the_lanes() {
    let (programs, cases) = scenarios();
    let main = format!("    run_cases({cases});");
    harness("fn64_native_turns", Form::Fixed, &programs, 128, &main);
}

#[test]
fn a_resident_store_and_load_share_their_interlock_across_a_shard_target() {
    // The two-word shard target falls between the store and the load.
    let words = [NOP, 0xafa0_0004, LW_T0, ADDU_T1, JR_RA, NOP];
    let program = Program::new("store_load", 0x8000_0500, &words, 0..words.len());
    let check = format!(
        "run_cases(&[Case {{ program: 0, name: \"store/load across cut\", entry: {}, instructions: 6,
            patches: &[], later: &[], status: {CU1}, stall: {}, t1: 14, native_turns: 1,
            first_budget: None, backed: STORAGE }}]);",
        program.code_va,
        LINE_MISS + DATA_MISS + 2
    );
    harness("fn64_store_load", Form::Fixed, &[program], 2, &check);
}

/// A scenario for the resident form: code from 0x80002000 on, and `t1` after it.
struct ResidentCase {
    name: &'static str,
    code: &'static [u32],
    /// How many of the words are compiled.
    compiled: usize,
    patch: Option<(usize, u32)>,
    instructions: u32,
    first_budget: Option<u32>,
    status: u32,
    t1: u32,
}

const OLD_T1: u32 = 9 * 0x0101;
const LONG_RUN: [u32; 102] = {
    let mut code = [ADDIU_T1; 102];
    (code[100], code[101]) = (JR_RA, NOP);
    code
};
const RESIDENT_CASES: [ResidentCase; 44] = {
    const fn case(name: &'static str, code: &'static [u32], t1: u32) -> ResidentCase {
        ResidentCase {
            name,
            code,
            compiled: code.len(),
            patch: None,
            instructions: code.len() as u32,
            first_budget: None,
            status: CU1,
            t1,
        }
    }
    [
        case(
            "a negative half",
            // addiu t0, zero, -2; sh t0, 0(sp); lh t1, 0(sp)
            &[0x2408_FFFE, 0xA7A8_0000, 0x87A9_0000, JR_RA, NOP],
            0xFFFF_FFFE,
        ),
        case(
            "an unsigned comparison",
            // addiu t0, zero, -1; sltu t1, zero, t0
            &[0x2408_FFFF, 0x0008_482B, JR_RA, NOP],
            1,
        ),
        case(
            "a half in the low part of a word",
            // sh t0, 2(sp); lw t1, 0(sp)
            &[0xA7A8_0002, 0x8FA9_0000, JR_RA, NOP],
            0x0808,
        ),
        case(
            "the left part of an unaligned word",
            // lwl t1, 1(sp)
            &[0x8BA9_0001, JR_RA, NOP],
            0x0000_0709,
        ),
        case(
            "the high half of a product",
            // lui t0, 0x4000; multu t0, t0; mfhi t1
            &[0x3C08_4000, 0x0108_0019, 0x0000_4810, JR_RA, NOP],
            0x1000_0000,
        ),
        ResidentCase {
            instructions: 5,
            ..case(
                "a slot that changes the condition",
                // bne t0, zero, +2; addu t0, zero, zero; nop; addiu t1, t1, 5
                &[0x1500_0002, 0x0000_4021, NOP, ADDIU_T1, JR_RA, NOP],
                OLD_T1 + 5,
            )
        },
        case(
            "a likely branch that is not taken",
            // bnel zero, zero, +2; addiu t1, t1, 5
            &[0x5400_0002, ADDIU_T1, JR_RA, NOP],
            OLD_T1,
        ),
        ResidentCase {
            instructions: 3,
            ..case(
                "a budget that ends in straight code",
                &[ADDIU_T1; 8],
                OLD_T1 + 15,
            )
        },
        // lw t1, 1(sp)
        case("a fault in a delay slot", &[JR_RA, 0x8FA9_0001], OLD_T1),
        case(
            "a word replaced ahead of the turn",
            // sw s2, 12(s0) stores addiu t1, t1, 5
            &[0xAE12_000C, NOP, NOP, NOP, JR_RA, NOP],
            OLD_T1 + 5,
        ),
        case(
            "a device register",
            // lui t2, 0xa400; sw t1, 16(t2); lw t1, 20(t2)
            &[0x3C0A_A400, 0xAD49_0010, 0x8D49_0014, JR_RA, NOP],
            0x8000_1015,
        ),
        ResidentCase {
            instructions: 5,
            ..case(
                "a call that links into its target register",
                // jalr s1, s1
                &[0x0220_8809, NOP, ADDIU_T1, ADDIU_T1, JR_RA, NOP],
                OLD_T1 + 5,
            )
        },
        // jalr ra, s1
        ResidentCase {
            instructions: 5,
            ..case(
                "a call",
                &[0x0220_F809, NOP, ADDIU_T1, ADDIU_T1, JR_RA, NOP],
                OLD_T1 + 5,
            )
        },
        case(
            "a reservation across eret",
            // mtc0 s1, EPC; ll t0, 0(sp); eret; nop; nop; sc t1, 0(sp)
            &[
                0x4091_7000,
                0xC3A8_0000,
                0x4200_0018,
                NOP,
                0xE3A9_0000,
                NOP,
                JR_RA,
                NOP,
            ],
            0,
        ),
        ResidentCase {
            status: 0,
            // lwc1 f4, 1(sp)
            ..case(
                "a misaligned COP1 load without COP1",
                &[0xC7A4_0001, JR_RA, NOP],
                OLD_T1,
            )
        },
        case(
            "a trapping division",
            // addiu t0, zero, 0x400; ctc1 t0, fcr31; mtc1 zero, f2;
            // div.s f4, f0, f2; mfc1 t1, f4
            &[
                0x2408_0400,
                0x44C8_F800,
                0x4480_1000,
                0x4602_0103,
                0x4409_2000,
                JR_RA,
                NOP,
            ],
            OLD_T1,
        ),
        ResidentCase {
            compiled: 2,
            patch: Some((2, ADDIU_T1)),
            ..case(
                "a patched delay slot behind the shard",
                &[NOP, JR_RA, NOP],
                OLD_T1 + 5,
            )
        },
        case(
            "a jump to an unaligned address",
            // addiu s1, s1, 2; jr s1
            &[0x2631_0002, 0x0220_0008, NOP, NOP, NOP],
            OLD_T1,
        ),
        // teq zero, t0
        case(
            "a trap in a delay slot that is not taken",
            &[JR_RA, 0x0008_0034],
            OLD_T1,
        ),
        // mfc0 t1, Count
        case("Count in a delay slot", &[JR_RA, 0x4009_4800], 0),
        ResidentCase {
            status: 0,
            // bnel t0, zero, +2
            ..case(
                "a branch in a delay slot without COP1",
                &[0x5500_0002, BC1T, NOP, NOP],
                OLD_T1,
            )
        },
        case("a jump in a delay slot", &[JR_RA, JR_RA, NOP], OLD_T1),
        case("ERET in a delay slot", &[JR_RA, 0x4200_0018, NOP], OLD_T1),
        ResidentCase {
            compiled: 1,
            instructions: 4,
            ..case(
                "jumps that end at their own second word, which is not compiled",
                // jr ra; jr s1
                &[JR_RA, 0x0220_0008, ADDIU_T1],
                OLD_T1 + 10,
            )
        },
        ResidentCase {
            instructions: 3,
            ..case(
                "a budget that ends in front of an unaligned address",
                &[0x2631_0002, 0x0220_0008, NOP, NOP, NOP],
                OLD_T1,
            )
        },
        // bnel t0, t0, +2; mfc0 t1, Count
        case(
            "Count in an annulled slot",
            &[0x5508_0002, 0x4009_4800, JR_RA, NOP],
            OLD_T1,
        ),
        case(
            "a write to Count in an annulled slot",
            // nop; mtc0 s1, EPC; bnel zero, zero, +2; mtc0 t0, Count
            &[NOP, 0x4091_7000, 0x5400_0002, 0x4088_4800, JR_RA, NOP],
            OLD_T1,
        ),
        ResidentCase {
            instructions: 3,
            ..case(
                "a budget that ends in front of a branch",
                &[LW_T0, ADDU_T1, JR_RA, NOP],
                14,
            )
        },
        ResidentCase {
            instructions: 8,
            ..case("a budget of eight", &[ADDIU_T1; 10], OLD_T1 + 40)
        },
        // ra is not behind the call before.
        case(
            "a call to no device that links",
            &[NOP, JAL_NOWHERE, NOP],
            OLD_T1,
        ),
        // mtc0 t0, Count; bnel zero, zero, +2; mtc0 zero, Count
        case(
            "a write to Count, then one in an annulled slot",
            &[NOP, 0x4088_4800, 0x5400_0002, 0x4080_4800],
            OLD_T1,
        ),
        // mtc0 s1, EPC; addiu s1, s1, 2; jr s1; mtc0 t0, Count
        case(
            "a write to Count in front of a fetch that faults",
            &[NOP, 0x4091_7000, 0x2631_0002, 0x0220_0008, 0x4088_4800, NOP],
            OLD_T1,
        ),
        // The write to Count ends a dynamic block, so the read is in a later one.
        case(
            "a read of Count two instructions into a turn",
            &[NOP, 0x4088_4800, MFC0_T2_COUNT, JR_RA, NOP],
            OLD_T1,
        ),
        // Here Count reads one more if a single cycle is added.
        case(
            "a read of Count one instruction into a turn",
            &[0x4088_4800, MFC0_T2_COUNT, JR_RA, NOP],
            OLD_T1,
        ),
        // addiu s1, s1, 2; jalr s1
        ResidentCase {
            instructions: 3,
            ..case(
                "a call whose budget ends in front of an unaligned address",
                &[0x2631_0002, 0x0220_F809, NOP, JR_RA, NOP],
                OLD_T1,
            )
        },
        // The first turn ends between the two stores.
        ResidentCase {
            first_budget: Some(1),
            ..case(
                "a store that the next one overwrites",
                // sw t0 and t2, 0(sp); lw t1, 0(sp)
                &[0xAFA8_0000, 0xAFAA_0000, 0x8FA9_0000, JR_RA, NOP],
                10 * 0x0101,
            )
        },
        case(
            "a byte in the middle of a word",
            // sb t0, 1(sp); lbu t1, 1(sp)
            &[0xA3A8_0001, 0x93A9_0001, JR_RA, NOP],
            8,
        ),
        case(
            "a double from COP1",
            // sdc1 f4, 0(sp); lw t1, 4(sp)
            &[0xF7A4_0000, 0x8FA9_0004, JR_RA, NOP],
            0x3FC0_0000,
        ),
        case("a run past the dynamic limit", &LONG_RUN, OLD_T1 + 5 * 100),
        // bnel zero, zero, +2; teq zero, t0
        case(
            "a trap in an annulled slot",
            &[0x5400_0002, 0x0008_0034, JR_RA, NOP],
            OLD_T1,
        ),
        ResidentCase {
            patch: Some((1, ADDU_T1)),
            ..case(
                "a patched slot that is annulled",
                &[0x5400_0002, ADDIU_T1, JR_RA, NOP],
                OLD_T1,
            )
        },
        case(
            "a write to Status that lets an interrupt in",
            // addiu t0, zero, 0x100; mtc0 t0, Cause; lui t0, 0x2000;
            // ori t0, t0, 0x101; mtc0 t0, Status
            &[
                0x2408_0100,
                0x4088_6800,
                0x3C08_2000,
                0x3508_0101,
                0x4088_6000,
                ADDIU_T1,
                JR_RA,
                NOP,
            ],
            OLD_T1 + 5,
        ),
        case(
            "an odd double under FR=0",
            // add.d f4, f1, f2
            &[0x4622_0900, JR_RA, NOP],
            OLD_T1,
        ),
        case(
            "an odd single under FR=0",
            // add.s f4, f0, f3; mfc1 t1, f4
            &[0x4603_0100, 0x4409_2000, JR_RA, NOP],
            0x4018_0000,
        ),
    ]
};

/// `cases` and [`RESIDENT_CASES`], whose programs go behind the others.
fn resident_scenarios(programs: &mut Vec<Program>, cases: String) -> String {
    let mut cases = cases.strip_suffix("]").unwrap().to_owned();
    for case in &RESIDENT_CASES {
        let index = programs.len();
        programs.push(Program::new(
            &format!("resident_{index}"),
            0x8000_2000,
            case.code,
            0..case.compiled,
        ));
        let patches: Vec<_> = (case.patch.iter())
            .map(|&(at, word)| (programs[index].va(at), word))
            .collect();
        write!(
            cases,
            "Case {{ program: {index}, name: {:?}, entry: 0x80002000, instructions: {}, patches: &{patches:?}, \
             later: &[], status: {:#X}, stall: 0, t1: {}, native_turns: 0, first_budget: {:?}, backed: STORAGE }}, ",
            case.name, case.instructions, case.status, case.t1, case.first_budget
        )
        .unwrap();
    }
    cases + "]"
}

#[test]
fn resident_turns_match_the_dynamic_lane_where_they_stop() {
    let (mut programs, cases) = scenarios();
    let cases = resident_scenarios(&mut programs, cases);
    let known = [
        (
            "a trap in a delay slot that is not taken",
            "RandomAfterUntakenTrap",
        ),
        ("a turn in user mode", "UserMode"),
        ("an unsupported ldc2", "Unsupported"),
        ("an unsupported lwc2", "Unsupported"),
        (
            "a branch at the limit that is not in memory",
            "CodeOutsideMemory",
        ),
        (
            "a run through the limit that is not in memory",
            "CodeOutsideMemory",
        ),
        ("a jump to no device", "NoDeviceTarget"),
        ("a call to no device", "NoDeviceTarget"),
        ("a call to no device that links", "NoDeviceTarget"),
    ]
    .map(|(case, cause)| format!("({case:?}, Known::{cause})"));
    let main = format!("    run_resident_cases({cases}, &[{}]);", known.join(", "));
    harness("fn64_resident_turns", Form::Resident, &programs, 128, &main);
}

/// Writes to Count, or something else in the same place.
const COUNT_OPS: [u32; 6] = [
    0x4088_4800, // mtc0 t0, Count
    0x4080_4800, // mtc0 zero, Count
    0x4089_4800, // mtc0 t1, Count
    MFC0_T2_COUNT,
    ADDIU_T1,
    NOP,
];
const MFC0_T2_COUNT: u32 = 0x400A_4800;

/// Straight code and pairs that go on behind their slot, then one of the ends:
/// a return, or a fault behind a slot, in one, or on the fetch of the target. The
/// first instruction and the end go through all combinations of `COUNT_OPS` and
/// places as `index` grows; what lies between is drawn.
fn counting(index: usize) -> Program {
    const MISALIGNED_LW: u32 = 0x8FA8_0001;
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ (index as u64 + 1) << 24);
    let mut code = Vec::new();
    for element in 0..4 + index % 5 {
        let (place, op) = if element == 0 {
            (index % 6, index / 6 % 6)
        } else {
            (rng.below(6) as usize, rng.below(6) as usize)
        };
        put_in_place(&mut code, place, COUNT_OPS[op]);
    }
    let op = COUNT_OPS[index / 5 % 6];
    code.extend(match index % 5 {
        0 => [JR_RA, op, NOP],
        1 => [0x0160_0008, op, NOP], // jr t3, which is unaligned
        2 => [0x0160_F809, op, NOP], // jalr t3
        3 => [0x1000_0001, op, MISALIGNED_LW],
        _ => [op, 0x1000_0001, MISALIGNED_LW],
    });
    code.push(NOP);
    let len = code.len();
    Program::new(&format!("counting_{index}"), PLACES_VA, &code, 0..len)
}

const PLACES_VA: u32 = 0x8000_2000;

/// Append `word` in one of six places: straight, or in the slot of a transfer that
/// goes on behind it, taken or not.
fn put_in_place(code: &mut Vec<u32>, place: usize, word: u32) {
    let next = PLACES_VA + 4 * code.len() as u32 + 8;
    code.extend(match place {
        0 => None,
        1 => Some(0x1000_0001),                           // beq zero, zero
        2 => Some(0x1400_0001),                           // bne zero, zero
        3 => Some(0x5000_0001),                           // beql zero, zero
        4 => Some(0x5400_0001),                           // bnel zero, zero
        _ => Some(0x0C00_0000 | next >> 2 & 0x03ff_ffff), // jal
    });
    code.push(word);
}

/// A form of store, and the bytes behind `sp` that it writes.
struct Store {
    name: &'static str,
    word: u32,
    bytes: std::ops::Range<u32>,
}

/// Every form of store, into the same two words of data.
const STORES: [Store; 15] = {
    const fn store(name: &'static str, word: u32, bytes: std::ops::Range<u32>) -> Store {
        Store { name, word, bytes }
    }
    [
        store("sw t0, 0(sp)", 0xAFA8_0000, 0..4),
        store("sw t1, 4(sp)", 0xAFA9_0004, 4..8),
        store("sh t2, 0(sp)", 0xA7AA_0000, 0..2),
        store("sh t3, 2(sp)", 0xA7AB_0002, 2..4),
        store("sb t0, 1(sp)", 0xA3A8_0001, 1..2),
        store("sb t1, 3(sp)", 0xA3A9_0003, 3..4),
        store("swl t2, 1(sp)", 0xABAA_0001, 1..4),
        store("swr t3, 2(sp)", 0xBBAB_0002, 0..3),
        store("sd t0, 0(sp)", 0xFFA8_0000, 0..8),
        store("sdl t1, 3(sp)", 0xB3A9_0003, 3..8),
        store("sdr t2, 4(sp)", 0xB7AA_0004, 0..5),
        store("swc1 f3, 0(sp)", 0xE7A3_0000, 0..4),
        store("sdc1 f4, 0(sp)", 0xF7A4_0000, 0..8),
        store("sc t3, 0(sp)", 0xE3AB_0000, 0..4),
        store("scd t0, 0(sp)", 0xF3A8_0000, 0..8),
    ]
};
/// Turns t0 to t3 into t4 to t7, and f3 and f4 into f7 and f0.
const OTHER_REGISTER: u32 = 4 << 16;

/// The pair of `STORES` that `storing(index)` holds.
fn stored_pair(index: usize) -> [&'static Store; 2] {
    [&STORES[index % 15], &STORES[index / 15]]
}

/// Two stores, each pair of `STORES` once as `index` grows, and a few more. Returns
/// the words of the two as well. With registers of distinct bytes each of the two
/// changes every byte that it writes.
fn storing(index: usize) -> (Program, [std::ops::Range<usize>; 2]) {
    // Not in the slot of `bnel`, which would be skipped.
    const PLACES: [usize; 5] = [0, 1, 2, 3, 5];
    let (first, second) = (index % 15, index / 15);
    let mut rng = Rng(0x2545_f491_4f6c_dd1d ^ (index as u64 + 1) << 24);
    let mut code = Vec::new();
    let mut words = [0..0, 0..0];
    let chosen = [
        (first, PLACES[(first + second) % 5], 0),
        (second, PLACES[(first + 2 * second) % 5], OTHER_REGISTER),
    ];
    for (at, (op, place, register)) in chosen.into_iter().enumerate() {
        let start = code.len();
        code.extend(match STORES[op].word >> 26 {
            0x38 => Some(0xC3A2_0000), // ll v0, 0(sp)
            0x3C => Some(0xD3A2_0000), // lld v0, 0(sp)
            _ => None,
        });
        put_in_place(&mut code, place, STORES[op].word ^ register);
        words[at] = start..code.len();
    }
    let extra = |rng: &mut Rng| STORES[rng.below(15) as usize].word;
    for _ in 0..2 {
        put_in_place(&mut code, rng.below(6) as usize, extra(&mut rng));
    }
    code.extend([JR_RA, extra(&mut rng), NOP]);
    let len = code.len();
    let program = Program::new(&format!("storing_{index}"), PLACES_VA, &code, 0..len);
    (program, words)
}

/// At the end of a turn only the last value of each byte is left to compare. So
/// the budget ends behind each store once.
#[test]
fn stores_match_wherever_the_budget_ends() {
    let mut programs = Vec::new();
    let (mut reaches, mut apart) = (String::new(), Vec::new());
    for index in 0..225 {
        let (program, words) = storing(index);
        programs.push(program);
        let pair = stored_pair(index);
        let [first, second] = [0, 1].map(|at| (pair[at].name, &words[at], &pair[at].bytes));
        write!(reaches, "[{first:?}, {second:?}], ").unwrap();
        let [a, b] = pair.map(|store| &store.bytes);
        if a.end.min(b.end) <= a.start.max(b.start) {
            apart.push(format!("{} and {}", pair[0].name, pair[1].name));
        }
    }
    let stdout = harness(
        "fn64_resident_turns_storing",
        Form::Resident,
        &programs,
        7,
        &format!(
            "    run_resident_cuts(Registers::DistinctBytes, &[], Reaches::Stores(&[{reaches}]));"
        ),
    );
    print!("{stdout}");
    println!(
        "{} pairs overwrite, {} cannot: {}",
        programs.len() - apart.len(),
        apart.len(),
        apart.join("; ")
    );
}

/// A Count write starts a new turn. Compare ends a dynamic block but
/// allows the native turn to continue to the Count read.
fn reading(index: usize) -> (Program, (usize, u32)) {
    let (before, between) = (index % 6, index / 6 % 4);
    let mut code = vec![NOP; before];
    if index < 24 {
        code.push(0x4088_4800); // mtc0 t0, Count
    }
    let start = if index < 24 { code.len() } else { 0 };
    code.push(0x4080_5800); // mtc0 zero, Compare
    code.extend(vec![ADDIU_T1; between]);
    let read = code.len();
    code.extend([MFC0_T2_COUNT, JR_RA, NOP]);
    let len = code.len();
    let program = Program::new(&format!("reading_{index}"), 0x8000_2000, &code, 0..len);
    (program, (read, (read - start) as u32))
}

/// Each program fits into one shard. A shard that ends in front of the read would
/// put it into the first block of the next turn.
#[test]
fn reads_of_count_match_in_a_later_block() {
    let (programs, reads): (Vec<_>, Vec<_>) = (0..48).map(reading).unzip();
    let stdout = harness(
        "fn64_resident_turns_reading",
        Form::Resident,
        &programs,
        16,
        &format!(
            "    run_resident_cuts(Registers::Plain, &[], Reaches::InLaterBlock(&{reads:?}));"
        ),
    );
    print!("{stdout}");
}

#[test]
fn a_thread_return_is_a_valid_end_of_a_resident_turn() {
    const JR_RA: u32 = 0x03E0_0008;
    let code = [0x2508_0001, JR_RA, 0x2529_0001, 0];
    let program = Program::new("thread_return", 0x8000_1000, &code, 0..4);
    let stdout = harness(
        "fn64_resident_thread_return",
        Form::Resident,
        &[program],
        32,
        "    run_thread_returns(0);",
    );
    assert_eq!(stdout, "ThreadReturn 3\nto 0x80007F00 3\n");
}

/// A lane serves the request at once, so the block ends there with room for more.
/// With a budget of 2 it ends there anyway.
#[test]
fn both_lanes_stop_behind_a_store_that_raises_the_line() {
    const SW_T0: u32 = 0xAFA8_0000; // sw t0, 0(sp)
    let code = [
        0x2508_0001,
        SW_T0,
        ADDIU_T1,
        ADDIU_T1,
        ADDIU_T1,
        JR_RA,
        NOP,
        NOP,
    ];
    let program = Program::new("raised_line", 0x8000_1000, &code, 0..8);
    let stdout = harness(
        "fn64_resident_raised_line",
        Form::Resident,
        &[program],
        32,
        "    run_raised_line(0);",
    );
    let expected = "2 true true: 2 None\n\
                    2 true false: 2 None\n\
                    2 false true: 2 None\n\
                    2 false false: 2 None\n\
                    64 true true: 2 None\n\
                    64 true false: 2 Some(true)\n\
                    64 false true: 7 Some(true)\n\
                    64 false false: 7 None\n";
    assert_eq!(stdout, expected);
}

/// Hand-written cases missed two wrong alarms here, and a wrong Count (#1122).
#[test]
fn writes_to_count_match_wherever_they_stand_and_the_budget_ends() {
    let programs: Vec<_> = (0..240).map(counting).collect();
    let stdout = harness(
        "fn64_resident_turns_counting",
        Form::Resident,
        &programs,
        7,
        "    run_resident_cuts(Registers::Plain, &[], Reaches::Anything);",
    );
    print!("{stdout}");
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
            // Any other COP0 move.
            5 => 0x4000_0000 | rng.pick(&[0, 1, 4, 5]) << 21 | rt << 16 | rng.below(32) << 11,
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
        8 if rng.below(8) == 0 => rng.pick(&[J_NOWHERE, JAL_NOWHERE]),
        8 | 9 => rng.pick(&[2, 3]) << 26 | ((code_va >> 2) + target) & 0x03ff_ffff,
        10 => JR_RA,
        _ => 17 << 21 | 31 << 11 | 0x09, // jalr s1
    }
}

/// A loop whose first block is about as long as a dynamic block can be. Nothing
/// in it faults or stores, so that every pass gets to its end.
fn loop_near_the_limit(index: u64, rng: &mut Rng, mut code: Vec<u32>) -> Program {
    let start = 0x8000_2000;
    let end = 62 + (index / 6 % 4) as usize;
    const MULT_T1: u32 = 0x0128_0018; // mult t1, t0
    const MFLO_T1: u32 = 0x0000_4812;
    for word in &mut code[..end] {
        *word = rng.pick(&[LW_T0, LW_T0_AGAIN, ADDU_T1, ADDIU_T1, MULT_T1, MFLO_T1]);
    }
    (code[end], code[end + 1]) = (0x0800_0000 | start >> 2, ADDU_T1);
    let len = code.len();
    Program {
        status: CU1,
        ..Program::new(&format!("generated_{index}"), start, &code, 0..len - 2)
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
    if index % 6 == 5 {
        return loop_near_the_limit(index, &mut rng, code);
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
        status: CU1 | if fr { FR } else { 0 },
        ..Program::new(&format!("generated_{index}"), code_va, &code, compiled)
    }
}

#[test]
fn generated_programs_take_the_same_turns_in_both_lanes() {
    let programs: Vec<_> = (0..24).map(generated).collect();
    assert!(
        (programs.iter()).any(|program| program.status & FR != 0)
            && (programs.iter()).any(|program| program.status & FR == 0)
    );
    let stdout = harness(
        "fn64_native_turns_generated",
        Form::Fixed,
        &programs,
        32,
        "    run_generated(200);",
    );
    let counts: Vec<u32> = stdout
        .split_whitespace()
        .filter_map(|word| word.parse().ok())
        .collect();
    let [turns, native, chained] = counts[..] else {
        panic!("no turn counts in {stdout:?}");
    };
    println!("{native} of {turns} turns ran natively, {chained} under each dispatcher");
    // Both lanes must have had real work.
    assert!(native > turns / 3 && native < turns, "{native} of {turns}");
    assert!(chained > 5_000, "{chained} linked turns");
}

#[test]
fn generated_resident_turns_match_the_dynamic_lane() {
    let stdout = generated_resident("fn64_resident_turns_generated", false);
    print!("{stdout}");
}

/// The other lane gets no device here, only the log of what the native turn did.
/// Stalls are open when a turn starts, and devices cost time. So this is how the
/// field probe compares turns of a running game.
#[test]
fn generated_resident_turns_match_as_in_a_running_game() {
    let stdout = generated_resident("fn64_resident_turns_live", true);
    print!("{stdout}");
    let words: Vec<_> = stdout.split_whitespace().collect();
    let at = words.iter().position(|word| *word == "accesses").unwrap();
    assert!(words[at + 1].parse::<u32>().unwrap() > 1_000);
}

/// `program` with devices behind some of its loads and stores, and reads of Count
/// in place of others.
fn with_devices(mut program: Program) -> Program {
    for at in 1..program.code.len() {
        let word = program.code[at];
        let slot = fn64_cpu_runtime::decode(program.code[at - 1]).has_delay_slot();
        if matches!(word >> 16 & !31, 0x8FA0 | 0xAFA0) && !slot {
            program.code[at] = match at % 3 {
                0 => word ^ (29 ^ 28) << 21,
                1 => MFC0_T2_COUNT,
                _ => word,
            };
        }
    }
    program
}

fn generated_resident(name: &str, live: bool) -> String {
    let programs = (0..24).map(generated);
    let programs: Vec<_> = if live {
        programs.map(with_devices).collect()
    } else {
        programs.collect()
    };
    let main = format!("    run_resident_generated(200, {live});");
    let stdout = harness(name, Form::Resident, &programs, 32, &main);
    let count = |name: &str| -> u32 {
        let mut words = stdout.split_whitespace();
        words.find(|word| *word == name);
        words.next().unwrap().parse().unwrap()
    };
    // Both lanes must have had real work, and turns that dynamic blocks cut.
    assert!(count("native") > count("turns") / 3 && count("native") < count("turns"));
    assert!(count("longer") > 1_000);
    stdout
}

/// Of the programs in [`every_native_form_runs_natively_and_matches`].
const SNIPPET_WORDS: usize = 6;

/// The name of the instruction a word decodes to, and its COP0 register.
fn form(word: u32) -> String {
    let instr = fn64_cpu_runtime::decode(word);
    let shown = format!("{instr:?}");
    let name = shown.split([' ', '{']).next().unwrap().to_owned();
    if word >> 26 == 0x10 && word >> 25 & 1 == 0 {
        format!("{name} {}", word >> 11 & 31)
    } else {
        name
    }
}

/// Two words for every form the decoder knows, with random operands.
fn every_form(rng: &mut Rng) -> Vec<u32> {
    let reg = |rng: &mut Rng| 8 + rng.below(4);
    let mut found: std::collections::BTreeMap<String, Vec<u32>> = Default::default();
    // Main opcode, then the field that selects within it.
    for op in 0..64u32 {
        let selectors: Vec<u32> = match op {
            0 => (0..64).collect(),
            1 => (0..32).map(|rt| rt << 16).collect(),
            0x10 => [0, 1, 4, 5]
                .iter()
                .flat_map(|rs| (0..32).map(move |rd| rs << 21 | rd << 11))
                .chain((0..64).map(|funct| 0x10 << 21 | funct))
                .chain((0..4).map(|rt| 8 << 21 | rt << 16))
                .collect(),
            0x11 | 0x12 => (0..8)
                .map(|rs| rs << 21)
                .chain((0..4).map(|rt| 8 << 21 | rt << 16))
                .chain((0x10..0x18).flat_map(|fmt| (0..64).map(move |f| fmt << 21 | f)))
                .collect(),
            _ => vec![0],
        };
        for selector in selectors {
            for _ in 0..2 {
                let (rs, rt, rd) = (reg(rng), reg(rng), reg(rng));
                let operands = match op {
                    0 => rs << 21 | rt << 16 | rd << 11 | rng.below(32) << 6,
                    1 => rs << 21 | 1,
                    0x10 if selector >> 25 & 1 == 0 && selector >> 21 != 8 => rt << 16,
                    0x10 => 0,
                    0x11 | 0x12 if selector >> 21 == 8 => 1,
                    // cfc1 and ctc1, where both lanes trap on a reserved register.
                    0x11 if matches!(selector >> 21, 2 | 6) => rt << 16 | 31 << 11,
                    // Even FPRs hold a double in either FR mode.
                    0x11 | 0x12 if selector >> 25 & 1 == 0 => rt << 16 | 2 * rng.below(16) << 11,
                    0x11 | 0x12 => {
                        2 * rng.below(16) << 16 | 2 * rng.below(16) << 11 | 2 * rng.below(16) << 6
                    }
                    0x31 | 0x35 | 0x39 | 0x3d => {
                        29 << 21 | 2 * rng.below(16) << 16 | 8 * rng.below(16)
                    }
                    // Jumps back into the program, and branches over one word.
                    2 | 3 => (0x8000_2000 >> 2) & 0x03ff_ffff,
                    4..=7 | 0x14..=0x17 => rs << 21 | rt << 16 | 1,
                    8..=0x0f | 0x18 | 0x19 => rs << 21 | rt << 16 | rng.below(0x1_0000),
                    // Memory, mostly aligned.
                    _ => 29 << 21 | rt << 16 | 8 * rng.below(16) + u32::from(rng.below(6) == 0),
                };
                let word = op << 26 | selector | operands;
                let words = found.entry(form(word)).or_default();
                if words.len() < 2 && !words.contains(&word) {
                    words.push(word);
                }
            }
        }
    }
    found.into_values().flatten().collect()
}

/// Every form as an ordinary instruction and in a delay slot.
fn form_snippets() -> (Vec<[u32; SNIPPET_WORDS]>, Vec<Program>) {
    let mut rng = Rng(0x1234_5678_9abc_def1);
    let mut snippets: Vec<[u32; SNIPPET_WORDS]> = Vec::new();
    for word in every_form(&mut rng) {
        snippets.push([ADDIU_T1, word, ADDU_T1, ADDIU_T1, JR_RA, NOP]);
        let transfer = rng.pick(&[JR_RA, 0x1509_0002, 0x5509_0002, 0x5000_0002]);
        snippets.push([transfer, word, ADDIU_T1, ADDU_T1, JR_RA, NOP]);
    }
    let programs = snippets
        .chunks(60)
        .enumerate()
        .map(|(index, snippets)| {
            let code = snippets.concat();
            Program::new(&format!("forms_{index}"), 0x8000_2000, &code, 0..code.len())
        })
        .collect();
    (snippets, programs)
}

type Forms = std::collections::BTreeSet<String>;

/// The forms that a fixed turn allows, straight and in a delay slot, and those
/// of them that did not run natively. The flag is for a delay slot.
fn native_forms(
    snippets: &[[u32; SNIPPET_WORDS]],
    programs: &[Program],
    seen: &[Vec<bool>],
) -> ([Forms; 2], std::collections::BTreeSet<(String, bool)>) {
    let (mut straight, mut delayed) = (
        std::collections::BTreeSet::new(),
        std::collections::BTreeSet::new(),
    );
    let mut missing = std::collections::BTreeSet::new();
    for (index, snippet) in snippets.iter().enumerate() {
        let (program, at) = (index / 60, index % 60 * SNIPPET_WORDS);
        let block = TurnBlock {
            start_va: programs[program].code_va,
            words: &programs[program].code,
            next_word: None,
            code_follows: false,
        };
        let turn = usize::from(block.layout().turns()[at]);
        if turn < 2 {
            continue;
        }
        let forms = if index % 2 == 0 {
            &mut straight
        } else {
            &mut delayed
        };
        forms.insert(form(snippet[1]));
        if !seen[program][at + 1] {
            missing.insert((form(snippet[1]), index % 2 == 1));
        }
    }
    ([straight, delayed], missing)
}

/// Which words of each program ran natively.
fn words_seen(stdout: &str) -> Vec<Vec<bool>> {
    stdout
        .lines()
        .filter_map(|line| line.strip_prefix("seen "))
        .map(|line| {
            line.split(' ')
                .nth(1)
                .unwrap()
                .bytes()
                .map(|b| b == b'1')
                .collect()
        })
        .collect()
}

#[test]
fn every_resident_form_matches_the_dynamic_lane() {
    let (snippets, programs) = form_snippets();
    let stdout = harness(
        "fn64_resident_forms",
        Form::Resident,
        &programs,
        128,
        "    run_resident_forms(16);",
    );
    let seen = words_seen(&stdout);
    assert_eq!(seen.len(), programs.len());
    println!("{}", stdout.lines().last().unwrap());
    let (_, missing) = native_forms(&snippets, &programs, &seen);
    assert!(missing.is_empty(), "never compared: {missing:?}");
}

/// Every form that may run natively does, both as an ordinary instruction and,
/// where that is allowed, in a delay slot, and it matches the dynamic lane.
#[test]
fn every_native_form_runs_natively_and_matches() {
    let (snippets, programs) = form_snippets();
    let stdout = harness(
        "fn64_native_forms",
        Form::Fixed,
        &programs,
        128,
        "    run_forms(16);",
    );
    let seen = words_seen(&stdout);
    assert_eq!(seen.len(), programs.len());
    let ([straight, delayed], missing) = native_forms(&snippets, &programs, &seen);
    println!(
        "native forms: {} straight, {} in a delay slot",
        straight.len(),
        delayed.len()
    );
    println!("straight: {straight:?}\ndelayed: {delayed:?}");
    assert!(missing.is_empty(), "allowed, but never ran: {missing:?}");
}

#[test]
fn c_turn_scenarios() {
    let (programs, cases) = scenarios();
    harness(
        "fn64_c_turns",
        Form::FixedC,
        &programs,
        128,
        &format!("run_cases({cases});"),
    );
}

#[test]
fn c_turn_generated() {
    let programs: Vec<_> = (0..24).map(generated).collect();
    let output = harness(
        "fn64_c_generated",
        Form::FixedC,
        &programs,
        32,
        "run_generated(200);",
    );
    println!("{output}");
    let counts: Vec<u32> = output
        .split_whitespace()
        .filter_map(|w| w.parse().ok())
        .collect();
    let [total, native, chained] = counts[..] else {
        panic!("{output}")
    };
    assert!(native > total / 3 && native < total && chained > 5000);
}

#[test]
fn c_turn_every_native_form() {
    let (snippets, programs) = form_snippets();
    let stdout = harness(
        "fn64_c_forms",
        Form::FixedC,
        &programs,
        128,
        "run_forms(16);",
    );
    let seen = words_seen(&stdout);
    assert_eq!(seen.len(), programs.len());
    let ([straight, delayed], missing) = native_forms(&snippets, &programs, &seen);
    println!(
        "C forms: {} straight, {} in a delay slot",
        straight.len(),
        delayed.len()
    );
    assert!(missing.is_empty(), "allowed, but never ran: {missing:?}");
}

#[test]
#[ignore = "cold compiler and execution benchmark, run alone in release with CARGO_PROFILE_RELEASE_LTO=off"]
fn c_turn_benchmark() {
    use std::time::Instant;
    let mut words = Vec::new();
    for n in 0..256 {
        words.extend([
            LW_T0,
            ADDU_T1,
            0x2529_0000 | n,
            0xafa9_0004,
            LW_T0_AGAIN,
            0x0109_0018,
            0x0000_5012,
            0x314b_00ff,
            0x0168_6025,
            0x000c_6840,
            0x01ab_7026,
            0x01cc_782b,
            0x25ef_0001,
            0x35e8_0000 | n,
            0x1500_0001,
            ADDIU_T1,
        ]);
    }
    let p = Program::new("bench", 0x8000_1000, &words, 0..words.len());
    let mut c_source = String::new();
    let c = p.fixed_shards(128, Some(&mut c_source));
    let rust = p.fixed_shards(128, None);
    assert_eq!(c.len(), rust.len());
    let mut rs_source = String::from("#![allow(unused)]\nuse fn64_cpu_runtime::*;\n");
    let mut driver = String::from("use fn64_cpu_runtime::*;\n");
    let mut pairs = String::new();
    for (index, ((range, rs), (c_range, wrapper))) in rust.iter().zip(&c).enumerate() {
        assert_eq!(range, c_range);
        rs_source.push_str(rs);
        driver.push_str(wrapper);
        write!(pairs, "(rust_shards::bench_{index}, bench_{index}),").unwrap();
    }
    writeln!(
        driver,
        "const PAIRS: &[(Runner, Runner)] = &[{pairs}];\nconst WORDS: &[u32] = &{words:?};"
    )
    .unwrap();
    driver.push_str(include_str!("support/c_turn_bench.rs"));
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    let rustc = || {
        let mut cmd = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()));
        current_dev_interpreter_link_spec().apply_to_rustc(&mut cmd);
        cmd.current_dir(&dir).args([
            "--edition=2021",
            "-Copt-level=2",
            "-Ccodegen-units=1",
            "-Clto=off",
            "-Cembed-bitcode=no",
            "-Awarnings",
        ]);
        cmd
    };
    std::fs::write(dir.join("rust_shards.rs"), rs_source).unwrap();
    std::fs::write(dir.join("c_shards.c"), c_source).unwrap();
    std::fs::write(dir.join("c_bench.rs"), driver).unwrap();
    let mut clang = Command::new("clang");
    clang
        .current_dir(&dir)
        .args(fn64_cpu_runtime_codegen::turns::c::C_FLAGS)
        .args(["c_shards.c", "-o", "c_shards.o"]);
    let mut rs = rustc();
    rs.args(["--crate-type=rlib", "rust_shards.rs"]);
    for (compiler, cmd) in [("clang", &mut clang), ("rustc", &mut rs)] {
        let started = Instant::now();
        assert!(cmd.status().unwrap().success());
        println!(
            "{compiler} {} words {} shards {:?}",
            words.len(),
            c.len(),
            started.elapsed()
        );
    }
    assert!(rustc()
        .args([
            "--extern",
            "rust_shards=librust_shards.rlib",
            "-Clink-arg=c_shards.o",
            "c_bench.rs"
        ])
        .status()
        .unwrap()
        .success());
    assert!(Command::new(dir.join("c_bench"))
        .status()
        .unwrap()
        .success());
}

#[test]
fn c_turn_raw_exits_match_rust_shards() {
    raw_exits(false);
    raw_exits(true);
}

#[test]
fn c_turn_pre_store_watch_flushes_overlapping_store_before_commit() {
    let words = [
        LW_T0,       // lw t0, 0(sp)
        ADDU_T1,     // addu t1, t0, t0
        0xafa9_0004, // sw t1, 4(sp)
        JR_RA,
        NOP,
    ];
    let p = Program::new("pre_store_c", 0x8000_1000, &words, 0..words.len());
    let mut c_source = String::new();
    let shards = p.fixed_shards(128, Some(&mut c_source));
    let mut driver = String::from("use fn64_cpu_runtime::*;\n");
    for (_, wrapper) in &shards {
        driver.push_str(wrapper);
    }
    writeln!(driver, "const WORDS: &[u32] = &{words:?};").unwrap();
    driver.push_str(
        r#"
fn main() {
    const BANK: BankId = BankId::new(1);
    const DATA_VA: u32 = 0x8000_6000;
    let direct = |va: u32| va as i32 as u64;
    let mut bytes = vec![0u8; 0x8000];
    let mut mem = Rdram::new(&mut bytes);
    let mut ctx = RecompContext::new();
    ctx.set_r(29, direct(DATA_VA));
    ctx.set_r(31, direct(0x8000_2000));
    mem.store_w(direct(DATA_VA), 0x1234_5678);
    for (i, w) in WORDS.iter().enumerate() {
        mem.store_w(direct(0x8000_1000 + i as u32 * 4), *w);
    }
    let budget = InstructionBudget::new(64).unwrap();
    let entry = ExecutionKey::new(BANK, GuestPc::new(0x8000_1000));

    // Warm d-cache on 0x6000..0x6010 so access_kseg0 takes the C fast-store path.
    let run = pre_store_c_0(entry, budget, &mut ctx, &mut mem);
    assert_eq!(run.instructions, 5);
    assert_eq!(mem.load_w(direct(0x8000_6004)) as u32, 0x2468_ACF0);

    // 1. Disjoint armed pre-store watch must NOT fire on C fast store to 0x6004.
    fn panic_hook(_s: &mut [u8], _p: u32, _l: u32) {
        panic!("disjoint pre-store hook must not fire");
    }
    set_pre_store_watch(&[(0x0010_0000, 0x0014_B000)], Some(panic_hook));
    mem.store_w(direct(DATA_VA), 0x0000_0010);
    let run = pre_store_c_0(entry, budget, &mut ctx, &mut mem);
    assert_eq!(run.instructions, 5);
    assert_eq!(mem.load_w(direct(0x8000_6004)) as u32, 0x0000_0020);

    // 1b. Bracketing watched ranges (below and above 0x6000..0x7000) must also
    // stay on the C fast-store path without firing the hook on the gap page.
    set_pre_store_watch(&[(0x0000_2000, 0x0000_3000), (0x0000_7000, 0x0000_8000)], Some(panic_hook));
    mem.store_w(direct(DATA_VA), 0x0000_0030);
    let run = pre_store_c_0(entry, budget, &mut ctx, &mut mem);
    assert_eq!(run.instructions, 5);
    assert_eq!(mem.load_w(direct(0x8000_6004)) as u32, 0x0000_0060);

    // 2. Overlapping armed pre-store watch must exit COLD from C, flush RDP
    // bytes BEFORE the SW commits, and land the CPU store on top.
    static HITS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    fn flush_hook(storage: &mut [u8], physical: u32, len: u32) {
        HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(physical, 0x6004);
        assert_eq!(len, 4);
        for off in (0x6000..0x6010).step_by(4) {
            storage[off..off + 4].copy_from_slice(&0xDEAD_BEEFu32.to_ne_bytes());
        }
        set_pre_store_watch(&[], None);
    }
    mem.store_w(direct(DATA_VA), 0x0000_0100);
    set_pre_store_watch(&[(0x6000, 0x6010)], Some(flush_hook));
    let run = pre_store_c_0(entry, budget, &mut ctx, &mut mem);
    assert_eq!(run.instructions, 5);
    assert_eq!(HITS.load(std::sync::atomic::Ordering::Relaxed), 1);
    assert_eq!(mem.load_w(direct(0x8000_6004)) as u32, 0x0000_0200);
    assert_eq!(mem.load_w(direct(0x8000_6008)) as u32, 0xDEAD_BEEF);
    set_pre_store_watch(&[], None);
}
"#,
    );
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    let stem = "fn64_c_pre_store_watch";
    let c_path = dir.join(format!("{stem}.c"));
    let obj_path = dir.join(format!("{stem}.o"));
    let rs_path = dir.join(format!("{stem}.rs"));
    let bin_path = dir.join(stem);
    std::fs::write(&c_path, c_source).unwrap();
    std::fs::write(&rs_path, driver).unwrap();
    assert!(Command::new("clang")
        .current_dir(&dir)
        .args(fn64_cpu_runtime_codegen::turns::c::C_FLAGS)
        .args([c_path.to_str().unwrap(), "-o", obj_path.to_str().unwrap()])
        .status()
        .unwrap()
        .success());
    let mut rustc = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()));
    current_dev_interpreter_link_spec().apply_to_rustc(&mut rustc);
    assert!(rustc
        .current_dir(&dir)
        .args([
            "--edition=2021",
            "-Copt-level=2",
            "-Ccodegen-units=1",
            "-Clto=off",
            "-Cembed-bitcode=no",
            "-Awarnings",
            &format!("-Clink-arg={}", obj_path.to_str().unwrap()),
            rs_path.to_str().unwrap(),
            "-o",
            bin_path.to_str().unwrap(),
        ])
        .status()
        .unwrap()
        .success());
    assert!(Command::new(&bin_path).status().unwrap().success());
}

fn raw_exits(resident: bool) {
    let words = [
        0x4008_0800, // mfc0 t0, Random
        ADDIU_T1,
        0x400a_4800, // mfc0 t2, Count
        0xafa9_0004,
        LW_T0_AGAIN,
        0x1109_0002,
        0x8fa8_0001, // delay-slot address error
        0xbc00_4000, // CACHE at an unmapped address
        0xbe00_0000, // CACHE at the entry
        0x5100_0001,
        ADDIU_T1, // likely
        0x03e0_f809,
        ADDIU_T1, // jalr ra, ra
        0x8fa9_0001,
        JR_RA,
        NOP,
        B_SELF,
        NOP,
        // CACHE invalidates its own line at words 24 and 32. Fetching
        // one word too few would refill that line after invalidation.
        NOP,
        NOP,
        NOP,
        NOP,
        NOP,
        NOP,
        0xbe00_0060,
        NOP,
        NOP,
        NOP,
        NOP,
        NOP,
        NOP,
        0x1000_0001,
        0xbe00_0080,
    ];
    let mut program = Program::new("raw_rust", 0x8000_1000, &words, 0..words.len());
    let mut main = if resident {
        program.resident_shards(128, None)
    } else {
        program.fixed_shards(128, None)
    }
    .pop()
    .unwrap()
    .1;
    program.name = "raw_c".to_owned();
    main.push_str(r#"
    let p = &PROGRAMS[0];
    if !RESIDENT { for index in [5, 7, 13] {
        let script = form_script(p, 0, index, 0);
        let (outcome, native) = compare(p, &mut Lanes::cold(), &script, "fault", None).unwrap();
        assert!(native > 0 && outcome.turns[0].exit.starts_with("fault "), "index {index}");
    }
    }
    for offset in (0..p.code.len() as u32 * 4).step_by(4).chain([1, 256]) {
        for budget in [1, 2, 3, 7, 8, 64] {
            for mode in 0..6 {
                let pc = p.code_va + offset;
                let bank = if mode == 1 { BankId::new(2) } else { BANK };
                let mut script = form_script(p, 0, 0, 0);
                if mode == 2 { script.patches.push((pc & !3, 0xdeadbeef)); }
                let run = |runner: Runner| {
                    let mut ctx = context(p, &script);
                    ctx.cop0_count = u32::MAX - 1;
                    match mode {
                        3 => ctx.set_r(31, direct(p.code_va + 1)),
                        4 => ctx.set_r(31, 0x1_8765_4321),
                        5 => ctx.cop0_status = 0x10,
                        _ => {}
                    }
                    let mut bytes = memory(p, &script);
                    cpi::reset_caches();
                    take_mmio_stall_cycles();
                    fn64_cpu_runtime::discard_executable_write_boundary();
                    let result = runner(ExecutionKey::new(bank, GuestPc::new(pc)),
                        InstructionBudget::new(budget).unwrap(), &mut ctx, &mut Rdram::new(&mut bytes));
                    (result, ctx.evidence_snapshot_v1(), take_mmio_stall_cycles(), cpi::icache_tags().to_vec(), bytes)
                };
                let rust = run(raw_rust_0);
                let c = run(raw_c_0);
                assert_eq!(rust.0, c.0, "pc={pc:#x} budget={budget} mode={mode}");
                assert_eq!(rust.1, c.1);
                assert_eq!(rust.2, c.2);
                assert_eq!(rust.3, c.3);
                assert!(rust.4 == c.4);
                if mode == 0 && matches!((offset / 4, budget), (18, 7) | (25, 8)) {
                    let slot = offset / 4 == 25;
                    if slot && !RESIDENT {
                        assert!(matches!(c.0.exit, BlockExit::Fault(CpuFault {
                            kind: CpuFaultKind::MissingAotEntry, ..
                        })));
                        assert_eq!(c.0.instructions, 0);
                    } else {
                        let fetched = if slot { 8 } else { 7 };
                        assert_eq!(c.0.instructions, fetched);
                        let line = (pc + 4 * (fetched - 1)) as usize / 32 % c.3.len();
                        assert_eq!(c.3[line], 1, "CACHE must leave its own tag invalid");
                        assert_eq!(c.2, 2 * cpi::ICACHE_MISS_CYCLES);
                    }
                }
            }
        }
    }

    // The observed store at word 3 calls Rust through a live C frame.
    struct ObserverPanic;
    let panic = std::panic::catch_unwind(|| {
        let script = form_script(p, 0, 3, 0);
        let mut ctx = context(p, &script);
        let mut bytes = memory(p, &script);
        fn64_cpu_runtime::set_write_observer(Some(|_| std::panic::panic_any(ObserverPanic)));
        raw_c_0(ExecutionKey::new(BANK, GuestPc::new(p.code_va + 12)),
            InstructionBudget::new(1).unwrap(), &mut ctx, &mut Rdram::new(&mut bytes))
    });
    fn64_cpu_runtime::set_write_observer(None);
    assert!(panic.unwrap_err().is::<ObserverPanic>());
    "#);
    writeln!(main, "const RESIDENT: bool = {resident};").unwrap();
    harness(
        "fn64_c_raw",
        if resident {
            Form::ResidentC
        } else {
            Form::FixedC
        },
        &[program],
        128,
        &main,
    );
}

#[test]
fn c_turn_local_jumps_match_rust_dispatch() {
    let mut programs: Vec<_> = [
        vec![ADDIU_T1, ADDIU_T1, 0x1000_fffd, 0x4008_0800],
        vec![ADDIU_T1, 0x1000_0002, NOP, NOP, 0x8fa8_0001, JR_RA, NOP],
        vec![ADDIU_T1, 0x1000_fffe, 0xae12_0000],
        vec![0x1000_0002, NOP, NOP, ADDIU_T1, 0x1000_fffb, NOP],
        vec![0xafa9_0004, LW_T0_AGAIN, ADDIU_T1, 0x1000_fffc, NOP],
        vec![
            0xa7a9_0002,
            0x87a8_0002,
            0xa3a8_0001,
            0x93a9_0001,
            0x1000_fffb,
            ADDIU_T1,
        ],
        vec![
            ADDIU_T1,
            0x1000_0001,
            NOP,
            ADDIU_T1,
            0x400a_4800,
            JR_RA,
            NOP,
        ],
        vec![
            ADDIU_T1,
            0x1000_0001,
            NOP,
            ADDIU_T1,
            0x8fa8_0001,
            JR_RA,
            NOP,
        ],
        vec![0xffa9_0000, 0xdfa8_0000, 0x1000_fffd, ADDIU_T1],
        vec![0xafa9_0004, ADDIU_T1, 0x1000_fffd, 0xa7a9_0002],
        vec![ADDIU_T1, 0x1000_fffe, 0xa3a9_0001],
    ]
    .into_iter()
    .enumerate()
    .map(|(i, words)| {
        Program::new(
            &format!("reference_{i}"),
            0x8000_1000,
            &words,
            0..words.len(),
        )
    })
    .collect();
    for (name, rust, c) in [
        ("fixed", Form::Fixed, Form::FixedC),
        ("resident", Form::Resident, Form::ResidentC),
    ] {
        let (mut main, mut table) = (String::new(), String::new());
        for (i, p) in programs.iter_mut().enumerate() {
            p.name = format!("reference_{i}");
            p.emit(rust, 128, &mut main, &mut table, &mut String::new());
            p.name = format!("candidate_{i}");
        }
        writeln!(main, "static REFERENCE:&[Program]=&[{table}];").unwrap();
        main.push_str(r#"
        thread_local! {
            static LOG: std::cell::RefCell<Vec<(GuestWriteEvent, u64)>> = Default::default();
        }
        fn remember(event: GuestWriteEvent) {
            if event.range().0 >= DATA_VA - 0x8000_0000 {
                LOG.with(|log| log.borrow_mut().push((event,fn64_cpu_runtime::mmio_elapsed_cycles())));
            }
        }
        for (index,(reference,candidate)) in REFERENCE.iter().zip(PROGRAMS).enumerate(){
            for budget in [1,2,3,4,5,7,8,15,16,31,64,257] {
                let mut script=form_script(candidate,index,0,0);
                script.instructions=budget;
                for dispatcher in [Dispatcher::Plain,Dispatcher::NativeImages,Dispatcher::NativeImagesAfterRequest] {
                    let run=|p:&'static Program|Chained::new(p).run(p,&script,dispatcher);
                    let observed = index >= 8;
                    if observed { fn64_cpu_runtime::set_write_observer(Some(remember)); }
                    let (a, a_receipt)=fn64_cpu_runtime::measure_cpu_run(|| run(reference));
                    let writes=LOG.take();
                    RUNNER_CALLS.set(0);
                    let (b, b_receipt)=fn64_cpu_runtime::measure_cpu_run(|| run(candidate));
                    assert_eq!(a_receipt.counts(), b_receipt.counts(), "run evidence case {index}, budget {budget}");
                    if observed {
                        fn64_cpu_runtime::set_write_observer(None);
                        assert_eq!(writes, LOG.take(), "write times at {index}, budget {budget}");
                    }
                    assert!(a==b,"case {index}, budget {budget}, {dispatcher:?}");
                    if index==3 && budget==257 {
                        assert!(b.1>50);
                        #[cfg(not(feature = "diagnostic-targeted-checkpoint"))]
                        if dispatcher != Dispatcher::NativeImagesAfterRequest {
                            let calls=RUNNER_CALLS.get();
                            assert!(calls < 8, "expected local chaining, saw {calls} runner calls");
                        }
                        RUNNER_CALLS.set(0);
                        let single=Chained::with_history(candidate,true).run(candidate,&script,dispatcher);
                        assert_eq!(single,b);
                        assert_eq!(RUNNER_CALLS.get(),b.1);
                    }
                }
            }
        }
        "#);
        harness(&format!("fn64_c_local_{name}"), c, &programs, 128, &main);
    }
}

#[test]
fn c_turn_bank_chain_matches_single_shard_turns() {
    // Multi-shard C programs (split with `target_words = 4`) exercising cross-shard
    // loops, calls (`jal`/`jr`), FP loads/stores/arithmetic, HI/LO ops, `mfc0 Status`,
    // D-cache misses, clean->dirty stores, and write-observed stores through both
    // `run_bank_binary` and `run_bank_indexed` against unchained `Shard::run`.
    const BASE: u32 = 0x8000_1000;
    const JAL_WORD8: u32 = 0x0c00_0000 | (((BASE + 32) >> 2) & 0x03ff_ffff);
    const LWC1_F2_SP: u32 = 0xc7a2_0000; // lwc1 f2, 0(sp)
    const SWC1_F4_SP4: u32 = 0xe7a4_0004; // swc1 f4, 4(sp)
    const ADD_S_F4_F2_F2: u32 = 0x4602_1100; // add.s f4, f2, f2
    const MULT_T1_T1: u32 = 0x0129_0018; // mult t1, t1
    const MFLO_T0: u32 = 0x0000_4012; // mflo t0
    const MFC0_T2_STATUS: u32 = 0x400a_6000; // mfc0 t2, Status
    const J_WORD0: u32 = 0x0800_0000 | ((BASE >> 2) & 0x03ff_ffff);
    let programs: Vec<_> = [
        // 0: cross-shard loop with branches, stores, and loads
        vec![
            ADDIU_T1,
            0xafa9_0004,
            LW_T0_AGAIN,
            ADDIU_T1,
            0x1000_0001,
            NOP,
            ADDIU_T1,
            0x1000_fff8,
            NOP,
        ],
        // 1: cross-shard jal -> callee (mfc0 Status + HI/LO) -> jr ra -> loop
        vec![
            0x03e0_8025, // or s0, ra, zero
            ADDIU_T1,
            JAL_WORD8,
            ADDIU_T1,
            0xafa8_0004,
            0x0200_f825, // or ra, s0, zero
            J_WORD0,
            ADDIU_T1,
            MFC0_T2_STATUS,
            MULT_T1_T1,
            MFLO_T0,
            JR_RA,
            ADDIU_T1,
        ],
        // 2: cross-shard FP load/add.s/store + loop (exercises inline_checked_op + D-cache tags)
        vec![
            LWC1_F2_SP,
            ADD_S_F4_F2_F2,
            SWC1_F4_SP4,
            ADDIU_T1,
            0x1000_0001,
            NOP,
            0x8fa8_0004,
            0x1000_fff8,
            ADDIU_T1,
        ],
        // 3: cross-shard byte/halfword/doubleword stores + write observer
        vec![
            0xffa9_0000,
            0xdfa8_0000,
            0x1000_0001,
            NOP,
            0xa7a9_0002,
            0x87a8_0002,
            0xa3a8_0001,
            0x93a9_0001,
            0x1000_fff7,
            ADDIU_T1,
        ],
    ]
    .into_iter()
    .enumerate()
    .map(|(i, words)| {
        let mut p = Program::new(&format!("chain_{i}"), BASE, &words, 0..words.len());
        p.status = CU1;
        p
    })
    .collect();

    for (name, form) in [("fixed", Form::FixedC), ("resident", Form::ResidentC)] {
        let (mut extra_rust, mut single_table, mut bin_table, mut idx_table, mut c) = (
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
        );
        for (pidx, p) in programs.iter().enumerate() {
            let shards = match form {
                Form::FixedC => p.fixed_shards(4, Some(&mut c)),
                Form::ResidentC => p.resident_shards(4, Some(&mut c)),
                _ => unreachable!(),
            };
            assert!(
                shards.len() >= 2,
                "program {} must span multiple C shards to test cross-shard chaining",
                p.name
            );
            let bank_start = p.va(p.compiled.start + shards[0].0.start);
            let bank_end = p.va(p.compiled.start + shards.last().unwrap().0.end);
            let word_count = ((bank_end - bank_start) / 4) as usize;
            let mut bin_rows = String::new();
            let mut idx_rows = vec![0u16; word_count];
            let mut single_entries = String::new();
            for (sidx, (words, wrapper)) in shards.iter().enumerate() {
                let sname = format!("{}_{sidx}", p.name);
                let old_sig = format!(
                    "pub fn {sname}(entry: ExecutionKey, budget: InstructionBudget, ctx: &mut RecompContext, mem: &mut Rdram) -> BlockRun {{"
                );
                let new_sig = format!(
                    "pub fn {sname}_shard() -> &'static fn64_cpu_runtime::c_turn::Shard<'static> {{"
                );
                let old_tail = format!("{sname}.run(entry, budget, ctx, mem)");
                let new_tail = format!("&{sname}");
                let transformed = wrapper
                    .replacen(&old_sig, &new_sig, 1)
                    .replacen(&old_tail, &new_tail, 1);
                assert_ne!(transformed, *wrapper, "expected wrapper rewrite for {sname}");
                extra_rust.push_str(&transformed);
                writeln!(
                    extra_rust,
                    "fn {sname}_single(entry: ExecutionKey, budget: InstructionBudget, ctx: &mut RecompContext, mem: &mut Rdram) -> BlockRun {{ {sname}_shard().run(entry, budget, ctx, mem) }}"
                )
                .unwrap();
                let start = p.va(p.compiled.start + words.start);
                let end = p.va(p.compiled.start + words.end);
                write!(bin_rows, "({start:#X}, {end:#X}, {sname}_shard()), ").unwrap();
                for w in words.start..words.end {
                    idx_rows[w - shards[0].0.start] = (sidx + 1) as u16;
                }
                write!(
                    single_entries,
                    "Shard {{ start: {start:#X}, end: {end:#X}, run: {sname}_single }}, "
                )
                .unwrap();
            }
            writeln!(
                extra_rust,
                r#"
fn chain_table_{pidx}() -> &'static [(u32, u32, &'static fn64_cpu_runtime::c_turn::Shard<'static>)] {{
    static TABLE: std::sync::LazyLock<Vec<(u32, u32, &'static fn64_cpu_runtime::c_turn::Shard<'static>)>> =
        std::sync::LazyLock::new(|| vec![{bin_rows}]);
    &TABLE
}}
fn chain_bin_{pidx}(entry: ExecutionKey, budget: InstructionBudget, ctx: &mut RecompContext, mem: &mut Rdram) -> BlockRun {{
    fn64_cpu_runtime::c_turn::run_bank_binary(chain_table_{pidx}(), {bank_start:#X}, {bank_end:#X}, entry, budget, ctx, mem)
}}
fn chain_idx_{pidx}(entry: ExecutionKey, budget: InstructionBudget, ctx: &mut RecompContext, mem: &mut Rdram) -> BlockRun {{
    static INDEX: &[u16] = &{idx_rows:?};
    fn64_cpu_runtime::c_turn::run_bank_indexed(chain_table_{pidx}(), INDEX, {bank_start:#X}, {bank_start:#X}, {bank_end:#X}, entry, budget, ctx, mem)
}}
"#
            )
            .unwrap();
            let proven = p.code_follows.then(|| p.va(p.compiled.end));
            writeln!(
                single_table,
                "    Program {{ name: {:?}, bank: BANK, code_va: {:#X}, code: &{:?}, proven_va: {proven:?}, status: {:#X}, shards: &[{single_entries}] }},",
                p.name, p.code_va, p.code, p.status
            )
            .unwrap();
            writeln!(
                bin_table,
                "    Program {{ name: {:?}, bank: BANK, code_va: {:#X}, code: &{:?}, proven_va: {proven:?}, status: {:#X}, shards: &[Shard {{ start: {bank_start:#X}, end: {bank_end:#X}, run: chain_bin_{pidx} }}] }},",
                p.name, p.code_va, p.code, p.status
            )
            .unwrap();
            writeln!(
                idx_table,
                "    Program {{ name: {:?}, bank: BANK, code_va: {:#X}, code: &{:?}, proven_va: {proven:?}, status: {:#X}, shards: &[Shard {{ start: {bank_start:#X}, end: {bank_end:#X}, run: chain_idx_{pidx} }}] }},",
                p.name, p.code_va, p.code, p.status
            )
            .unwrap();
        }

        let main = format!(
            r#"
        {extra_rust}
        static SINGLE_PROGS: &[Program] = &[{single_table}];
        static BIN_PROGS: &[Program] = &[{bin_table}];
        static IDX_PROGS: &[Program] = &[{idx_table}];
        thread_local! {{
            static LOG: std::cell::RefCell<Vec<(GuestWriteEvent, u64)>> = Default::default();
        }}
        fn remember(event: GuestWriteEvent) {{
            if event.range().0 >= DATA_VA - 0x8000_0000 {{
                LOG.with(|log| log.borrow_mut().push((event, fn64_cpu_runtime::mmio_elapsed_cycles())));
            }}
        }}
        for index in 0..SINGLE_PROGS.len() {{
            let single = &SINGLE_PROGS[index];
            let bin = &BIN_PROGS[index];
            let idx = &IDX_PROGS[index];
            for budget in [1, 2, 3, 4, 5, 7, 8, 15, 16, 31, 64, 257] {{
                let mut script = form_script(single, index, 0, 0);
                script.instructions = budget;
                for dispatcher in [Dispatcher::Plain, Dispatcher::NativeImages, Dispatcher::NativeImagesAfterRequest] {{
                    let observed = index == 3;
                    if observed {{ fn64_cpu_runtime::set_write_observer(Some(remember)); }}
                    let ref_out = Chained::with_history(single, true).run(single, &script, dispatcher);
                    let ref_writes = LOG.take();

                    RUNNER_CALLS.set(0);
                    let bin_out = Chained::new(bin).run(bin, &script, dispatcher);
                    let bin_calls = RUNNER_CALLS.get();
                    let bin_writes = LOG.take();

                    RUNNER_CALLS.set(0);
                    let idx_out = Chained::new(idx).run(idx, &script, dispatcher);
                    let idx_calls = RUNNER_CALLS.get();
                    let idx_writes = LOG.take();

                    if observed {{ fn64_cpu_runtime::set_write_observer(None); }}
                    assert_eq!(ref_out, bin_out, "run_bank_binary mismatch case {{index}} budget {{budget}} {{dispatcher:?}}");
                    assert_eq!(ref_out, idx_out, "run_bank_indexed mismatch case {{index}} budget {{budget}} {{dispatcher:?}}");
                    if observed {{
                        assert_eq!(ref_writes, bin_writes, "binary writes mismatch case {{index}} budget {{budget}}");
                        assert_eq!(ref_writes, idx_writes, "indexed writes mismatch case {{index}} budget {{budget}}");
                    }}
                    #[cfg(not(feature = "diagnostic-targeted-checkpoint"))]
                    if index == 0 && budget == 257 && dispatcher != Dispatcher::NativeImagesAfterRequest {{
                        assert!(bin_out.1 > 20, "expected multi-block loop, saw {{}}", bin_out.1);
                        assert!(bin_calls < bin_out.1 / 4, "expected cross-shard binary chaining: calls={{bin_calls}} blocks={{}}", bin_out.1);
                        assert!(idx_calls < idx_out.1 / 4, "expected cross-shard indexed chaining: calls={{idx_calls}} blocks={{}}", idx_out.1);
                    }}
                }}
            }}
        }}
        "#
        );

        let source = format!(
            "{HARNESS}\nstatic PROGRAMS: &[Program] = &[];\n\nfn main() {{\n{main}\n}}\n"
        );
        let out_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        let stem = format!("fn64_c_bank_chain_{name}");
        let source_path = out_dir.join(format!("{stem}.rs"));
        let binary_path = out_dir.join(&stem);
        let c_path = source_path.with_extension("c");
        let o_path = source_path.with_extension("o");
        std::fs::write(&source_path, source).expect("write the bank chain harness");
        std::fs::write(&c_path, c).expect("write the bank chain C shards");
        assert!(Command::new("clang")
            .args(fn64_cpu_runtime_codegen::turns::c::C_FLAGS)
            .arg(&c_path)
            .arg("-o")
            .arg(&o_path)
            .status()
            .unwrap()
            .success());
        let mut compile = Command::new(std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into()));
        compile
            .args(["--edition=2021", "-Cdebuginfo=0", "-Awarnings"])
            .arg(&source_path)
            .arg("-C")
            .arg(format!("link-arg={}", o_path.display()));
        #[cfg(feature = "diagnostic-targeted-checkpoint")]
        compile.args(["--cfg", r#"feature="diagnostic-targeted-checkpoint""#]);
        current_dev_interpreter_link_spec().apply_to_rustc(&mut compile);
        compile.arg("-o").arg(&binary_path);
        let compiled = compile.output().expect("run rustc on bank chain harness");
        assert!(
            compiled.status.success(),
            "compiling {stem} failed:\n{}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        let ran = Command::new(&binary_path)
            .output()
            .expect("run bank chain harness");
        assert!(
            ran.status.success(),
            "running {stem} failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&ran.stdout),
            String::from_utf8_lossy(&ran.stderr)
        );
    }
}

mod shared_turn_plan_differential {
    use super::*;
    use fn64_cpu_runtime::cpi::{self, TransferPolicy};
    use fn64_cpu_runtime::primary_cache;
    use fn64_cpu_runtime::span;
    use fn64_cpu_runtime::turn_plan::{
        native_form, CheckedTurnExit, NativeForm, PlannedTurn, TurnBlock as RuntimeTurnBlock,
        TurnCacheModel, TurnClockModel, TurnDelayContext, TurnExecutionModel, TurnModelError,
        TurnModelSupport, PAGE_BYTES,
    };
    use fn64_cpu_runtime::{
        BlockExit, CpuException, CpuFault, CpuFaultKind, DynamicMappedUnitCatalogV1, ExecutionKey,
        GuestPc, Instruction, InstructionBudget, Rdram, RecompContext,
        MAX_DYNAMIC_BLOCK_INSTRUCTIONS,
    };

    const SYNC: u32 = 0x0000_000f;
    const SYSCALL: u32 = 0x0000_000c;
    const MFC0_COUNT: u32 = 0x4008_4800;
    const MTC0_COMPARE: u32 = 0x4080_5800;
    const CACHE_INV_I: u32 = 0xbe00_0000; // cache 0, 0(s0)
    const ADD_S: u32 = 0x4602_0800; // add.s f0, f1, f2
    const BEQ_SKIP1: u32 = 0x1000_0002; // beq zero, zero, +2
    const BNE_ZERO: u32 = 0x1400_0002; // bne zero, zero, +2 (never taken)
    const BEQL_TAKEN: u32 = 0x5000_0002; // beql zero, zero, +2 (taken)
    const BNEL_ANNUL: u32 = 0x5400_0002; // bnel zero, zero, +2 (untaken, annuls delay)
    const BC1F: u32 = 0x4500_0002;
    const BC1TL: u32 = 0x4503_0002;
    const BC1FL: u32 = 0x4502_0002;
    const JAL_LOCAL: u32 = 0x0c00_0800; // jal 0x80002000
    const JALR_RA: u32 = 0x03e0_f809; // jalr ra, ra
    const SW_SP: u32 = 0xafa9_0000; // sw t1, 0(sp)

    struct RestoreModel {
        policy: Option<TransferPolicy>,
        exact: bool,
    }

    impl RestoreModel {
        fn capture() -> Self {
            Self {
                policy: cpi::transfer_policy(),
                exact: primary_cache::exact(),
            }
        }
    }

    impl Drop for RestoreModel {
        fn drop(&mut self) {
            cpi::set_issue_timing(self.policy);
            primary_cache::select_exact(self.exact);
        }
    }

    fn kseg0(va: u32) -> u64 {
        0xffff_ffff_0000_0000 | u64::from(va)
    }

    fn make_ctx(start_va: u32, status: u32, fpu_cond: bool) -> RecompContext {
        let mut ctx = RecompContext::new();
        ctx.cop0_status = status;
        ctx.fpu_cond = fpu_cond;
        ctx.set_r(16, kseg0(start_va));
        ctx.set_r(29, kseg0(0x8000_6000));
        ctx.set_r(31, kseg0(start_va));
        ctx
    }

    fn load_block_memory(start_va: u32, words: &[u32], next_word: Option<u32>) -> Vec<u8> {
        let mut storage = vec![0u8; 0x8000];
        let mut mem = Rdram::new(&mut storage);
        for (idx, &w) in words.iter().enumerate() {
            mem.store_w(kseg0(start_va + 4 * idx as u32), w);
        }
        // Populate the word right after `words` with `next_word` (or a plain
        // non-terminating instruction so any straight run falling off `words`
        // extends past `words.len()` in the dynamic catalog).
        let end_va = start_va + 4 * words.len() as u32;
        mem.store_w(kseg0(end_va), next_word.unwrap_or(ADDIU_T1));
        mem.store_w(kseg0(end_va + 4), ADDIU_T1);
        storage
    }

    /// Compare `turn_plan::TurnBlock` bidirectionally against live
    /// `DynamicMappedUnitCatalogV1` admission AND against `codegen::TurnBlock`.
    fn verify_block_against_dynamic_catalog(
        start_va: u32,
        words: &[u32],
        next_word: Option<u32>,
        code_follows: bool,
        check_budgets: bool,
    ) {
        let runtime_block = RuntimeTurnBlock {
            start_va,
            words,
            next_word,
            code_follows,
        };
        let codegen_block = TurnBlock {
            start_va,
            words,
            next_word,
            code_follows,
        };
        let layout = runtime_block.layout();
        let codegen_layout = codegen_block.layout();
        assert_eq!(layout, codegen_layout, "runtime vs codegen TurnLayout mismatch");
        assert_eq!(layout.len(), words.len());
        assert_eq!(layout.shards(32), codegen_layout.shards(32));
        assert_eq!(layout.covered_words(), codegen_layout.covered_words());
        assert_eq!(layout.native_words(32), codegen_layout.native_words(32));

        let end_va = start_va + 4 * words.len() as u32;
        let stop_before = move |va: fn64_cpu_runtime::GuestVAddr| {
            code_follows && va.to_guest_pc().get() == end_va
        };

        for entry_idx in 0..words.len() {
            let planned = layout.entry(entry_idx).unwrap();
            assert_eq!(
                runtime_block.plan_entry(entry_idx),
                Some(planned),
                "plan_entry disagrees with layout at index {entry_idx}"
            );

            let entry_va = start_va + 4 * entry_idx as u32;
            let key = ExecutionKey::new(BankId::new(1), GuestPc::new(entry_va));
            let mut storage = load_block_memory(start_va, words, next_word);
            let mut mem = Rdram::new(&mut storage);
            let mut ctx = make_ctx(start_va, CU1, true);
            let mut catalog = DynamicMappedUnitCatalogV1::new([0x2A; 32]).unwrap();
            cpi::reset_caches();

            let view = catalog
                .activate_and_run_basic_block_view(
                    key,
                    InstructionBudget::new(65).unwrap(),
                    &mut ctx,
                    &mut mem,
                    stop_before,
                    |_| false,
                )
                .unwrap();

            let dyn_pas: Vec<u32> = view
                .instruction_physical_addrs()
                .map(|pa| pa.get())
                .collect();
            let dyn_len = dyn_pas.len();
            let dyn_words: Vec<u32> = dyn_pas
                .iter()
                .map(|&pa| mem.load_w(kseg0(0x8000_0000 | pa)) as u32)
                .collect();
            let dyn_instrs: Vec<Instruction> = dyn_words
                .iter()
                .copied()
                .map(fn64_cpu_runtime::decode)
                .collect();
            if planned.is_native() {
                assert_eq!(
                    dyn_len,
                    usize::from(planned.words),
                    "native turn length mismatch at start_va={start_va:#x} entry={entry_idx} code_follows={code_follows} next_word={next_word:?}"
                );
                for k in 0..dyn_len {
                    let expected_word = if entry_idx + k < words.len() {
                        words[entry_idx + k]
                    } else {
                        assert_eq!(entry_idx + k, words.len());
                        next_word.expect("lookahead word used for trailing delay slot")
                    };
                    assert_eq!(
                        dyn_words[k], expected_word,
                        "word {k} mismatch at entry {entry_idx}"
                    );
                }

                // Verify `checks_next`: mutating the 64th word from a branch to a
                // straight instruction must change the dynamic block from 63 to 64.
                if planned.checks_next {
                    assert_eq!(planned.words as usize, MAX_DYNAMIC_BLOCK_INSTRUCTIONS - 1);
                    let next_idx = entry_idx + usize::from(planned.words);
                    assert!(next_idx < words.len());
                    let mut mutated = load_block_memory(start_va, words, next_word);
                    {
                        let mut m_mem = Rdram::new(&mut mutated);
                        m_mem.store_w(kseg0(start_va + 4 * next_idx as u32), ADDIU_T1);
                    }
                    let mut m_mem = Rdram::new(&mut mutated);
                    let mut m_ctx = make_ctx(start_va, CU1, true);
                    let mut m_cat = DynamicMappedUnitCatalogV1::new([0x2B; 32]).unwrap();
                    let m_view = m_cat
                        .activate_and_run_basic_block_view(
                            key,
                            InstructionBudget::new(65).unwrap(),
                            &mut m_ctx,
                            &mut m_mem,
                            stop_before,
                            |_| false,
                        )
                        .unwrap();
                    assert_eq!(
                        m_view.instruction_physical_addrs().len(),
                        MAX_DYNAMIC_BLOCK_INSTRUCTIONS,
                        "mutating checks_next word must expand dynamic block to 64"
                    );
                }

                // Verify `needs_cop1`: entry's dynamic block ends in a COP1 branch
                // and raises CoprocessorUnusable when CU1 is cleared.
                if planned.needs_cop1 {
                    let branch_idx = dyn_len - 2;
                    let branch_va = entry_va + 4 * branch_idx as u32;
                    assert_eq!(
                        native_form(&dyn_instrs[branch_idx], branch_va),
                        Some(NativeForm::Cop1Transfer)
                    );
                }

                if check_budgets {
                    let mut test_budgets = vec![1u32, 2, u32::from(planned.words)];
                    if planned.words > 2 {
                        test_budgets.push(u32::from(planned.words) - 1);
                    }
                    for b in test_budgets {
                        let budget = InstructionBudget::new(b).unwrap();
                        let mut b_storage = load_block_memory(start_va, words, next_word);
                        let mut b_mem = Rdram::new(&mut b_storage);
                        let mut b_ctx = make_ctx(start_va, CU1, true);
                        let mut b_cat = DynamicMappedUnitCatalogV1::new([0x2C; 32]).unwrap();
                        let b_view = b_cat
                            .activate_and_run_basic_block_view(
                                key,
                                budget,
                                &mut b_ctx,
                                &mut b_mem,
                                stop_before,
                                |_| false,
                            )
                            .unwrap();
                        assert_eq!(
                            b_view.instruction_physical_addrs().len(),
                            usize::from(planned.words),
                            "admitted block length must not shrink under budget {b}"
                        );
                        assert!(b_view.run.instructions <= b);
                        if b == 1 && dyn_instrs[0].has_delay_slot() {
                            assert_eq!(b_view.run.instructions, 0);
                            assert!(matches!(b_view.run.exit, BlockExit::Checkpoint(_)));
                        }
                        let checked = CheckedTurnExit::from_block_run(
                            b_view.entry,
                            planned.words,
                            budget,
                            b_view.run,
                            TurnDelayContext::None,
                            0,
                            0,
                            0,
                        );
                        assert_eq!(
                            checked.validate(),
                            Ok(()),
                            "CheckedTurnExit invariant failed at entry={entry_idx} budget={b}"
                        );
                    }
                }
            } else {
                // Bidirectional check: every zero-length decline must have a real
                // structural cause in the dynamic block or uncompiled boundary.
                let ends_with_pair = dyn_len >= 2 && dyn_instrs[dyn_len - 2].has_delay_slot();
                let non_delay_end = if ends_with_pair { dyn_len - 1 } else { dyn_len };
                let has_disallowed_op = (0..non_delay_end)
                    .any(|k| native_form(&dyn_instrs[k], entry_va + 4 * k as u32).is_none());
                let has_disallowed_delay = ends_with_pair
                    && native_form(
                        &dyn_instrs[dyn_len - 1],
                        entry_va + 4 * (dyn_len - 1) as u32,
                    ) != Some(NativeForm::Straight);
                let out_of_compiled_words = if ends_with_pair && next_word.is_some() {
                    entry_idx + dyn_len > words.len() + 1
                } else {
                    entry_idx + dyn_len > words.len()
                };
                let uncompiled_64th = dyn_len == MAX_DYNAMIC_BLOCK_INSTRUCTIONS - 1
                    && entry_idx + dyn_len == words.len()
                    && !code_follows
                    && !end_va.is_multiple_of(PAGE_BYTES);
                assert!(
                    has_disallowed_op
                        || has_disallowed_delay
                        || out_of_compiled_words
                        || uncompiled_64th,
                    "unexpected decline at start_va={start_va:#x} entry={entry_idx} dyn_len={dyn_len} code_follows={code_follows} next_word={next_word:?}"
                );
            }
        }
    }

    #[test]
    fn turn_plan_matches_dynamic_catalog_across_edge_cases() {
        let _restore = RestoreModel::capture();
        cpi::set_issue_timing(None);
        primary_cache::select_exact(false);

        // 1. Page boundaries: straight run stops at 4 KiB edge; branch at 0x...FFC
        // pulls its delay slot from 0x...000 on the next page.
        let page_words = [
            ADDIU_T1, ADDIU_T1, ADDIU_T1, JR_RA, NOP, ADDIU_T1, JR_RA, NOP,
        ];
        verify_block_against_dynamic_catalog(0x8000_1000 - 16, &page_words, None, false, true);
        verify_block_against_dynamic_catalog(0x8000_1000 - 12, &page_words, None, false, true);
        verify_block_against_dynamic_catalog(0x8000_1000 - 4, &page_words, None, false, true);

        // Branch right at 0x8000_0FFC with delay slot provided via `next_word` at 0x8000_1000.
        let cross_page_branch = [ADDIU_T1, BEQ_SKIP1];
        verify_block_against_dynamic_catalog(
            0x8000_1000 - 8,
            &cross_page_branch,
            Some(ADDIU_T1),
            false,
            true,
        );
        verify_block_against_dynamic_catalog(
            0x8000_1000 - 8,
            &cross_page_branch,
            Some(MFC0_COUNT),
            false,
            true,
        );

        // 2. Lookahead + code_follows combinations.
        let trailing_branch = [ADDIU_T1, ADDIU_T1, JR_RA];
        for next_word in [None, Some(NOP), Some(ADDIU_T1), Some(MFC0_COUNT), Some(JR_RA)] {
            for code_follows in [false, true] {
                verify_block_against_dynamic_catalog(
                    0x8000_2000,
                    &trailing_branch,
                    next_word,
                    code_follows,
                    true,
                );
            }
        }

        // 3. Exact 64-instruction limit + checks_next lookahead + page boundary at 63.
        let mut long_branch = vec![ADDIU_T1; 63];
        long_branch.extend([JR_RA, NOP]);
        verify_block_against_dynamic_catalog(0x8000_2000, &long_branch, None, false, true);
        verify_block_against_dynamic_catalog(
            0x8000_1000 - 4 * 63,
            &long_branch,
            None,
            false,
            true,
        );
        let mut long_nowhere = vec![ADDIU_T1; 63];
        long_nowhere.extend([J_NOWHERE, NOP]);
        verify_block_against_dynamic_catalog(0x8000_2000, &long_nowhere, None, false, true);
        let run63 = vec![ADDIU_T1; 63];
        verify_block_against_dynamic_catalog(0x8000_2000, &run63, Some(JR_RA), false, true);
        verify_block_against_dynamic_catalog(0x8000_2000, &run63, Some(JR_RA), true, true);

        // 4. Branch-likely, call, indirect jump, COP1 branches, OutsideDelaySlot, and declines.
        let mixed = [
            ADDIU_T1,
            BEQL_TAKEN,
            ADDIU_T1,
            BNEL_ANNUL,
            SW_SP,
            BC1T,
            ADDIU_T1,
            BC1F,
            NOP,
            BC1TL,
            ADDIU_T1,
            BC1FL,
            NOP,
            JAL_LOCAL,
            NOP,
            JALR_RA,
            ADDIU_T1,
            MFC0_COUNT,
            MTC0_COMPARE,
            CACHE_INV_I,
            JR_RA,
            MFC0_COUNT, // OutsideDelaySlot in delay slot -> decline
            SYNC,       // unsupported op -> decline
            SYSCALL,    // unsupported op -> decline
            J_NOWHERE,  // unbacked static target -> decline
            NOP,
            LDC2,
            LWC2,
            JR_RA,
            NOP,
        ];
        verify_block_against_dynamic_catalog(0x8000_2000, &mixed, None, false, true);
        verify_block_against_dynamic_catalog(0x8000_2000, &mixed, None, true, true);

        // Verify CU1 clear traps on a `needs_cop1` entry in dynamic lane.
        let cop1_block = RuntimeTurnBlock {
            start_va: 0x8000_2000,
            words: &[ADDIU_T1, BC1T, NOP],
            next_word: None,
            code_follows: false,
        };
        let cop1_layout = cop1_block.layout();
        assert_eq!(cop1_layout.turns(), [3, 2, 0]);
        assert_eq!(cop1_layout.needs_cop1(), [true, true, false]);
        let mut storage = load_block_memory(0x8000_2000, cop1_block.words, None);
        let mut mem = Rdram::new(&mut storage);
        let mut ctx = make_ctx(0x8000_2000, 0, true); // CU1 = 0
        let mut cat = DynamicMappedUnitCatalogV1::new([0x2D; 32]).unwrap();
        let view = cat
            .activate_and_run_basic_block_view(
                ExecutionKey::new(BankId::new(1), GuestPc::new(0x8000_2000)),
                InstructionBudget::new(64).unwrap(),
                &mut ctx,
                &mut mem,
                |_| false,
                |_| false,
            )
            .unwrap();
        assert!(matches!(
            view.run.exit,
            BlockExit::Fault(CpuFault {
                kind: CpuFaultKind::Exception {
                    exception: CpuException::CoprocessorUnusable,
                    coprocessor: Some(1),
                    ..
                },
                ..
            })
        ));
    }

    #[test]
    fn turn_plan_fuzzed_differential_agrees_with_dynamic_catalog() {
        let _restore = RestoreModel::capture();
        cpi::set_issue_timing(None);
        primary_cache::select_exact(false);

        const POOL: &[u32] = &[
            NOP,
            ADDIU_T1,
            ADDU_T1,
            LW_T0,
            SW_SP,
            ADD_S,
            MFC0_COUNT,
            MTC0_COMPARE,
            CACHE_INV_I,
            JR_RA,
            JALR_RA,
            JAL_LOCAL,
            BEQ_SKIP1,
            BNE_ZERO,
            BEQL_TAKEN,
            BNEL_ANNUL,
            BC1T,
            BC1F,
            BC1TL,
            BC1FL,
            B_SELF,
            SYNC,
            SYSCALL,
            J_NOWHERE,
            LWC2,
        ];

        let mut rng = Rng(0x51a6_06f0_72a1_9c3du64);
        let mut total_entries = 0usize;
        let mut native_entries = 0usize;
        let mut declined_entries = 0usize;
        let mut subset_checked = 0usize;

        for round in 0..256usize {
            let len = match round % 8 {
                0 => 1 + rng.below(6) as usize,
                1 => 62 + rng.below(8) as usize,
                _ => 4 + rng.below(72) as usize,
            };
            let mut words = Vec::with_capacity(len);
            if round % 8 == 1 {
                // Stress the 63/64 instruction boundary with long straight runs.
                for idx in 0..len {
                    if idx < 61 && rng.below(10) != 0 {
                        words.push(rng.pick(&[NOP, ADDIU_T1, ADDU_T1, ADD_S]));
                    } else {
                        words.push(rng.pick(POOL));
                    }
                }
            } else {
                for _ in 0..len {
                    words.push(rng.pick(POOL));
                }
            }

            let start_va = match round % 6 {
                0 => 0x8000_1000 - 4 * (1 + rng.below(8)),
                1 => 0x8000_1000 - 4 * (60 + rng.below(6)),
                2 => 0x8000_1000,
                _ => 0x8000_2000 + 4 * rng.below(64),
            };
            let next_word = match rng.below(4) {
                0 => None,
                1 => Some(NOP),
                2 => Some(ADDIU_T1),
                _ => Some(rng.pick(POOL)),
            };
            let code_follows = rng.below(2) == 0;

            verify_block_against_dynamic_catalog(
                start_va,
                &words,
                next_word,
                code_follows,
                round < 32,
            );

            let block = RuntimeTurnBlock {
                start_va,
                words: &words,
                next_word,
                code_follows,
            };
            let full = block.layout();
            total_entries += full.len();
            for &t in full.turns() {
                if t != 0 {
                    native_entries += 1;
                } else {
                    declined_entries += 1;
                }
            }

            // Subset non-shortening invariant: rejecting FPU/COP0/memory forms
            // must NEVER shorten a dynamic turn into a smaller non-zero prefix.
            let subset_mask = rng.below(4);
            let allow = |instr: &Instruction, _va: u32, form: NativeForm| match subset_mask {
                0 => !matches!(instr, Instruction::AddS { .. }),
                1 => form != NativeForm::OutsideDelaySlot && form != NativeForm::Cop1Transfer,
                2 => !matches!(instr, Instruction::Lw { .. } | Instruction::Sw { .. }),
                _ => matches!(
                    instr,
                    Instruction::Nop
                        | Instruction::Addiu { .. }
                        | Instruction::Addu { .. }
                        | Instruction::Jr { .. }
                        | Instruction::Beq { .. }
                        | Instruction::Bne { .. }
                ),
            };
            let subset = block.layout_for_subset(allow);
            for idx in 0..words.len() {
                let full_entry = full.entry(idx).unwrap();
                let sub_entry = subset.entry(idx).unwrap();
                assert_eq!(
                    block.plan_entry_for_subset(idx, allow),
                    Some(sub_entry),
                    "plan_entry_for_subset mismatch at round={round} idx={idx}"
                );
                assert!(
                    sub_entry == full_entry || sub_entry == PlannedTurn::decline(),
                    "subset shortened turn boundary at round={round} idx={idx}: full={full_entry:?} sub={sub_entry:?}"
                );
                subset_checked += 1;
            }
        }

        assert!(total_entries > 8_000, "too few fuzzed entries: {total_entries}");
        assert!(native_entries > 2_000, "too few native entries: {native_entries}");
        assert!(declined_entries > 2_000, "too few declined entries: {declined_entries}");
        assert_eq!(subset_checked, total_entries);
    }

    #[test]
    fn turn_plan_clock_and_cache_model_guards() {
        let _restore = RestoreModel::capture();
        let words = [ADDIU_T1, JR_RA, NOP];
        let block = RuntimeTurnBlock {
            start_va: 0x8000_2000,
            words: &words,
            next_word: None,
            code_follows: false,
        };

        // Live thread-local checks for Block+Coherent vs Issue vs Exact caches vs Span.
        cpi::set_issue_timing(None);
        primary_cache::select_exact(false);
        assert_eq!(TurnModelSupport::BlockCoherentOnly.check_current(), Ok(()));
        assert!(block
            .layout_for_model(
                TurnModelSupport::BlockCoherentOnly,
                TurnExecutionModel::current()
            )
            .is_ok());

        span::within(Some(32), || {
            assert_eq!(
                TurnModelSupport::BlockCoherentOnly.check_current(),
                Err(TurnModelError::SpanWindowActive)
            );
        });

        for policy in [TransferPolicy::Carry, TransferPolicy::Clear] {
            cpi::set_issue_timing(Some(policy));
            primary_cache::select_exact(false);
            assert_eq!(
                TurnModelSupport::BlockCoherentOnly.check_current(),
                Err(TurnModelError::ClockMismatch {
                    required: TurnClockModel::Block,
                    actual: TurnClockModel::Issue(policy),
                })
            );
            assert_eq!(
                TurnModelSupport::ExactClockCoherent(TurnClockModel::Issue(policy)).check_current(),
                Ok(())
            );

            primary_cache::select_exact(true);
            assert_eq!(
                TurnModelSupport::BlockCoherentOnly.check_current(),
                Err(TurnModelError::ExactCacheUnsupported)
            );
            assert_eq!(
                TurnModelSupport::ExactClockCoherent(TurnClockModel::Issue(policy)).check_current(),
                Err(TurnModelError::ExactCacheUnsupported)
            );
        }

        cpi::set_issue_timing(None);
        primary_cache::select_exact(true);
        assert_eq!(
            TurnModelSupport::BlockCoherentOnly.check_current(),
            Err(TurnModelError::IncompatibleClockAndCache {
                clock: TurnClockModel::Block,
                cache: TurnCacheModel::Exact,
            })
        );
    }
}

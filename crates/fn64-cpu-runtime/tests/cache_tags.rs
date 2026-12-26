//! `CACHE` on the instruction cache, the same in every CPU lane (#1160).
//!
//! Each case runs as dynamic blocks, as a dense and a sparse bank runner on the
//! block clock, and one word at a time in the stepper of the issue clock. All of
//! them must leave the same registers, tags, exception and guest time.

use std::path::PathBuf;
use std::process::Command;

mod support;
use support::current_dev_interpreter_link_spec;

use fn64_cpu_runtime::BankId;
use fn64_cpu_runtime_codegen::{
    emit_bank_runner, emit_sparse_bank_runner, BankBlockInput, BankInput, LinkCallLowering,
    SparseBankInput, TurnBank, TurnBlock,
};

const PC: u32 = 0x8000_1000;
const NOP: u32 = 0;
const JR_RA: u32 = 0x03E0_0008;

const INDEX_INVALIDATE: u32 = 0x00;
const INDEX_LOAD: u32 = 0x04;
const INDEX_STORE: u32 = 0x08;
const HIT_INVALIDATE: u32 = 0x10;
const FILL: u32 = 0x14;
const HIT_WRITE_BACK: u32 = 0x18;
const DATA_HIT_INVALIDATE: u32 = 0x11;

const A0: u32 = 4;
const A1: u32 = 5;
const T0: u32 = 8;
const T1: u32 = 9;

const fn cache(op: u32, base: u32, offset: i16) -> u32 {
    0x2F << 26 | base << 21 | op << 16 | offset as u16 as u32
}
const fn mfc0_tag_lo(rt: u32) -> u32 {
    0x10 << 26 | rt << 16 | 28 << 11
}
const fn mtc0_tag_lo(rt: u32) -> u32 {
    0x10 << 26 | 4 << 21 | rt << 16 | 28 << 11
}
const fn beq(rs: u32, rt: u32, words: i16) -> u32 {
    0x04 << 26 | rs << 21 | rt << 16 | words as u16 as u32
}
const fn beql(rs: u32, rt: u32, words: i16) -> u32 {
    0x14 << 26 | rs << 21 | rt << 16 | words as u16 as u32
}
const fn jr(rs: u32) -> u32 {
    rs << 21 | 0x08
}
const fn jalr(rs: u32) -> u32 {
    rs << 21 | 31 << 11 | 0x09
}
const fn j(target: u32) -> u32 {
    0x02 << 26 | (target >> 2 & 0x03FF_FFFF)
}
/// TagLo of a line that holds page `pa`.
const fn tag(pa: u32, valid: bool) -> u32 {
    (pa >> 12) << 8 | (valid as u32) << 7
}

const MISS: u32 = 19 + 30;

struct Case {
    name: &'static str,
    words: Vec<u32>,
    /// `$a0`, `$a1`, `$t0`, TagLo.
    operands: [u64; 4],
    /// `$t0`, `$t1`, TagLo.
    result: [u32; 3],
    /// (exception, BadVAddr, EPC, branch delay)
    fault: Option<(&'static str, u64, u32, bool)>,
    /// Lines that missed.
    misses: u32,
}

const KSEG0: u64 = 0xFFFF_FFFF_8000_0000;
const KSEG1: u64 = 0xFFFF_FFFF_A000_0000;
/// Mapped to 0x5000 by the harness. The index is that of its own address.
const MAPPED: u64 = 0x0040_2000;
const UNMAPPED: u64 = 0x0060_0000;
const JUNK: u32 = 0x0ABC_DE80;

fn cases() -> Vec<Case> {
    let case = |name, words: &[u32], operands, result, misses| Case {
        name,
        words: words.to_vec(),
        operands,
        result,
        fault: None,
        misses,
    };
    let own = KSEG0 | 0x1000;
    let next = KSEG0 | 0x1020;
    let mut cases = vec![
        case(
            "a load tag sees its own cold line",
            &[cache(INDEX_LOAD, A0, 0), mfc0_tag_lo(T0), JR_RA, NOP],
            [own, 0, 0, u64::from(JUNK)],
            [tag(0x1000, true), 0, tag(0x1000, true)],
            1,
        ),
        case(
            "a load tag sees the line of an earlier word, not a later one",
            &[
                cache(INDEX_LOAD, A0, 0), NOP, NOP, NOP, NOP, NOP, NOP, mfc0_tag_lo(T0),
                cache(INDEX_LOAD, A0, 0), mfc0_tag_lo(T1), JR_RA, NOP,
            ],
            [next, 0, 0, u64::from(JUNK)],
            [0, tag(0x1000, true), tag(0x1000, true)],
            2,
        ),
        case(
            "a line that invalidates itself misses again",
            &[
                cache(INDEX_INVALIDATE, A0, 0), cache(INDEX_LOAD, A0, 0), mfc0_tag_lo(T0),
                cache(HIT_INVALIDATE, A0, 0), JR_RA, NOP,
            ],
            [own, 0, 0, 0],
            [tag(0x1000, true), 0, tag(0x1000, true)],
            3,
        ),
        case(
            "index invalidate takes the page of its operand",
            &[
                cache(FILL, A0, 0), cache(INDEX_INVALIDATE, A1, 0), cache(INDEX_LOAD, A0, 0),
                mfc0_tag_lo(T0), JR_RA, NOP,
            ],
            [KSEG0 | 0x2100, KSEG0 | 0x6100, 0, 0],
            [tag(0x6000, false), 0, tag(0x6000, false)],
            1,
        ),
        case(
            "hit invalidate keeps the page and spares another one",
            &[
                cache(FILL, A0, 0), cache(HIT_INVALIDATE, A1, 0), cache(INDEX_LOAD, A1, 0),
                mfc0_tag_lo(T0), cache(HIT_INVALIDATE, A0, 0), cache(INDEX_LOAD, A1, 0),
                mfc0_tag_lo(T1), JR_RA, NOP,
            ],
            [KSEG0 | 0x2100, KSEG0 | 0x6100, 0, 0],
            [tag(0x2000, true), tag(0x2000, false), tag(0x2000, false)],
            2,
        ),
        case(
            "a hit write back and a data operation leave the tag",
            &[
                cache(FILL, A0, 0), cache(HIT_WRITE_BACK, A0, 0),
                cache(DATA_HIT_INVALIDATE, A0, 0), cache(INDEX_LOAD, A0, 0), mfc0_tag_lo(T0),
                JR_RA, NOP,
            ],
            [KSEG0 | 0x2100, 0, 0, u64::from(JUNK)],
            [tag(0x2000, true), 0, tag(0x2000, true)],
            1,
        ),
        case(
            "a mapped line has the index of its address and the tag of its page",
            &[
                cache(FILL, A0, 0), cache(INDEX_LOAD, A1, 0), mfc0_tag_lo(T0),
                cache(HIT_INVALIDATE, A0, 0), cache(INDEX_LOAD, A1, 0), mfc0_tag_lo(T1),
                JR_RA, NOP,
            ],
            [MAPPED, KSEG1 | 0x2000, 0, 0],
            [tag(0x5000, true), tag(0x5000, false), tag(0x5000, false)],
            1,
        ),
        case(
            "a taken slot runs it",
            &[
                beq(0, 0, 3), cache(INDEX_LOAD, A0, 0), NOP, NOP,
                mfc0_tag_lo(T0), JR_RA, NOP,
            ],
            [own, 0, 0, u64::from(JUNK)],
            [tag(0x1000, true), 0, tag(0x1000, true)],
            1,
        ),
        case(
            "a slot that starts a line sees that line",
            &[
                NOP, NOP, NOP, NOP, NOP, NOP, NOP, beq(0, 0, 2),
                cache(INDEX_LOAD, A0, 0), NOP, mfc0_tag_lo(T0), JR_RA, NOP,
            ],
            [next, 0, 0, u64::from(JUNK)],
            [tag(0x1000, true), 0, tag(0x1000, true)],
            2,
        ),
        case(
            "an annulled slot does not, even with a bad address",
            &[
                beql(0, A0, 3), cache(INDEX_LOAD, A0, 2), mfc0_tag_lo(T0), JR_RA, NOP,
            ],
            [own, 0, 0, u64::from(JUNK)],
            [JUNK, 0, JUNK],
            1,
        ),
        case(
            "the last slot of a chain of jumps sees the lines of the chain",
            &[
                NOP, NOP, NOP, NOP, NOP, NOP, NOP, j(PC + 0x40), j(PC + 0x48), NOP, NOP, NOP,
                NOP, NOP, NOP, NOP,
                cache(INDEX_LOAD, A0, 0), NOP, mfc0_tag_lo(T0), JR_RA, NOP,
            ],
            [next, 0, 0, u64::from(JUNK)],
            [tag(0x1000, true), 0, tag(0x1000, true)],
            3,
        ),
        case(
            "a word-aligned operand is no error, whatever the operation",
            &[
                cache(INDEX_LOAD, A0, 4), cache(DATA_HIT_INVALIDATE, A0, 4), mfc0_tag_lo(T0),
                JR_RA, NOP,
            ],
            [own, 0, 0, 0],
            [tag(0x1000, true), 0, tag(0x1000, true)],
            1,
        ),
    ];
    // PState 2 and 3 are valid. All 32 bits of TagLo reach MFC0, 21 the cache.
    for (state, valid) in [(0, false), (1, false), (2, true), (3, true)] {
        cases.push(case(
            ["store tag 0", "store tag 1", "store tag 2", "store tag 3"][state as usize],
            &[
                mtc0_tag_lo(T0), mfc0_tag_lo(T1), cache(INDEX_STORE, A0, 0),
                cache(INDEX_LOAD, A1, 0), mfc0_tag_lo(T0), JR_RA, NOP,
            ],
            [KSEG1 | 0x2100, KSEG1 | 0x6100, 0xFFFF_FFFF_F777_703F | state << 6, 0],
            [tag(0x7777_0000, valid), 0xF777_703F | (state as u32) << 6, tag(0x7777_0000, valid)],
            1,
        ));
    }
    // The jump itself completes; the fetch at its target raises. That fetch adds no
    // line to the turn in which CACHE already took its own.
    let odd = KSEG0 | 0x2002;
    for (name, words) in [
        ("a slot in front of a misaligned jr target", vec![jr(A1), cache(INDEX_LOAD, A0, 0)]),
        ("a slot in front of a misaligned jalr target", vec![jalr(A1), cache(INDEX_LOAD, A0, 0)]),
        (
            "a chain that ends at a misaligned target",
            vec![j(PC + 0x10), jr(A1), NOP, NOP, cache(INDEX_LOAD, A0, 0), NOP],
        ),
    ] {
        cases.push(Case {
            name,
            words,
            operands: [own, odd, 0, u64::from(JUNK)],
            result: [0, 0, tag(0x1000, true)],
            fault: Some(("AddressErrorLoad", odd, odd as u32, false)),
            misses: 1,
        });
    }
    // A fault comes before every effect: the tags and TagLo stay.
    for (name, op) in [("instruction", INDEX_INVALIDATE), ("data", DATA_HIT_INVALIDATE)] {
        for (kind, address, exception) in [
            ("+1", own + 1, "AddressErrorLoad"),
            ("+2", own + 2, "AddressErrorLoad"),
            ("+3", own + 3, "AddressErrorLoad"),
            ("unmapped", UNMAPPED, "TlbRefillLoad"),
            ("unmapped +2", UNMAPPED + 2, "AddressErrorLoad"),
        ] {
            for slot in [false, true] {
                let name = format!("{name} operand {kind}{}", if slot { " in a slot" } else { "" });
                let words = if slot {
                    vec![NOP, beq(0, 0, 3), cache(op, A0, 0), NOP]
                } else {
                    vec![NOP, cache(op, A0, 0), NOP, NOP]
                };
                cases.push(Case {
                    name: name.leak(),
                    words,
                    operands: [address, 0, 0, u64::from(JUNK)],
                    result: [0, 0, JUNK],
                    fault: Some((exception, address, PC + 4, slot)),
                    misses: 1,
                });
            }
        }
    }
    cases
}

fn emit(emitted: &mut String, index: usize, words: &[u32]) -> bool {
    emitted.push_str(&emit_bank_runner(
        &BankInput {
            name: &format!("dense_{index}"),
            bank: BankId::new(1),
            vram: PC,
            words,
        },
        LinkCallLowering::RuntimeResolved,
    ));
    emitted.push_str(&emit_sparse_bank_runner(
        &SparseBankInput {
            name: &format!("sparse_{index}"),
            bank: BankId::new(1),
            blocks: &[BankBlockInput {
                vram: PC,
                words,
            }],
            verify_live_words: false,
        },
        LinkCallLowering::RuntimeResolved,
    ));
    let end = PC + words.len() as u32 * 4;
    let fixed_shards = TurnBlock {
        start_va: PC,
        words,
        next_word: None,
        code_follows: false,
    }
    .emit(
        &TurnBank {
            bank: BankId::new(1),
            extent: PC..end,
            calls: LinkCallLowering::RuntimeResolved,
        },
        128,
        |_| format!("fixed_{index}"),
    )
    .unwrap();
    assert_eq!(fixed_shards.len(), 1);
    emitted.push_str(&fixed_shards[0].source);
    let fixed_starts_natively = TurnBlock {
        start_va: PC,
        words,
        next_word: None,
        code_follows: false,
    }
    .layout()
    .turns()[0]
        != 0;
    fixed_starts_natively
}

#[test]
fn every_lane_agrees_on_the_instruction_cache_tags() {
    let (mut emitted, mut checks) = (String::new(), String::new());
    for (index, case) in cases().iter().enumerate() {
        let fixed_starts_natively = emit(&mut emitted, index, &case.words);
        let Case { name, words, operands, result, fault, misses } = case;
        let fault = fault.map(|(exception, address, epc, delay)| {
            (exception, address, epc, delay)
        });
        checks.push_str(&format!(
            "    check({name:?}, &{words:?}, {operands:?}, {result:?}, {}, {misses}, dense_{index}, sparse_{index}, fixed_{index}, {fixed_starts_natively});\n",
            match fault {
                Some((exception, address, epc, delay)) =>
                    format!("Some((CpuException::{exception}, {address}u64, {epc}u32, {delay}))"),
                None => "None".to_owned(),
            }
        ));
    }
    for slot in [NOP, cache(INDEX_LOAD, A0, 0)] {
        let words = [jr(A1), slot];
        checks.push_str(&format!(
            "    check_uncached(&{words:?}, {:?});\n",
            [KSEG0 | 0x1000, KSEG0 | 0x2002, 0, 0]
        ));
    }
    run_harness("fn64_cache_tags", &emitted, &checks);
}

#[test]
fn dcache_cold_warm_kseg1_and_invalidate_count_match_in_every_lane() {
    let (mut emitted, mut checks) = (String::new(), String::new());
    let load = 0x8C88_0000; // lw t0, 0(a0)
    let bypass = 0x8CA9_0000; // lw t1, 0(a1)
    let invalidate = cache(DATA_HIT_INVALIDATE, A0, 0);
    for (index, (body, misses)) in [
        (&[load, 0x8C89_000C][..], 1), // Last word of the same line.
        (&[bypass, 0x8CA8_0004], 0),
        (&[bypass, load, bypass, load], 1),
        (&[load, invalidate, load], 2),
    ].into_iter().enumerate() {
        let words = [body, &[JR_RA, NOP]].concat();
        assert!(emit(&mut emitted, index, &words));
        checks.push_str(&format!(
            "    check_data(&{words:?}, {misses}, dense_{index}, sparse_{index}, fixed_{index});\n"
        ));
    }
    run_harness("fn64_dcache_timing", &emitted, &checks);
}

fn run_harness(name: &str, emitted: &str, checks: &str) {
    let harness = include_str!("support/cache_tags_harness.rs");
    let source = format!(
        "#![allow(unused_imports)]\nconst PC: u32 = {PC:#X};\nconst MISS: u32 = {MISS};\n{harness}\n{emitted}\nfn main() {{\n{checks}    println!(\"cache tags ok\");\n}}\n"
    );

    let out_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    let source_path = out_dir.join(format!("{name}.rs"));
    let binary_path = out_dir.join(name);
    std::fs::write(&source_path, source).expect("write the harness source");
    let mut compile = Command::new(std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into()));
    compile.arg("--edition=2021").arg(&source_path);
    current_dev_interpreter_link_spec().apply_to_rustc(&mut compile);
    let compiled = compile
        .arg("-o")
        .arg(&binary_path)
        .output()
        .expect("invoke rustc for the harness");
    assert!(
        compiled.status.success(),
        "the harness did not compile:\n{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let run = Command::new(&binary_path).output().expect("run the harness");
    assert!(
        run.status.success() && String::from_utf8_lossy(&run.stdout).contains("cache tags ok"),
        "the harness failed:\n{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
}

//! Moves to and from every COP0 register, and the Cause of an exception, in the
//! interpreter and in compiled native code. Some also run in the dynamic lane, on
//! both clocks, and one word at a time.
//!
//! The lanes are held to one table of values, because comparing them with each
//! other cannot find a wrong result that they share. The fields are those of the
//! VR4300 User's Manual (5.4, 6.3). What the manual leaves open is as
//! n64-systemtest (MIT) `src/tests/cop0/mod.rs` and
//! `src/tests/tlb/mod.rs` at `747bf57c` have it, and `docs/HARDWARE-AMBIGUITY.md`,
//! entries 27 to 29, say so.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::Command;

mod support;
use support::current_dev_interpreter_link_spec;

use fn64_cpu_runtime::cpi::{set_issue_timing, TransferPolicy};
use fn64_cpu_runtime::step::{CodeAddress, Stepped, SteppedWord};
use fn64_cpu_runtime::{
    run_bank, BankId, BlockExit, BlockRun, CodeBank, CodeCatalog, CpuException, CpuFault,
    CpuFaultKind, DynamicMappedUnitCatalogV1, ExecutionKey, GuestPc, InstructionBudget, Rdram,
    RecompContext, TlbEntryRaw,
};
use fn64_cpu_runtime_codegen::{emit_bank_runner, BankInput, LinkCallLowering, TurnBank, TurnBlock};

include!("support/cop0_registers_harness.rs");

const BANK: u64 = 0x1145;
const JR_RA: u32 = 0x03E0_0008;
const NOP: u32 = 0;
const ERET: u32 = 0x4200_0018;

const V0: u32 = 2;
const V1: u32 = 3;
const A0: u32 = 4;
const A1: u32 = 5;
const A2: u32 = 6;
const A3: u32 = 7;
/// Holds 31.
const T0: u32 = 8;

const EPC: u32 = 14;
const LL_ADDR: u32 = 17;

const fn mfc0(rt: u32, reg: u32) -> u32 {
    0x4000_0000 | rt << 16 | reg << 11
}
const fn dmfc0(rt: u32, reg: u32) -> u32 {
    0x4020_0000 | rt << 16 | reg << 11
}
const fn mtc0(rt: u32, reg: u32) -> u32 {
    0x4080_0000 | rt << 16 | reg << 11
}
const fn dmtc0(rt: u32, reg: u32) -> u32 {
    0x40A0_0000 | rt << 16 | reg << 11
}

struct Case {
    name: String,
    words: Vec<u32>,
    status: u32,
    args: [u64; 4],
    want: String,
}

fn sign_extended(word: u64) -> u64 {
    word as i32 as i64 as u64
}

/// `v0` and `v1` at the return.
fn returns(v0: u64, v1: u64) -> String {
    format!("{v0:#x} {v1:#x} to 0x80009000")
}

/// How a fault reads: its name, its exception code and the coprocessor it names.
type Raised = (&'static str, u32, u32);

/// A fault of the first instruction, or of the slot behind it. The context
/// starts with every other bit of Cause's BD, CE and ExcCode set.
fn raises((name, code, unit): Raised, slot: bool) -> String {
    format!(
        "{name} at {:#x} epc 0x80001000 cause {:#x} after {}",
        VRAM + 4 * u32::from(slot),
        u32::from(slot) << 31 | unit << 28 | 0xfc00 | code << 2,
        1 + u32::from(slot),
    )
}

/// `(register, the bits software can write, the value of the others)`. Random,
/// Wired and Count have their own cases.
const FIELDS: [(u32, u64, u64); 22] = [
    (0, 0x8000_003f, 0),                                // Index
    (2, 0x3fff_ffff, 0),                                // EntryLo0
    (3, 0x3fff_ffff, 0),                                // EntryLo1
    (4, 0xffff_ffff_ff80_0000, 0x0055_5550),            // Context
    (5, 0x01ff_e000, 0),                                // PageMask
    (8, 0, 0x4444_3333_2222_1111),                      // BadVAddr
    (10, 0xc000_00ff_ffff_e0ff, 0),                     // EntryHi
    (11, 0xffff_ffff, 0),                               // Compare
    (12, 0xff57_ffff, 1 << 21),                         // Status, with TS set
    (13, 0x300, 0xb000_fc7c),                           // Cause
    (14, u64::MAX, 0),                                  // EPC
    (15, 0, 0xb22),                                     // PRId
    (16, 0x0f00_800f, 0x7006_6460),                     // Config
    (17, 0xffff_ffff, 0),                               // LLAddr
    (18, 0xffff_fffb, 0),                               // WatchLo
    (19, 0xf, 0),                                       // WatchHi
    (20, 0xffff_fffe_0000_0000, 0x0000_0001_5555_5550), // XContext
    (26, 0xff, 0),                                      // PErr
    (27, 0, 0),                                         // CacheErr
    (28, 0xffff_ffff, 0),                               // TagLo
    (29, 0, 0),                                         // TagHi
    (30, u64::MAX, 0),                                  // ErrorEPC
];

const UNASSIGNED: [u32; 7] = [7, 21, 22, 23, 24, 25, 31];

/// Each leaves Status in kernel mode, where it is written there.
const VALUES: [u64; 5] = [
    0,
    u64::MAX,
    0x0123_4567_89ab_cdef,
    0xfedc_ba98_7654_3212,
    0xffff_ffff_0000_0000,
];

const MOVES: [(&str, fn(u32, u32) -> u32); 2] = [("mtc0", mtc0), ("dmtc0", dmtc0)];

fn register_cases() -> Vec<Case> {
    let mut cases = Vec::new();
    let mut case = |name: String, words: &[u32], [a0, a1]: [u64; 2], want| {
        let mut words = words.to_vec();
        words.extend([JR_RA, NOP]);
        cases.push(Case {
            name,
            words,
            status: 1 << 21,
            args: [a0, a1, 0, 0],
            want,
        });
    };
    for (name, write) in MOVES {
        for value in VALUES {
            for (reg, writable, fixed) in FIELDS {
                let read = value & writable | fixed & !writable;
                // The write to register 7 changes the latch.
                case(
                    format!("{name} {value:#x} to {reg}"),
                    &[write(A0, reg), dmtc0(A1, 7), dmfc0(V0, reg), mfc0(V1, reg)],
                    [value, 0x5a5a_5a5a_a5a5_a5a5],
                    returns(read, sign_extended(read)),
                );
            }
            // They read the last value written to any register, even to a
            // read-only one.
            for reg in UNASSIGNED {
                for written in [reg, EPC, 8, 9, 15, 7] {
                    case(
                        format!("{name} {value:#x} to {written}, read from {reg}"),
                        &[
                            dmtc0(A1, reg),
                            write(A0, written),
                            dmfc0(V0, reg),
                            mfc0(V1, reg),
                        ],
                        [value, 0x5a5a_5a5a_a5a5_a5a5],
                        returns(value, sign_extended(value)),
                    );
                }
            }
        }
        for value in [5, 31, 32, 0xffff_ffff_0000_0011, 64, u64::MAX] {
            let wired = value & 0x3f;
            case(
                format!("{name} {value:#x} to Wired"),
                &[write(A0, 6), NOP, dmfc0(V0, 6), mfc0(V1, 6)],
                [value, 0],
                returns(wired, wired),
            );
        }
        // A write leaves Random alone, which steps down from 31.
        case(
            format!("{name} to Random"),
            &[write(A0, 1), NOP, dmfc0(V0, 1), mfc0(V1, 1)],
            [7, 0],
            returns(29, 28),
        );
        // Random counts from 0 to 63 on its way to a Wired above 31.
        for (wired, passed, [first, second]) in [
            (32, 31, [0, 63]),
            (32, 62, [33, 32]),
            (32, 63, [32, 31]),
            (62, 32, [63, 62]),
            (62, 33, [62, 31]),
            (63, 32, [63, 31]),
        ] {
            let mut words = vec![write(A0, 6)];
            words.resize(passed, NOP);
            words.extend([mfc0(V0, 1), mfc0(V1, 1)]);
            case(
                format!("Random {passed} after {name} {wired} to Wired"),
                &words,
                [wired, 0],
                returns(first, second),
            );
        }
        // Only the write itself is behind the first read, so Count has not
        // moved. MFC0 sees one more tick.
        case(
            format!("{name} to Count"),
            &[write(A0, 9), dmfc0(V0, 9), NOP, mfc0(V1, 9)],
            [0x1234_5678_8765_4321, 0],
            returns(0x8765_4321, sign_extended(0x8765_4322)),
        );
        case(
            format!("{name} to EPC, then eret"),
            &[write(A0, EPC), dmfc0(V0, EPC), mfc0(V1, EPC), ERET],
            [0x1234_5678_8000_4000, 0],
            "0x1234567880004000 0xffffffff80004000 to 0x1234567880004000 with ra 0xffffffff80009000"
                .to_owned(),
        );
    }
    cases
}

/// LL and LLD leave bits 31:4 of the physical address in LLAddr.
fn ll_addr_cases() -> Vec<Case> {
    let ll = 0xC085_0000; // ll a1, 0(a0)
    let lld = 0xD085_0000; // lld a1, 0(a0)
    let sc = 0xE085_0008; // sc a1, 8(a0)
    let scd = 0xF085_0008; // scd a1, 8(a0)
    let read = |access: &[u32]| {
        let mut words = access.to_vec();
        words.extend([dmfc0(V0, LL_ADDR), mfc0(V1, LL_ADDR), JR_RA, NOP]);
        words
    };
    [
        ("ll from KSEG0", 0xffff_ffff_8000_0040, &[ll][..], 0x4),
        ("ll from KSEG1", 0xffff_ffff_a000_1238, &[ll], 0x123),
        ("lld from KSEG0", 0xffff_ffff_8000_0130, &[lld], 0x13),
        ("ll from a mapped page", MAPPED + 0x140, &[ll], 0x214),
        ("lld from a mapped page", MAPPED + 0x1040, &[lld], 0x304),
        ("ll, then sc", 0xffff_ffff_8000_0040, &[ll, sc], 0x4),
        ("lld, then scd", 0xffff_ffff_8000_0040, &[lld, scd], 0x4),
    ]
    .map(|(name, address, access, want)| Case {
        name: name.to_owned(),
        words: read(access),
        status: 0,
        args: [address, 0, 0, 0],
        want: returns(want, want),
    })
    .into()
}

/// SC and SCD test LLbit and nothing else: not the address or the width of the
/// LL, nor whether another SC came before.
fn ll_bit_cases() -> Vec<Case> {
    const V: u64 = 0x3333_3333_3333_3333;
    let access = |op: u32, rt: u32, offset: u32| op << 26 | A0 << 21 | rt << 16 | offset;
    let (ll, lld) = (access(0x30, A2, 0), access(0x34, A2, 0));
    let sc = |rt, offset| access(0x38, rt, offset);
    let scd = |rt, offset| access(0x3c, rt, offset);
    let sw = access(0x2b, A1, 0);
    // The flags in v0 and v1, then a word of memory and its offset.
    let rows: [(&str, Vec<u32>, [u64; 2], u64, u32); 10] = [
        ("sc alone", vec![sc(V0, 0)], [0, V], 0, 0),
        ("scd alone", vec![scd(V0, 0)], [0, V], 0, 0),
        (
            "ll, sc to the next line",
            vec![ll, sc(V0, 0x10)],
            [1, V],
            0x2222_2222,
            0x10,
        ),
        (
            "ll, sc far away",
            vec![ll, sc(V0, 0x800)],
            [1, V],
            0x2222_2222,
            0x800,
        ),
        (
            "ll, sc, sc",
            vec![ll, sc(V0, 0), sc(V1, 0)],
            [1, 1],
            0x3333_3333,
            0,
        ),
        (
            "ll, sc elsewhere, sc",
            vec![ll, sc(V0, 0x40), sc(V1, 0)],
            [1, 1],
            0x3333_3333,
            0,
        ),
        ("ll, scd", vec![ll, scd(V0, 0)], [1, V], 0x2222_2222, 4),
        ("lld, sc", vec![lld, sc(V0, 0)], [1, V], 0x2222_2222, 0),
        (
            "lld, scd to the next line",
            vec![lld, scd(V0, 0x10)],
            [1, V],
            0x2222_2222,
            0x14,
        ),
        ("ll, sw, sc", vec![ll, sw, sc(V0, 0)], [1, V], 0x2222_2222, 0),
    ];
    let mut cases = Vec::new();
    for (name, accesses, [first, second], stored, offset) in rows {
        let mut behind = accesses.clone();
        behind.extend([JR_RA, NOP]);
        let mut in_slot = accesses.clone();
        in_slot.insert(accesses.len() - 1, JR_RA);
        let mut then_word = accesses;
        then_word.extend([access(0x23, V0, offset), JR_RA, NOP]);
        for (how, words, v0) in [
            ("", behind, first),
            (" in a delay slot", in_slot, first),
            (" and the word", then_word, stored),
        ] {
            cases.push(Case {
                name: format!("{name}{how}"),
                words,
                status: 0,
                args: [0xffff_ffff_8000_2000, 0x5a5a_5a5a, 0, 0],
                want: returns(v0, second),
            });
        }
    }
    cases
}

/// `(PageMask, EntryLo0, EntryLo1, EntryHi)`, written and read back.
type TlbRow = ([u64; 4], [u64; 4]);

/// The rows of the suite's "PageMask after TLBWI/TLBR" and "EntryLo0/1/Hi after
/// TLBWI/TLBR", with the PageMask of its latter rows added.
const TLB_ROWS: [TlbRow; 26] = {
    const ALL: u64 = 0x3fff_ffff;
    const LO: u64 = 0x03ff_ffff;
    const HI: u64 = 0xffff_e0ff;
    [
        ([0, 0, 0, 0], [0, 0, 0, 0]),
        ([0b11 << 13, 0, 0, 0], [0b11 << 13, 0, 0, 0]),
        ([0b1111 << 13, 0, 0, 0], [0b1111 << 13, 0, 0, 0]),
        ([0b11_1111 << 13, 0, 0, 0], [0b11_1111 << 13, 0, 0, 0]),
        ([0b1 << 13, 0, 0, 0], [0, 0, 0, 0]),
        ([0b111 << 13, 0, 0, 0], [0b11 << 13, 0, 0, 0]),
        ([0b1_1111 << 13, 0, 0, 0], [0b1111 << 13, 0, 0, 0]),
        ([0b1_1111_1111 << 13, 0, 0, 0], [0b1111_1111 << 13, 0, 0, 0]),
        ([0b10 << 13, 0, 0, 0], [0b11 << 13, 0, 0, 0]),
        ([0b100 << 13, 0, 0, 0], [0, 0, 0, 0]),
        ([0b1000 << 13, 0, 0, 0], [0b1100 << 13, 0, 0, 0]),
        ([0b10_0000 << 13, 0, 0, 0], [0b11_0000 << 13, 0, 0, 0]),
        (
            [0b11_00_01_10_10_01 << 13, 0, 0, 0],
            [0b11_00_00_11_11_00 << 13, 0, 0, 0],
        ),
        ([0x017f_c000, 0, 0, 0], [0x01ff_e000, 0, 0, 0]),
        ([0, ALL, 0, 0], [0, LO - 1, 0, 0]),
        ([0, 0, ALL, 0], [0, 0, LO - 1, 0]),
        ([0, ALL, ALL, HI], [0, LO, LO, HI]),
        (
            [0, ALL, ALL, 0xc000_00ff_ffff_e0ff],
            [0, LO, LO, 0xc000_00ff_ffff_e0ff],
        ),
        ([0x6000, ALL, ALL, HI], [0x6000, LO, LO, 0xffff_80ff]),
        ([0x1_e000, ALL, ALL, HI], [0x1_e000, LO, LO, 0xfffe_00ff]),
        ([0x7_e000, ALL, ALL, HI], [0x7_e000, LO, LO, 0xfff8_00ff]),
        ([0x1f_e000, ALL, ALL, HI], [0x1f_e000, LO, LO, 0xffe0_00ff]),
        ([0x7f_e000, ALL, ALL, HI], [0x7f_e000, LO, LO, 0xff80_00ff]),
        (
            [0x7f_e000, ALL, ALL, 0xc000_00ff_ffff_e0ff],
            [0x7f_e000, LO, LO, 0xc000_00ff_ff80_00ff],
        ),
        ([0x7f_8000, ALL, ALL, HI], [0x7f_8000, LO, LO, 0xff80_60ff]),
        ([0x7f_2000, ALL, ALL, HI], [0x7f_8000, LO, LO, 0xff80_60ff]),
    ]
};

fn tlb_cases() -> Vec<Case> {
    const TLBR: u32 = 0x4200_0001;
    let mut cases = Vec::new();
    for (name, write) in [("tlbwi", 0x4200_0002), ("tlbwr", 0x4200_0006)] {
        for (written, stored) in TLB_ROWS {
            for (reg, value) in [5, 2, 3, 10].into_iter().zip(stored) {
                cases.push(Case {
                    name: format!("{name} of {written:#x?}, register {reg}").replace('\n', " "),
                    words: vec![
                        mtc0(T0, 6), // Wired, so that Random stays 31
                        mtc0(T0, 0), // Index
                        mtc0(A0, 5),
                        mtc0(A1, 2),
                        mtc0(A2, 3),
                        dmtc0(A3, 10),
                        write,
                        mtc0(0, 5),
                        mtc0(0, 2),
                        mtc0(0, 3),
                        dmtc0(0, 10),
                        TLBR,
                        dmfc0(V0, reg),
                        mfc0(V1, reg),
                        JR_RA,
                        NOP,
                    ],
                    status: 0,
                    args: written,
                    want: returns(value, sign_extended(value)),
                });
            }
        }
    }
    cases
}

const EXL: u32 = 1 << 1;
const ERL: u32 = 1 << 2;
const SUPERVISOR: u32 = 1 << 3;
const USER: u32 = 2 << 3;
const UX: u32 = 1 << 5;
const SX: u32 = 1 << 6;
const KX: u32 = 1 << 7;
const CU0: u32 = 1 << 28;
const CU1: u32 = 1 << 29;
const CU2: u32 = 1 << 30;
const FR: u32 = 1 << 26;

const DMTC1: u32 = 0x44a0_0000;
const DMFC1: u32 = 0x4420_0000;
const CTC1_A2_FCSR: u32 = 0x44c6_f800;

/// What a mode makes of a word move, and of a doubleword move.
const MODES: [(&str, u32, [Option<Raised>; 2]); 15] = {
    const UNUSABLE: Option<Raised> = Some(("CoprocessorUnusable Some(0)", 11, 0));
    const RESERVED: Option<Raised> = Some(("ReservedInstruction None", 10, 0));
    [
        ("kernel", 0, [None, None]),
        ("user", USER, [UNUSABLE, UNUSABLE]),
        ("64-bit user", USER | UX, [UNUSABLE, UNUSABLE]),
        ("user with CU0", USER | CU0, [None, RESERVED]),
        ("64-bit user with CU0", USER | CU0 | UX, [None, None]),
        ("user with CU0 and SX", USER | CU0 | SX, [None, RESERVED]),
        ("user with CU0 and KX", USER | CU0 | KX, [None, RESERVED]),
        ("user under EXL", USER | EXL, [None, None]),
        ("user under ERL", USER | ERL, [None, None]),
        ("supervisor", SUPERVISOR, [UNUSABLE, UNUSABLE]),
        ("supervisor with CU0", SUPERVISOR | CU0, [None, RESERVED]),
        (
            "64-bit supervisor with CU0",
            SUPERVISOR | CU0 | SX,
            [None, None],
        ),
        (
            "supervisor with CU0 and UX",
            SUPERVISOR | CU0 | UX,
            [None, RESERVED],
        ),
        (
            "supervisor with CU0 and KX",
            SUPERVISOR | CU0 | KX,
            [None, RESERVED],
        ),
        ("supervisor under EXL", SUPERVISOR | EXL, [None, None]),
    ]
};

fn mode_cases() -> Vec<Case> {
    const INITIAL: [u64; 2] = [0x2222_2222_2222_2222, 0x3333_3333_3333_3333];
    let mut cases = Vec::new();
    for (mode, status, refusals) in MODES {
        for (name, word, refused, v0) in [
            ("mfc0", mfc0(V0, EPC), refusals[0], 0),
            ("mtc0", mtc0(A0, EPC), refusals[0], INITIAL[0]),
            ("dmfc0", dmfc0(V0, EPC), refusals[1], 0),
            ("dmtc0", dmtc0(A0, EPC), refusals[1], INITIAL[0]),
            // The mode decides before the register does.
            (
                "dmfc0 of an unassigned register",
                dmfc0(V0, 7),
                refusals[1],
                0,
            ),
            (
                "dmtc0 of an unassigned register",
                dmtc0(A0, 7),
                refusals[1],
                INITIAL[0],
            ),
        ] {
            let done = returns(v0, INITIAL[1]);
            cases.push(Case {
                name: format!("{name} in {mode} mode"),
                words: vec![word, JR_RA, NOP],
                status,
                args: [0xffff_ffff_8765_4321, 0, 0, 0],
                want: refused.map_or(done.clone(), |fault| raises(fault, false)),
            });
            cases.push(Case {
                name: format!("{name} in a delay slot in {mode} mode"),
                words: vec![JR_RA, word],
                status,
                args: [0xffff_ffff_8765_4321, 0, 0, 0],
                want: refused.map_or(done, |fault| raises(fault, true)),
            });
        }
    }
    cases
}

/// `(rs, rt, HI, LO)`. The multiplier takes 64 bits of `rs` and 35 of `rt`.
/// Values of nemu64-test 3.0.0, `src/tests/arithmetic/mul.rs`.
const PRODUCTS: [[u64; 4]; 22] = [
    [0x10, 0x10, 0, 0x100],
    [0x0001_2334, 0x1234_5678, 0x14b5, 0x30eb_f860],
    [u64::MAX, 0x10, u64::MAX, 0xffff_ffff_ffff_fff0],
    [0x10, u64::MAX, u64::MAX, 0xffff_ffff_ffff_fff0],
    [0xffff_ffff, 0x10, 0xf, 0xffff_ffff_ffff_fff0],
    [0xee_ffff_ffff, 0x10, 0xeef, 0xffff_ffff_ffff_fff0],
    [
        0x10,
        0xee_ffff_ffff,
        0xffff_ffff_ffff_ffef,
        0xffff_ffff_ffff_fff0,
    ],
    [0xff0_1234_5678, 0x0001_2334, 0x1221_2175, 0x30eb_f860],
    [0x0001_2334, 0xff0_1234_5678, 0x14b5, 0x30eb_f860],
    [0xf_7000_0001, 0x10, 0xf7, 0x10],
    [0x10, 0xf_7000_0001, 0xffff_ffff_ffff_fff7, 0x10],
    [0xf_0000_0000, 0x10, 0xf0, 0],
    [0x10, 0xf_0000_0000, 0xffff_ffff_ffff_fff0, 0],
    [0xc_0000_0000, 1, 0xc, 0],
    [1, 0xc_0000_0000, 0xffff_ffff_ffff_fffc, 0],
    [0x2_0000_0000, 1, 2, 0],
    [1, 0x2_0000_0000, 2, 0],
    [0x4_0000_0000, 1, 4, 0],
    [1, 0x4_0000_0000, 0xffff_ffff_ffff_fffc, 0],
    [0x8_0000_0000, 1, 8, 0],
    [1, 0x8_0000_0000, 0, 0],
    [1, 0x40_0000_0000, 0, 0],
];

fn mult_cases() -> Vec<Case> {
    const MULT_A0_A1: u32 = 0x0085_0018;
    const MFHI_V0: u32 = 0x0000_1010;
    const MFLO_V1: u32 = 0x0000_1812;
    let case = |[rs, rt, hi, lo]: [u64; 4]| Case {
        name: format!("mult {rs:#x}, {rt:#x}"),
        words: vec![MULT_A0_A1, MFHI_V0, MFLO_V1, JR_RA, NOP],
        status: 0,
        args: [rs, rt, 0, 0],
        want: returns(hi, lo),
    };
    PRODUCTS.map(case).into()
}

const KSU_3: u32 = SUPERVISOR | USER;

/// What a fault in the first word leaves, `page` naming the address whose page
/// goes to Context, XContext and EntryHi.
fn faults_at(raised: Raised, bad_vaddr: u64, page: u64) -> String {
    format!(
        "{} fields {bad_vaddr:#x} {:#x} {:#x} {:#x}",
        raises(raised, false),
        (page >> 13 & 0x7_ffff) << 4,
        page >> 62 << 31 | (page >> 13 & 0x7ff_ffff) << 4,
        page & 0xc000_00ff_ffff_e000,
    )
}

/// EXL keeps Cause.BD, which starts set.
fn keep_bd(status: u32, fault: String) -> String {
    if status & EXL == 0 {
        return fault;
    }
    fault
        .replace("cause 0xfc", "cause 0x8000fc")
        .replace("cause 0x1000fc", "cause 0x9000fc")
}

/// `lw v0, 0(a0)`, and a store there that is read back there and through the
/// ordinary mapping of the same page.
fn accesses(name: &str, status: u32, address: u64, faults: Option<[String; 2]>) -> [Case; 2] {
    const LW_V0_A0: u32 = 0x8c82_0000;
    const LW_V1_A2: u32 = 0x8cc3_0000;
    const SW_A1_A0: u32 = 0xac85_0000;
    const STORED: u64 = 0x1234_5678;
    let [load, store] = match faults {
        Some(faults) => faults,
        None => [returns(0, 0x3333_3333_3333_3333), returns(STORED, STORED)],
    };
    [
        ("lw", vec![LW_V0_A0, JR_RA, NOP], load),
        ("sw", vec![SW_A1_A0, LW_V0_A0, LW_V1_A2, JR_RA, NOP], store),
    ]
    .map(|(instruction, words, want)| Case {
        name: format!("{instruction} at {address:#x} in {name} mode"),
        words,
        status,
        args: [address, STORED, MAPPED, 0],
        want,
    })
}

const ADDRESS_ERRORS: [Raised; 2] = [
    ("AddressErrorLoad None", 4, 0),
    ("AddressErrorStore None", 5, 0),
];
const REFILLS: [Raised; 2] = [("TlbRefillLoad None", 2, 0), ("TlbRefillStore None", 3, 0)];

/// The upper bits of a 32-bit address below 0x8000_0000. After nemu64-test
/// 3.0.0, `Privilege32UpperBitsTlbMatch` in `src/tests/privilege/mod.rs` and
/// `AddressUpperBitsWithTlbEntry32` in `src/tests/address_error_exception/mod.rs`.
fn upper_address_bit_cases() -> Vec<Case> {
    const UPPERS: [u64; 9] = [
        0,
        0xffff_ffff,
        0x4000_0000,
        1,
        0x80,
        0x100,
        0x2000_0000,
        0x1234_5678,
        0x5555_5555,
    ];
    let mut cases = Vec::new();
    for (name, status, ignored) in [
        ("kernel", 0, false),
        ("user under EXL", USER | EXL, false),
        ("supervisor", SUPERVISOR, false),
        ("user", USER, true),
        ("reserved", KSU_3, true),
    ] {
        for entry in [MAPPED].iter().chain(&UPPER_PAGES[..4]) {
            for upper in UPPERS {
                let low = entry & 0xffff_ffff;
                let address = upper << 32 | low;
                let compared = if ignored { low } else { address };
                let hits = (compared ^ entry) & 0xc000_00ff_0000_0000 == 0;
                let (bad_vaddr, page) = if ignored {
                    (address & 0x3fff_ff00_ffff_ffff, low)
                } else {
                    (address, address)
                };
                let faults = (!hits).then(|| {
                    REFILLS.map(|fault| keep_bd(status, faults_at(fault, bad_vaddr, page)))
                });
                cases.extend(accesses(name, status, address, faults));
            }
        }
    }
    cases
}

/// From 0x8000_0000 on, and with 64-bit addresses, the upper bits decide
/// whether the address is valid. An address error names all of it.
fn kseg_address_cases() -> Vec<Case> {
    const KSEG0: u64 = 0x8000_2000;
    const KSEG1: u64 = 0xa000_2000;
    const KSSEG: u64 = 0xc000_2000;
    const OTHER_REGION: u64 = 0xc000_4000;
    const SIGN: u64 = 0xffff_ffff_0000_0000;
    let mut cases = Vec::new();
    for upper in [0, 1, 0x7fff_ffff, 0x8000_0000, 0xffff_fffe, 0x5555_5555] {
        for (name, status) in [("kernel", 0), ("supervisor", SUPERVISOR), ("user", USER)] {
            for low in [KSEG0, KSEG1, KSSEG, OTHER_REGION] {
                let address = upper << 32 | low;
                let faults = ADDRESS_ERRORS.map(|fault| faults_at(fault, address, address));
                cases.extend(accesses(name, status, address, Some(faults)));
            }
        }
    }
    for (name, status, low, fault) in [
        ("kernel", 0, KSEG0, None),
        ("kernel", 0, KSEG1, None),
        ("kernel", 0, KSSEG, None),
        // The entry has the page, but region 0.
        ("kernel", 0, OTHER_REGION, Some(REFILLS)),
        ("supervisor", SUPERVISOR, KSEG0, Some(ADDRESS_ERRORS)),
        ("supervisor", SUPERVISOR, KSSEG, None),
        ("supervisor", SUPERVISOR, OTHER_REGION, Some(REFILLS)),
        ("user", USER, KSSEG, Some(ADDRESS_ERRORS)),
        ("reserved", KSU_3, KSEG0, Some(ADDRESS_ERRORS)),
    ] {
        let address = SIGN | low;
        let faults = fault.map(|fault| fault.map(|fault| faults_at(fault, address, address)));
        cases.extend(accesses(name, status, address, faults));
    }
    let wide = 0x1234_5678_0000_0000 | MAPPED;
    let faults = ADDRESS_ERRORS.map(|fault| faults_at(fault, wide, wide));
    cases.extend(accesses("64-bit user", USER | UX, wide, Some(faults)));
    cases
}

/// `Privilege32UserFaultFields` in nemu64-test, and the other modes.
fn misaligned_address_cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for (name, status, ignored) in [
        ("kernel", 0, false),
        ("supervisor", SUPERVISOR, false),
        ("user", USER, true),
        ("reserved", KSU_3, true),
    ] {
        for address in [0xffff_ffff_0000_2001, 0x1234_5678_0000_2001, 0x8000_2001] {
            let (bad_vaddr, page) = if ignored && address & 0x8000_0000 == 0 {
                (address & 0x3fff_ff00_ffff_ffff, address & 0xffff_ffff)
            } else {
                (address, address)
            };
            let faults = ADDRESS_ERRORS.map(|fault| faults_at(fault, bad_vaddr, page));
            cases.extend(accesses(name, status, address, Some(faults)));
        }
    }
    cases
}

/// The 64-bit operations are reserved in 32-bit User and Supervisor mode, and
/// nothing else is. None of these words leaves a trace in `v0` or `v1`.
fn doubleword_operation_cases() -> Vec<Case> {
    const RESERVED: Raised = ("ReservedInstruction None", 10, 0);
    const UNUSABLE: Raised = ("CoprocessorUnusable Some(1)", 11, 1);
    let registers = |function: u32| A0 << 21 | A1 << 16 | function;
    let memory = |opcode: u32| opcode << 26 | A0 << 21;
    let mut operations: Vec<(u32, bool)> = Vec::new();
    // DSLLV to DSRAV, DMULT to DDIVU, DADD to DSUBU, DSLL to DSRA32.
    operations.extend([0x14, 0x16, 0x17].map(|function| (registers(function), true)));
    operations.extend((0x1c..=0x1f).map(|function| (registers(function), true)));
    operations.extend((0x2c..=0x2f).map(|function| (registers(function), true)));
    operations.extend(
        [0x38, 0x3a, 0x3b, 0x3c, 0x3e, 0x3f].map(|function| (A1 << 16 | 5 << 6 | function, true)),
    );
    // DADDI, DADDIU, LDL, LDR, LWU, SDL, SDR, LLD, LD, SCD, SD.
    operations.extend(
        [
            0x18, 0x19, 0x1a, 0x1b, 0x27, 0x2c, 0x2d, 0x34, 0x37, 0x3c, 0x3f,
        ]
        .map(|opcode| (memory(opcode), true)),
    );
    operations.extend([(DMFC1, true), (DMTC1, true)]);
    // ROUND.L to FLOOR.L and CVT.L, of a single and a double.
    for function in [0x08, 0x09, 0x0a, 0x0b, 0x25] {
        operations.extend([0x4600_0000, 0x4620_0000].map(|fmt| (fmt | 4 << 6 | function, true)));
    }
    // MULT, DIV, DADDU's word form, LDC1, SDC1, CVT.D.S.
    operations.extend([
        (registers(0x18), false),
        (registers(0x1a), false),
        (registers(0x21), false),
        (memory(0x35), false),
        (memory(0x3d), false),
        (0x4600_0121, false),
    ]);
    let mut cases = Vec::new();
    for (mode, status, refuses) in [
        ("kernel", 0, false),
        ("supervisor", SUPERVISOR, true),
        ("supervisor with KX and UX", SUPERVISOR | KX | UX, true),
        ("64-bit supervisor", SUPERVISOR | SX, false),
        ("user", USER, true),
        ("user with KX and SX", USER | KX | SX, true),
        ("64-bit user", USER | UX, false),
        ("user under EXL", USER | EXL, false),
        ("reserved", KSU_3, true),
    ] {
        for &(word, doubleword) in &operations {
            let needs_cop1 = matches!(word >> 26, 0x11 | 0x35 | 0x3d);
            for cop1 in [CU1, 0] {
                if cop1 == 0 && !needs_cop1 {
                    continue;
                }
                for slot in [false, true] {
                    cases.push(Case {
                        name: format!(
                            "{word:#010x} in {mode} mode, status {:#x}, slot {slot}",
                            status | cop1
                        ),
                        words: if slot {
                            vec![JR_RA, word]
                        } else {
                            vec![word, JR_RA, NOP]
                        },
                        status: status | cop1,
                        args: [MAPPED, 3, 0, 0],
                        want: if cop1 == 0 {
                            keep_bd(status, raises(UNUSABLE, slot))
                        } else if doubleword && refuses {
                            raises(RESERVED, slot)
                        } else {
                            returns(0x2222_2222_2222_2222, 0x3333_3333_3333_3333)
                        },
                    });
                }
            }
        }
    }
    cases
}

/// CFC0 and CTC0 need COP0 and then do nothing. The reserved moves beside them
/// raise Reserved Instruction where COP0 is usable.
fn cop0_control_move_cases() -> Vec<Case> {
    const UNUSABLE: Raised = ("CoprocessorUnusable Some(0)", 11, 0);
    const RESERVED: Raised = ("ReservedInstruction None", 10, 0);
    let mut cases = Vec::new();
    for rs in [2, 3, 6, 7] {
        for (status, slot) in [
            (0, false),
            (0, true),
            (USER | CU0, false),
            (USER, false),
            (USER, true),
        ] {
            if status == USER && rs & 1 != 0 {
                continue;
            }
            let word = 0x4000_0000 | rs << 21 | V0 << 16 | EPC << 11;
            cases.push(Case {
                name: format!("COP0 with rs {rs}, status {status:#x}, slot {slot}"),
                words: if slot {
                    vec![JR_RA, word]
                } else {
                    vec![word, JR_RA, NOP]
                },
                status,
                args: [0; 4],
                want: if status == USER {
                    raises(UNUSABLE, slot)
                } else if rs & 1 != 0 {
                    raises(RESERVED, slot)
                } else {
                    returns(0x2222_2222_2222_2222, 0x3333_3333_3333_3333)
                },
            });
        }
    }
    cases
}

/// Cause.CE names the coprocessor of Coprocessor Unusable. Every other
/// exception clears it.
fn cause_cases() -> Vec<Case> {
    const TOP: u64 = 0x7fff_ffff;
    let raised: [(Raised, u32); 11] = [
        (("AddressErrorLoad None", 4, 0), 0x8c82_0000), // lw v0, 0(a0)
        (("AddressErrorStore None", 5, 0), 0xac82_0000), // sw v0, 0(a0)
        (("Syscall None", 8, 0), 0x0000_000c),
        (("Breakpoint None", 9, 0), 0x0000_000d),
        (("ReservedInstruction None", 10, 0), 0x0000_0001),
        (("CoprocessorUnusable Some(1)", 11, 1), 0x4402_0000), // mfc1 v0, f0
        (("CoprocessorUnusable Some(2)", 11, 2), 0x4802_0000), // mfc2 v0
        (("IntegerOverflow None", 12, 0), 0x0085_1020),        // add v0, a0, a1
        (("Trap None", 13, 0), 0x0000_0034),                   // teq r0, r0
        (("FloatingPoint None", 15, 0), 0x44c6_f800),          // ctc1 a2, fcsr
        (("IntegerOverflow None", 12, 0), 0x2082_0001),        // addi v0, a0, 1
    ];
    let mut cases = Vec::new();
    for (fault, word) in raised {
        let status = if fault.1 == 15 { 1 << 29 } else { 0 };
        for slot in [false, true] {
            cases.push(Case {
                name: format!("{word:#010x} raises {}, slot {slot}", fault.0),
                words: if slot {
                    vec![JR_RA, word]
                } else {
                    vec![word, JR_RA, NOP]
                },
                status,
                // FCSR with the overflow enable and cause.
                args: [TOP, 1, 1 << 9 | 1 << 14, 0],
                want: if fault.1 == 15 {
                    format!("{} fcsr 0x4200", raises(fault, slot))
                } else {
                    raises(fault, slot)
                },
            });
        }
    }
    cases
}

/// A COP1 encoding with no operation raises Unimplemented Operation: Cause.E
/// becomes the only cause in FCSR, and the flags, enables, condition, FS and RM
/// stay. Coprocessor Unusable comes first.
fn reserved_cop1_cases() -> Vec<Case> {
    const FCSR: u32 = 0x0180_0fff;
    const UNUSABLE: Raised = ("CoprocessorUnusable Some(1)", 11, 1);
    // DCFC1 and DCTC1, then the other sub-opcodes.
    let mut words: Vec<u32> = [3, 7, 9, 15, 18, 19, 22, 31]
        .iter()
        .map(|rs| rs << 21 | V0 << 16 | 4 << 11)
        .collect();
    // BC1 on a condition that is not there.
    words.extend([4, 5, 6, 7, 31].map(|condition| 8 << 21 | condition << 16 | 4));
    // `<function>.<fmt> f6,f4,v0`, on registers that MOVF, MOVT, MOVZ and MOVN
    // of later MIPS would move between.
    for (format, functions) in [
        (16, &[0x10, 0x11, 0x12, 0x13, 0x1f, 0x20, 0x22, 0x2f][..]),
        (17, &[0x10, 0x11, 0x12, 0x13, 0x1f, 0x21, 0x26, 0x2f]),
        (20, &[0x00, 0x06, 0x0c, 0x12, 0x22, 0x24, 0x25, 0x30, 0x3f]),
        (21, &[0x00, 0x06, 0x08, 0x12, 0x22, 0x24, 0x25, 0x30, 0x3f]),
    ] {
        for function in functions {
            words.push(format << 21 | V0 << 16 | 4 << 11 | 6 << 6 | function);
        }
    }

    let mut cases = Vec::new();
    for word in words.into_iter().map(|word| 0x11 << 26 | word) {
        for slot in [false, true] {
            let end = if slot { vec![JR_RA, word] } else { vec![word, JR_RA, NOP] };
            cases.push(Case {
                name: format!("{word:#010x} without COP1, slot {slot}"),
                words: end.clone(),
                status: 0,
                args: [0; 4],
                want: raises(UNUSABLE, slot),
            });
            cases.push(Case {
                name: format!("{word:#010x} with COP1, slot {slot}"),
                words: [vec![CTC1_A2_FCSR], end].concat(),
                status: CU1,
                args: [0, 0, FCSR.into(), 0],
                want: format!(
                    "FloatingPoint None at {:#x} epc 0x80001004 cause {:#x} after {} fcsr {:#x}",
                    VRAM + 4 + 4 * u32::from(slot),
                    u32::from(slot) << 31 | 0xfc00 | 15 << 2,
                    2 + u32::from(slot),
                    FCSR | 1 << 17,
                ),
            });
        }
    }
    cases
}

/// f6 = `op` of f2 and f4, then f6 and FCSR. `args` are f2, f4 and the first FCSR.
fn cop1_result(name: String, op: u32, args: [u64; 3], want: String) -> Case {
    let [f2, f4, fcsr] = args;
    Case {
        name,
        words: vec![
            DMTC1 | A0 << 16 | 2 << 11,
            DMTC1 | A1 << 16 | 4 << 11,
            CTC1_A2_FCSR,
            op,
            DMFC1 | V0 << 16 | 6 << 11,
            0x4440_f800 | V1 << 16,
            JR_RA,
            NOP,
        ],
        status: CU1 | FR,
        args: [f2, f4, fcsr, 0],
        want,
    }
}

/// [`cop1_result`] of an operation that raises, with FCSR as it leaves it.
fn cop1_raises(name: String, op: u32, args: [u64; 3], fcsr: u64) -> Case {
    let want = format!(
        "FloatingPoint None at {:#x} epc 0x8000100c cause {:#x} after 4 fcsr {fcsr:#x}",
        VRAM + 12,
        0xfc00 | 15 << 2,
    );
    cop1_result(name, op, args, want)
}

/// `function.fmt f6,f2,f4`, where `double` picks the format.
fn cop1_op(double: bool, function: u32) -> u32 {
    (0x4600_0000 | u32::from(double) << 21) | 4 << 16 | 2 << 11 | 6 << 6 | function
}

/// One, a denormal, and then the quiet and the signaling NaNs at the ends of
/// their ranges, which the VR4300 tells apart the other way round than a host.
fn operand_classes(double: bool) -> (u64, u64, [u64; 3], [u64; 3]) {
    if double {
        (
            1f64.to_bits(),
            0x800f_ffff_ffff_ffff,
            [
                0x7ff0_0000_0000_0001,
                0xfff0_0000_0000_0001,
                0x7ff7_ffff_ffff_ffff,
            ],
            [
                0x7ff8_0000_0000_0000,
                0xfff8_0000_0000_0000,
                0x7fff_ffff_ffff_ffff,
            ],
        )
    } else {
        (
            1f32.to_bits().into(),
            0x807f_ffff,
            [0x7f80_0001, 0xff80_0001, 0x7fbf_ffff],
            [0x7fc0_0000, 0xffc0_0000, 0x7fff_ffff],
        )
    }
}

/// FCSR with FS, a sticky Overflow and rounding towards minus infinity, and
/// what the operations below add to it.
const COP1_FCSR: u64 = 0x0100_0013;
const ENABLE_V: u64 = 1 << 11;
const CAUSE_V: u64 = 1 << 16;
const CAUSE_E: u64 = 1 << 17;
const FLAG_V: u64 = 1 << 6;

/// Arithmetic with a NaN or a denormal (nemu64-test `cop1`). A quiet NaN or a
/// denormal in either place comes before a signaling NaN in the other.
fn cop1_operand_cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for double in [false, true] {
        let (one, denormal, quiet, signaling) = operand_classes(double);
        let canonical = if double {
            0x7ff7_ffff_ffff_ffff
        } else {
            0x7fbf_ffff
        };
        for (name, function, binary) in [
            ("add", 0, true),
            ("sub", 1, true),
            ("mul", 2, true),
            ("div", 3, true),
            ("sqrt", 4, false),
            ("abs", 5, false),
            ("neg", 7, false),
        ] {
            let op = cop1_op(double, function);
            let named = |f2, f4| format!("{name} double {double} of {f2:#x} and {f4:#x}");
            let mut invalid: Vec<_> = signaling.map(|nan| (nan, one)).into();
            let mut unimplemented: Vec<_> = quiet.map(|nan| (nan, one)).into();
            unimplemented.push((denormal, one));
            if binary {
                invalid.extend(signaling.map(|nan| (one, nan)));
                invalid.push((signaling[0], signaling[1]));
                unimplemented.extend(quiet.map(|nan| (one, nan)));
                for refused in [quiet[0], denormal] {
                    unimplemented.push((one, refused));
                    unimplemented.push((refused, signaling[0]));
                    unimplemented.push((signaling[0], refused));
                }
            }
            for (f2, f4) in invalid {
                cases.push(cop1_result(
                    named(f2, f4),
                    op,
                    [f2, f4, COP1_FCSR],
                    returns(canonical, COP1_FCSR | CAUSE_V | FLAG_V),
                ));
                cases.push(cop1_raises(
                    named(f2, f4) + ", enabled",
                    op,
                    [f2, f4, COP1_FCSR | ENABLE_V],
                    COP1_FCSR | ENABLE_V | CAUSE_V,
                ));
            }
            for (f2, f4) in unimplemented {
                cases.push(cop1_raises(
                    named(f2, f4),
                    op,
                    [f2, f4, COP1_FCSR],
                    COP1_FCSR | CAUSE_E,
                ));
            }
        }
    }
    cases
}

/// ROUND, TRUNC, CEIL and FLOOR to L and to W, then CVT.W and CVT.L.
const TO_FIXED: [u32; 10] = [8, 9, 10, 11, 12, 13, 14, 15, 36, 37];

/// An overflow raises Overflow and Inexact, whichever of infinity and the
/// largest finite number the rounding mode makes of it (nemu64-test
/// `cop1/randomized.rs`). A sum that only rounds to that number is Inexact.
fn cop1_overflow_cases() -> Vec<Case> {
    const FS: u64 = 1 << 24;
    const INEXACT: u64 = 1 << 12 | 1 << 2;
    const OVERFLOW: u64 = 1 << 14 | 1 << 4;
    const ENABLE_O: u64 = 1 << 9;
    let mut cases = Vec::new();
    for double in [false, true] {
        let (one, max, infinity, smallest, sign) = if double {
            let bits = [1.0, f64::MAX, f64::INFINITY, f64::MIN_POSITIVE].map(f64::to_bits);
            (bits[0], bits[1], bits[2], bits[3], 1 << 63)
        } else {
            let bits =
                [1.0, f32::MAX, f32::INFINITY, f32::MIN_POSITIVE].map(|x| u64::from(x.to_bits()));
            (bits[0], bits[1], bits[2], bits[3], 1 << 31)
        };
        for negative in [0, sign] {
            for (name, function, f2, f4) in [
                ("add", 0, max | negative, max | negative),
                ("sub", 1, max | negative, max | (sign ^ negative)),
                ("mul", 2, max | negative, max),
                ("div", 3, max | negative, smallest),
            ] {
                let op = cop1_op(double, function);
                let named = |what| format!("{name} double {double} of {f2:#x} and {f4:#x}, {what}");
                for mode in 0..4 {
                    let to_infinity = [true, false, negative == 0, negative != 0][mode as usize];
                    let magnitude = if to_infinity { infinity } else { max };
                    cases.push(cop1_result(
                        named(format!("mode {mode}")),
                        op,
                        [f2, f4, FS | mode],
                        returns(magnitude | negative, FS | mode | OVERFLOW | INEXACT),
                    ));
                    cases.push(cop1_raises(
                        named(format!("mode {mode}, enabled")),
                        op,
                        [f2, f4, FS | ENABLE_O | mode],
                        FS | ENABLE_O | mode | 1 << 14 | 1 << 12,
                    ));
                }
            }
            for (name, function, f4) in [
                ("add", 0, one | negative),
                ("sub", 1, one | (sign ^ negative)),
            ] {
                cases.push(cop1_result(
                    format!("{name} double {double} of {negative:#x} and the largest"),
                    cop1_op(double, function),
                    [max | negative, f4, FS | 1],
                    returns(max | negative, FS | 1 | INEXACT),
                ));
            }
        }
    }
    cases
}

/// A NaN has no integer. Whichever kind it is, the conversion raises
/// Unimplemented Operation (nemu64-test `cop1`).
fn cop1_nan_to_fixed_cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for double in [false, true] {
        let (_, _, quiet, signaling) = operand_classes(double);
        for (function, nan) in TO_FIXED.into_iter().flat_map(|function| {
            [quiet, signaling]
                .concat()
                .into_iter()
                .map(move |nan| (function, nan))
        }) {
            for fcsr in [COP1_FCSR, COP1_FCSR | ENABLE_V] {
                cases.push(cop1_raises(
                    format!("to fixed {function} double {double} of {nan:#x}, FCSR {fcsr:#x}"),
                    cop1_op(double, function) & !(0x1f << 16),
                    [nan, 0, fcsr],
                    fcsr | CAUSE_E,
                ));
            }
        }
    }
    cases
}

/// An L result ends below 2^53 (nemu64-test `cop1`).
fn cop1_long_range_cases() -> Vec<Case> {
    const LIMIT: u64 = 1 << 53;
    let mut cases = Vec::new();
    for double in [false, true] {
        let (limit, sign, below) = if double {
            ((LIMIT as f64).to_bits(), 1 << 63, LIMIT - 1)
        } else {
            ((LIMIT as f32).to_bits().into(), 1 << 31, LIMIT - (1 << 29))
        };
        for function in [8, 9, 10, 11, 37] {
            let op = cop1_op(double, function) & !(0x1f << 16);
            let named = |operand| format!("to long {function} double {double} of {operand:#x}");
            for operand in [limit, limit | sign, limit + 1, limit + 1 | sign] {
                cases.push(cop1_raises(
                    named(operand),
                    op,
                    [operand, 0, COP1_FCSR],
                    COP1_FCSR | CAUSE_E,
                ));
            }
            for (operand, result) in [(limit - 1, below), (limit - 1 | sign, below.wrapping_neg())]
            {
                cases.push(cop1_result(
                    named(operand),
                    op,
                    [operand, 0, COP1_FCSR],
                    returns(result, COP1_FCSR),
                ));
            }
        }
    }
    cases
}

/// A single or a W clears the high word of `fd`, and MOV.S copies it, in either
/// FR mode (nemu64-test `UpperBitsOf32BitOperationFull`,
/// `UpperBitsOf32BitOperationHalf` and `UpperBitsOf32BitConversionHalf`).
fn cop1_high_word_cases() -> Vec<Case> {
    const HIGH: u64 = 0x0123_4567_0000_0000;
    let (s, d, w, l) = (16, 17, 20, 21);
    let single = |value: f32| u64::from(value.to_bits());
    let (four, two) = (HIGH | single(4.0), HIGH | single(2.0));
    // Format and function, f2, then the result. f4 is 2.0.
    let mut rows = vec![
        (s, 0, four, single(6.0)),
        (s, 1, four, single(2.0)),
        (s, 2, four, single(8.0)),
        (s, 3, four, single(2.0)),
        (s, 4, four, single(2.0)),
        (s, 5, four, single(4.0)),
        (s, 6, four, four),
        (s, 7, four, single(-4.0)),
        (d, 32, 4f64.to_bits(), single(4.0)),
        (w, 32, HIGH | 4, single(4.0)),
        (l, 32, 4, single(4.0)),
    ];
    for function in [12, 13, 14, 15, 36] {
        rows.push((s, function, four, 4));
        rows.push((d, function, 4f64.to_bits(), 4));
    }
    let mut cases = Vec::new();
    for (format, function, f2, result) in rows {
        let ft = if format == s && function < 4 { 4 } else { 0 };
        // FR=0 ignores the low bit of `fs`, so f3 there is f2.
        for (status, fs, fd) in [(CU1 | FR, 2, 6), (CU1 | FR, 2, 7), (CU1, 3, 6)] {
            let op = 0x4400_0000 | format << 21 | ft << 16 | fs << 11 | fd << 6 | function;
            cases.push(Case {
                name: format!("{op:#010x} of {f2:#x}, status {status:#x}"),
                words: vec![
                    DMTC1 | A0 << 16 | 2 << 11,
                    DMTC1 | A1 << 16 | 4 << 11,
                    DMTC1 | A2 << 16 | fd << 11,
                    op,
                    DMFC1 | V0 << 16 | fd << 11,
                    DMFC1 | V1 << 16 | 2 << 11,
                    JR_RA,
                    NOP,
                ],
                status,
                args: [f2, two, 0x5555_5555_6666_6666, 0],
                want: returns(result, f2),
            });
        }
    }
    cases
}

/// COP1 loads and stores check their alignment, once COP1 is usable.
fn cop1_alignment_cases() -> Vec<Case> {
    const LOAD: Raised = ("AddressErrorLoad None", 4, 0);
    const STORE: Raised = ("AddressErrorStore None", 5, 0);
    const UNUSABLE: Raised = ("CoprocessorUnusable Some(1)", 11, 1);
    let mut cases = Vec::new();
    for (name, opcode, size, fault) in [
        ("lwc1", 0x31, 4, LOAD),
        ("ldc1", 0x35, 8, LOAD),
        ("swc1", 0x39, 4, STORE),
        ("sdc1", 0x3d, 8, STORE),
    ] {
        for offset in 0..size {
            for (status, slot) in [(CU1, false), (CU1, true), (0, false), (0, true)] {
                let word = opcode << 26 | A0 << 21 | 2 << 16 | offset;
                cases.push(Case {
                    name: format!("{name} at {offset}, status {status:#x}, slot {slot}"),
                    words: if slot {
                        vec![JR_RA, word]
                    } else {
                        vec![word, JR_RA, NOP]
                    },
                    status,
                    args: [0xffff_ffff_8000_2000, 0, 0, 0],
                    want: if status == 0 {
                        raises(UNUSABLE, slot)
                    } else if offset != 0 {
                        raises(fault, slot)
                    } else {
                        returns(0x2222_2222_2222_2222, 0x3333_3333_3333_3333)
                    },
                });
            }
        }
    }
    cases
}

/// FR=0 doubles in odd registers: `fs` means the even register below, `ft` and
/// `fd` the odd one itself. Singles in `fd` are here too, for its high word.
/// FR=1 then reads f3 and f2 as they are.
fn odd_double_cases() -> Vec<Case> {
    let op = |fmt: u32, funct: u32, fd: u32, fs: u32, ft: u32| {
        0x4400_0000 | fmt << 21 | ft << 16 | fs << 11 | fd << 6 | funct
    };
    let (s, d, w, l) = (16, 17, 20, 21);
    let (one, two) = (1f64.to_bits(), 2f64.to_bits());
    let nine = 9f64.to_bits();
    let two_s = u64::from(2f32.to_bits());
    let mov = op(d, 6, 3, 4, 0);
    // f2 and f4 before, then f3 and f2 after.
    let rows: [(&str, Vec<u32>, [u64; 2], [u64; 2]); 18] = [
        ("mov.d", vec![op(d, 6, 3, 5, 0)], [one, two], [two, one]),
        (
            "abs.d",
            vec![op(d, 5, 3, 5, 0)],
            [one, two | 1 << 63],
            [two, one],
        ),
        (
            "neg.d",
            vec![op(d, 7, 3, 5, 0)],
            [one, two],
            [two | 1 << 63, one],
        ),
        (
            "sqrt.d",
            vec![op(d, 4, 3, 5, 0)],
            [one, nine],
            [3f64.to_bits(), one],
        ),
        (
            "add.d",
            vec![mov, op(d, 0, 2, 3, 3)],
            [one, two],
            [two, 3f64.to_bits()],
        ),
        (
            "sub.d",
            vec![mov, op(d, 1, 2, 3, 3)],
            [one, nine],
            [nine, (-8f64).to_bits()],
        ),
        (
            "mul.d",
            vec![mov, op(d, 2, 2, 3, 3)],
            [two, nine],
            [nine, 18f64.to_bits()],
        ),
        (
            "div.d",
            vec![mov, op(d, 3, 2, 3, 3)],
            [nine, two],
            [two, 4.5f64.to_bits()],
        ),
        (
            "cvt.d.s",
            vec![op(s, 33, 3, 5, 0)],
            [one, 2f32.to_bits() as u64],
            [two, one],
        ),
        ("cvt.d.w", vec![op(w, 33, 3, 5, 0)], [one, 2], [two, one]),
        ("cvt.d.l", vec![op(l, 33, 3, 5, 0)], [one, 2], [two, one]),
        ("cvt.l.d", vec![op(d, 37, 3, 5, 0)], [one, two], [2, one]),
        ("trunc.l.d", vec![op(d, 9, 3, 5, 0)], [one, two], [2, one]),
        (
            "c.lt.d",
            vec![
                mov,
                op(d, 60, 0, 3, 3),
                0x4445_f800,
                DMTC1 | A1 << 16 | 2 << 11,
            ],
            [one, two],
            [two, 1 << 23],
        ),
        ("ldc1", vec![mov, 0xd4e3_0000], [one, two], [two, 0]),
        // These clear the high word that MOV.D gave f3, or copy it.
        (
            "add.s",
            vec![mov, op(s, 0, 3, 5, 4)],
            [one, two | two_s],
            [4f32.to_bits().into(), one],
        ),
        (
            "trunc.w.s",
            vec![mov, op(s, 13, 3, 5, 0)],
            [one, two | two_s],
            [2, one],
        ),
        (
            "mov.s",
            vec![op(s, 6, 3, 5, 0)],
            [one, two | two_s],
            [two | two_s, one],
        ),
    ];
    rows.map(|(name, ops, [f2, f4], [f3_after, f2_after])| {
        let mut words = vec![DMTC1 | A0 << 16 | 2 << 11, DMTC1 | A1 << 16 | 4 << 11];
        words.extend(ops);
        words.extend([
            mtc0(A2, 12),
            NOP,
            DMFC1 | V0 << 16 | 3 << 11,
            DMFC1 | V1 << 16 | 2 << 11,
            JR_RA,
            NOP,
        ]);
        Case {
            name: format!("{name} of odd doubles under FR=0"),
            words,
            status: CU1,
            args: [f2, f4, (CU1 | FR).into(), 0xffff_ffff_8000_2000],
            want: returns(f3_after, f2_after),
        }
    })
    .into()
}

/// Of the COP1 control registers, CTC1 writes only FCSR.
fn fcr_cases() -> Vec<Case> {
    const CTC1: u32 = 0x44c0_0000;
    const CFC1: u32 = 0x4440_0000;
    (0..31)
        .map(|register| Case {
            name: format!("ctc1 to {register}"),
            words: vec![
                CTC1 | A1 << 16 | 31 << 11,
                CTC1 | A0 << 16 | register << 11,
                CFC1 | V0 << 16,
                CFC1 | V1 << 16 | 31 << 11,
                JR_RA,
                NOP,
            ],
            status: CU1,
            args: [u64::MAX, 0x0100_0003, 0, 0],
            want: returns(0xa00, 0x0100_0003),
        })
        .collect()
}

/// COP2 has one register, whatever number names it. Its reserved encodings raise
/// Reserved Instruction with Cause.CE at 2.
fn cop2_cases() -> Vec<Case> {
    const UNUSABLE: Raised = ("CoprocessorUnusable Some(2)", 11, 2);
    const RESERVED: Raised = ("ReservedInstruction Some(2)", 10, 2);
    let cop2 = |rs: u32, rt: u32, rd: u32| 0x4800_0000 | rs << 21 | rt << 16 | rd << 11;
    let value = 0x0123_4567_89ab_cdef;
    let mut cases = Vec::new();
    for (write, to) in [("mtc2", 4), ("dmtc2", 5), ("ctc2", 6)] {
        for (read, from, seen) in [
            ("mfc2", 0, sign_extended(value)),
            ("dmfc2", 1, value),
            ("cfc2", 2, sign_extended(value)),
        ] {
            cases.push(Case {
                name: format!("{write}, then {read}"),
                words: vec![
                    cop2(from, V1, 9),
                    cop2(to, A0, 5),
                    cop2(from, V0, 30),
                    JR_RA,
                    NOP,
                ],
                status: CU2,
                args: [value, 0, 0, 0],
                want: returns(seen, 0),
            });
        }
    }
    for rs in 0..32 {
        let moves = matches!(rs, 0..=2 | 4..=6);
        for (status, slot) in [(CU2, false), (CU2, true), (0, false), (0, true)] {
            if moves && status != 0 {
                continue;
            }
            let word = cop2(rs, 0, 0);
            cases.push(Case {
                name: format!("COP2 with rs {rs}, status {status:#x}, slot {slot}"),
                words: if slot {
                    vec![JR_RA, word]
                } else {
                    vec![word, JR_RA, NOP]
                },
                status,
                args: [0; 4],
                want: raises(if status == 0 { UNUSABLE } else { RESERVED }, slot),
            });
        }
    }
    cases
}

/// A device sees the upper word of a doubleword store. The RDRAM registers see
/// both, and answer reads of every width. A device in the harness reads as its
/// address and lists what it is sent.
fn device_cases() -> Vec<Case> {
    const RDRAM_REGISTERS: u64 = 0xffff_ffff_a3f0_0000;
    const CACHED_RDRAM_REGISTERS: u64 = 0xffff_ffff_83f0_0000;
    const PIF_ROM: u64 = 0xffff_ffff_bfc0_0000;
    const PI_END: u64 = 0x9000_0000_7fff_fff8;
    const V: u64 = 0x2222_2222_2222_2222;
    const KX: u32 = 1 << 7;
    let value = 0x0123_4567_89ab_cdef;
    let store = |name: &str, op: u32, at: u64, sent: &[(u64, u32)]| Case {
        name: format!("{name} to {at:#x}"),
        words: vec![op << 26 | A0 << 21 | A1 << 16, JR_RA, NOP],
        status: KX,
        args: [at, value, 0, 0],
        want: sent
            .iter()
            .fold(returns(V, 0x3333_3333_3333_3333), |want, (at, word)| {
                format!("{want}, {word:#x} sent to {at:#x}")
            }),
    };
    let load = |name: &str, op: u32, at: u64, offset: u32, seen: u64| Case {
        name: format!("{name} at {at:#x} + {offset}"),
        words: vec![op << 26 | A0 << 21 | V0 << 16 | offset, JR_RA, NOP],
        status: KX,
        args: [at, 0, 0, 0],
        want: returns(seen, 0x3333_3333_3333_3333),
    };
    let mut cases: Vec<Case> = [
        0xffff_ffff_a400_0000,
        0xffff_ffff_a440_0000,
        0xffff_ffff_b000_0000,
        0xffff_ffff_bfc0_07c0,
        PI_END,
    ]
    .into_iter()
    .map(|at| store("sd", 0x3f, at, &[(at, 0x0123_4567)]))
    .collect();
    for at in [RDRAM_REGISTERS, CACHED_RDRAM_REGISTERS] {
        let sent = [(at, 0x0123_4567), (at + 4, 0x89ab_cdef)];
        cases.push(store("sd", 0x3f, at, &sent));
        let word = at & 0xffff_ffff;
        let both = word << 32 | (word + 4);
        cases.extend([
            load("ld", 0x37, at, 0, both),
            load("lwl", 0x22, at, 1, sign_extended(word << 8 | 0x22)),
            load("lwr", 0x26, at, 2, 0x2222_2222_2200_0000 | word >> 8),
            load("ldl", 0x1a, at, 3, both << 24 | 0x22_2222),
            load("ldr", 0x1b, at, 4, 0x22_2222 << 40 | both >> 24),
        ]);
    }
    cases.push(store("sw", 0x2b, PIF_ROM, &[(PIF_ROM, 0x89ab_cdef)]));
    cases.push(store("sw", 0x2b, PI_END, &[(PI_END, 0x89ab_cdef)]));
    for (name, op) in [("lw", 0x23), ("ll", 0x30)] {
        // The harness answers with the low half of the address.
        cases.push(load(name, op, PI_END, 0, 0x7fff_fff8));
        cases.push(load(name, op, PI_END_MAPPED, 0, 0x7fff_fff8));
    }
    cases
}

/// LWL sign-extends its word. LWR does so only if it loads all four bytes, and
/// else leaves the upper half of the register alone.
fn unaligned_word_cases() -> Vec<Case> {
    let word = 0x8899_aabb;
    let register = 0x0123_4567_89ab_cdef;
    let access = |op: u32, rt: u32, offset: u32| op << 26 | A0 << 21 | rt << 16 | offset;
    [
        ("lwl", 0x22, 0, 0xffff_ffff_8899_aabb),
        ("lwl", 0x22, 1, 0xffff_ffff_99aa_bbef),
        ("lwl", 0x22, 2, 0xffff_ffff_aabb_cdef),
        ("lwl", 0x22, 3, 0xffff_ffff_bbab_cdef),
        ("lwr", 0x26, 0, 0x0123_4567_89ab_cd88),
        ("lwr", 0x26, 1, 0x0123_4567_89ab_8899),
        ("lwr", 0x26, 2, 0x0123_4567_8988_99aa),
        ("lwr", 0x26, 3, 0xffff_ffff_8899_aabb),
    ]
    .into_iter()
    .flat_map(|(name, op, offset, want)| {
        let (store, load) = (access(0x2b, A1, 0), access(op, V0, offset));
        let start = 0x00c0_1025; // or v0, a2, zero
        [
            ("", vec![store, start, load, JR_RA, NOP]),
            (" in a delay slot", vec![store, start, JR_RA, load]),
        ]
        .map(|(how, words)| Case {
            name: format!("{name} at {offset}{how}"),
            words,
            status: 0,
            args: [0xffff_ffff_8000_2000, word, register, 0],
            want: returns(want, 0x3333_3333_3333_3333),
        })
    })
    .collect()
}

/// Jumps in the delay slots of jumps: nemu64-test's `jumps/*.rs` and the ERET
/// tests of `exception_instructions/mod.rs`. Word 8 is the first jump's target.
fn jump_cases() -> Vec<Case> {
    const RA: u32 = 31;
    const OUT: u32 = 0x8000_9000;
    /// `addiu v0, zero, 7`, which shows that the slot ran.
    const MARK: u32 = 0x2402_0007;
    const RAN: u64 = 7;
    const V: u64 = 0x2222_2222_2222_2222;
    const TARGET: u32 = VRAM + 0x20;
    const ERET: u32 = 0x4200_0018;
    let jump = |link: u32, to: u32| (2 + link) << 26 | (to >> 2 & 0x03ff_ffff);
    let jr = |register: u32| register << 21 | 8;
    let jalr = |link: u32, register: u32| register << 21 | link << 11 | 9;
    // A branch to word `to`, if its slot is behind word `at`.
    let branch = |op: u32, at: i32, to: i32| op | ((to - at - 1) as u32 & 0xffff);
    let (beq, bne, beql) = (0x1000_0000, 0x1400_0000, 0x5000_0000);
    let (bnel, bgezal, bc1f) = (0x5400_0000, 0x0411_0000, 0x4500_0000);
    let to = |v0: u64, target: u32, stalled: u32| {
        format!("{v0:#x} 0x3333333333333333 to {target:#x} stalled {stalled}")
    };
    let case = |name: &str, first: u32, second: u32, target: &[u32], a0: u64, want: String| {
        let mut words = vec![first, second, NOP, NOP, NOP, NOP, NOP, NOP];
        words.extend(target);
        words.resize(16, NOP);
        Case {
            name: name.to_owned(),
            words,
            status: 0,
            args: [sign_extended(a0), 0, 0, 0],
            want,
        }
    };
    let j = jump(0, TARGET);
    let out = to(RAN, OUT, 1);
    let fault = |name: &str, code: u32, at: u32, epc: u32, slot: u32, after: &str| {
        let cause = slot << 31 | 0xfc00 | code << 2;
        format!("{name} at {at:#x} epc {epc:#x} cause {cause:#x} after {after}")
    };
    let unusable = |at, epc, slot, after| {
        let cause = slot << 31 | 1 << 28 | 0xfc00 | 11 << 2;
        format!("CoprocessorUnusable Some(1) at {at:#x} epc {epc:#x} cause {cause:#x} after {after} stalled 0")
    };
    let calls = |resume: u32| {
        let link = 0xffff_ffff_0000_0000 | u64::from(resume);
        format!("0x7 calls {OUT:#x} from {resume:#x} with ra {link:#x} stalled 1")
    };
    vec![
        case("J in J", j, jump(0, OUT), &[MARK], 0, out.clone()),
        case("JR in J", j, jr(RA), &[MARK], 0, out.clone()),
        case(
            "J in JR",
            jr(A0),
            jump(0, OUT),
            &[MARK],
            TARGET.into(),
            out.clone(),
        ),
        case(
            "J in taken BEQ",
            branch(beq, 0, 8),
            jump(0, OUT),
            &[MARK],
            0,
            out.clone(),
        ),
        case(
            "J in taken BEQL",
            branch(beql, 0, 8),
            jump(0, OUT),
            &[MARK],
            0,
            out,
        ),
        case("JAL in J", j, jump(1, OUT), &[MARK], 0, calls(TARGET + 4)),
        case(
            "JALR in J",
            j,
            jalr(RA, A0),
            &[MARK],
            OUT.into(),
            calls(TARGET + 4),
        ),
        // The first jump's link is there for the second one.
        case(
            "JR RA in JAL",
            jump(1, TARGET),
            jr(RA),
            &[MARK],
            0,
            to(RAN, VRAM + 8, 1),
        ),
        case(
            "BEQ in J",
            j,
            branch(beq, 7, 12),
            &[MARK],
            0,
            to(RAN, VRAM + 0x30, 1),
        ),
        case("BGEZAL in J", j, branch(bgezal, 7, 12), &[MARK], 0, {
            let link = 0xffff_ffff_0000_0000 | u64::from(TARGET + 4);
            let (to, from) = (VRAM + 0x30, TARGET + 4);
            format!("0x7 calls {to:#x} from {from:#x} with ra {link:#x} stalled 1")
        }),
        case(
            "BNE in J, not taken",
            j,
            branch(bne, 1, 12),
            &[MARK],
            0,
            to(RAN, TARGET + 4, 1),
        ),
        case(
            "BNEL in J, not taken",
            j,
            branch(bnel, 1, 12),
            &[MARK],
            0,
            to(V, TARGET + 4, 1),
        ),
        case(
            "J in BNE, not taken",
            branch(bne, 0, 8),
            jump(0, OUT),
            &[MARK],
            0,
            to(V, OUT, 1),
        ),
        case(
            "J in BNEL, not taken",
            branch(bnel, 0, 8),
            jump(0, OUT),
            &[MARK],
            0,
            to(V, VRAM + 8, 0),
        ),
        case("ERET in J", j, ERET, &[MARK], 0, to(V, 0, 0)),
        case(
            "ERET in BNE, not taken",
            branch(bne, 0, 8),
            ERET,
            &[MARK],
            0,
            to(V, 0, 0),
        ),
        // The jump at the target is a delay slot too, so its own is at word 12.
        case(
            "J in J in J",
            j,
            jump(0, VRAM + 0x30),
            &[jump(0, OUT), NOP, NOP, NOP, MARK],
            0,
            to(RAN, OUT, 2),
        ),
        case(
            "J behind BNE in J",
            j,
            branch(bne, 1, 12),
            &[jump(0, OUT), MARK],
            0,
            to(RAN, OUT, 2),
        ),
        case(
            "SYSCALL in J in J",
            j,
            jump(0, OUT),
            &[0x0000_000c],
            0,
            fault("Syscall None", 8, TARGET, VRAM + 4, 1, "2 stalled 1"),
        ),
        case(
            "an unmapped slot",
            jr(A0),
            jump(0, OUT),
            &[],
            0x0050_0000,
            fault(
                "TlbRefillLoad None",
                2,
                0x0050_0000,
                VRAM + 4,
                1,
                "2 stalled 0",
            ),
        ),
        case(
            "an unaligned slot",
            jr(A0),
            jump(0, OUT),
            &[],
            u64::from(TARGET + 2),
            fault(
                "AddressErrorLoad None",
                4,
                TARGET + 2,
                VRAM + 4,
                1,
                "2 stalled 0",
            ),
        ),
        case(
            "BC1F in J",
            j,
            branch(bc1f, 1, 12),
            &[MARK],
            0,
            unusable(VRAM + 4, VRAM, 1, 2),
        ),
        case(
            "BC1F in BNE, not taken",
            branch(bne, 0, 8),
            branch(bc1f, 1, 12),
            &[MARK],
            0,
            unusable(VRAM + 4, VRAM, 1, 2),
        ),
        case(
            "BC1F",
            branch(bc1f, 0, 8),
            NOP,
            &[],
            0,
            unusable(VRAM, VRAM, 0, 1),
        ),
        case(
            "J in BC1F",
            branch(bc1f, 0, 8),
            jump(0, OUT),
            &[MARK],
            0,
            unusable(VRAM, VRAM, 0, 1),
        ),
    ]
}

/// Jumps to an address that no 32-bit PC names.
fn wide_jump_cases() -> Vec<Case> {
    const RA: u32 = 31;
    /// `addiu v0, zero, 7`
    const MARK: u32 = 0x2402_0007;
    /// Cached, through XKPHYS: word 8 of the program.
    const HERE: u64 = 0x9800_0000_0000_0020 + (VRAM as u64 & 0x1fff_ffff);
    const FAR: u64 = 0xc000_0abc_0ea0_0ff8;
    const KX: u32 = 1 << 7;
    let start = context(0, [0; 4]).r(RA as u8);
    let to = |v0: u64, target: u64, ra: u64, stalled: u32| {
        format!("{v0:#x} 0x3333333333333333 to {target:#x} with ra {ra:#x} stalled {stalled}")
    };
    let jr = |register: u32| register << 21 | 8;
    let jalr = |link: u32, register: u32| register << 21 | link << 11 | 9;
    let link = |word: u32| 0xffff_ffff_0000_0000 | u64::from(VRAM + 4 * word);
    let case = |name: &str, words: &[u32], target: &[u32], a0: u64, want: String| {
        let mut words = words.to_vec();
        words.resize(8, NOP);
        words.extend(target);
        words.resize(16, NOP);
        Case {
            name: name.to_owned(),
            words,
            status: KX,
            args: [a0, 0, 0, 0],
            want,
        }
    };
    vec![
        case("JR", &[jr(A0), MARK], &[], FAR, to(7, FAR, start, 0)),
        case(
            "JR to a zero-extended address",
            &[jr(A0), MARK],
            &[],
            0x8000_9000,
            to(7, 0x8000_9000, start, 0),
        ),
        case(
            "JR to a misaligned address",
            &[jr(A0), MARK],
            &[],
            FAR + 2,
            to(7, FAR + 2, start, 0),
        ),
        // The slot does not redirect the jump.
        case(
            "JR whose slot writes the register",
            &[jr(A0), 0x2404_0000], // addiu a0, zero, 0
            &[],
            FAR,
            to(0x2222_2222_2222_2222, FAR, start, 0),
        ),
        case(
            "JALR",
            &[jalr(RA, A0), MARK],
            &[],
            FAR,
            to(7, FAR, link(2), 0),
        ),
        // The slot of the second jump is at the wide address.
        case(
            "BEQ in JR",
            &[jr(A0), 0x1000_0004],
            &[MARK],
            HERE,
            to(7, HERE + 16, start, 1),
        ),
        case(
            "JALR in JR",
            &[jr(A0), jalr(RA, A1)],
            &[MARK],
            HERE,
            "0x7 0x3333333333333333 to 0x0 stalled 1".to_owned(),
        ),
    ]
}

/// A Compare write is timed as a Count read is: by the instructions in front of
/// it, where a slot counts from its branch.
fn compare_cases() -> Vec<Case> {
    const COMPARE: u32 = 11;
    const COMPARE_VALUE: u64 = 0xffff_ffff_8765_4321;
    let mut cases = Vec::new();
    for (name, write) in MOVES {
        for (before, in_slot) in [(1, false), (7, false), (7, true)] {
            let mut words = vec![NOP; before];
            if in_slot {
                words.extend([JR_RA, write(A0, COMPARE)]);
            } else {
                words.extend([write(A0, COMPARE), JR_RA, NOP]);
            }
            cases.push(Case {
                name: format!("{name} to Compare after {before}, slot {in_slot}"),
                words,
                status: 0,
                args: [COMPARE_VALUE, 0, 0, 0],
                want: format!(
                    "{} with Compare 0x87654321 after {before}",
                    returns(0x2222_2222_2222_2222, 0x3333_3333_3333_3333)
                ),
            });
        }
    }
    cases
}

fn cases() -> Vec<Case> {
    let mut cases = register_cases();
    cases.extend(tlb_cases());
    cases.extend(mode_cases());
    cases.extend(cause_cases());
    cases.extend(compare_cases());
    cases.extend(cop1_alignment_cases());
    cases.extend(odd_double_cases());
    cases.extend(cop2_cases());
    cases.extend(device_cases());
    cases.extend(cases_for_every_lane());
    cases
}

fn cases_for_every_lane() -> Vec<Case> {
    let mut cases = jump_cases();
    cases.extend(wide_jump_cases());
    cases.extend(cases_for_the_stepper());
    cases
}

/// The jump cases say how the block lanes count a jump in a slot. The stepper
/// counts it word by word.
fn cases_for_the_stepper() -> Vec<Case> {
    let mut cases = mult_cases();
    cases.extend(upper_address_bit_cases());
    cases.extend(kseg_address_cases());
    cases.extend(misaligned_address_cases());
    cases.extend(doubleword_operation_cases());
    cases.extend(ll_addr_cases());
    cases.extend(ll_bit_cases());
    cases.extend(unaligned_word_cases());
    cases.extend(fcr_cases());
    cases.extend(cop0_control_move_cases());
    cases.extend(reserved_cop1_cases());
    cases.extend(cop1_operand_cases());
    cases.extend(cop1_overflow_cases());
    cases.extend(cop1_nan_to_fixed_cases());
    cases.extend(cop1_long_range_cases());
    cases.extend(cop1_high_word_cases());
    cases
}

fn in_the_interpreter(case: &Case) -> (String, String) {
    let bank = BankId::new(BANK);
    let mut catalog = CodeCatalog::new();
    catalog
        .register(CodeBank::new(bank, GuestPc::new(VRAM), case.words.clone()).unwrap())
        .unwrap();
    report(
        case.status,
        case.args,
        &case.words,
        |key, budget, ctx, mem| run_bank(&catalog, bank, key, budget, ctx, mem),
    )
}

/// Where a lane that fetches its words has to enter the program. User and
/// Supervisor mode may not fetch from KSEG0.
fn entry_of(case: &Case, key: ExecutionKey) -> ExecutionKey {
    if case.status & (EXL | ERL) != 0 || case.status & KSU_3 == 0 {
        return key;
    }
    ExecutionKey::new(key.bank, GuestPc::new(MAPPED_VRAM))
}

/// The end of a run from [`entry_of`], as if it had started at [`VRAM`].
fn as_in_kseg0((end, registers): (String, String)) -> (String, String) {
    let page = |vram: u32| format!("{:#x}", vram >> 12);
    (end.replace(&page(MAPPED_VRAM), &page(VRAM)), registers)
}

/// The lane that decodes live RDRAM, one block a turn.
fn in_the_dynamic_lane(case: &Case) -> (String, String) {
    let mut catalog = DynamicMappedUnitCatalogV1::new([0x5a; 32]).unwrap();
    as_in_kseg0(report(
        case.status,
        case.args,
        &case.words,
        |key, budget, ctx, mem| {
            let key = entry_of(case, key);
            catalog
                .activate_and_run_basic_block_fast(key, budget, ctx, mem, |_| false, |_| false)
                .map(|block| block.run)
        },
    ))
}

/// The lane that runs one word at a time, for the issue clock.
fn in_the_stepper(case: &Case) -> (String, String) {
    let bank = BankId::new(BANK);
    as_in_kseg0(report(
        case.status,
        case.args,
        &case.words,
        |key, budget, ctx, mem| {
            let start = entry_of(case, key).pc;
            let end = start.get() + 4 * case.words.len() as u32;
            let mut pc = CodeAddress::current(ctx, start);
            let mut done = 0;
            while done < budget.get() {
                let mut stepped = SteppedWord::fetch(ctx, mem, bank, pc)?.execute(ctx, mem);
                while let Stepped::Branch(slot) = stepped {
                    done += 1;
                    stepped = if slot.annulled() {
                        Stepped::Done(slot.annul(ctx))
                    } else {
                        SteppedWord::fetch_slot(ctx, mem, slot)?.execute(ctx, mem)
                    };
                }
                let Stepped::Done(run) = stepped else {
                    unreachable!("a branch is followed by its slot")
                };
                done += run.instructions;
                match run.exit {
                    BlockExit::Checkpoint(next) if (start.get()..end).contains(&next.pc.get()) => {
                        pc = CodeAddress::current(ctx, next.pc);
                    }
                    BlockExit::Checkpoint(next) => {
                        let exit = BlockExit::ResolveTransfer {
                            source_bank: bank,
                            target_pc: next.pc,
                        };
                        return Ok::<_, CpuFault>(BlockRun::new(exit, done));
                    }
                    exit => return Ok(BlockRun::new(exit, done)),
                }
            }
            panic!("{} did not end", case.name)
        },
    ))
}

/// Every case that ends otherwise than its table says, so one run shows them all.
/// The lanes book the stalls of an instruction in different places, so only a
/// case that says how many it wants is held to them, and the same goes for the
/// address registers of a fault.
fn mismatches<'a>(ends: impl Iterator<Item = (&'a Case, String)>) -> String {
    let mut wrong = String::new();
    for (case, end) in ends {
        let (end, stalled) = end.rsplit_once(" stalled ").unwrap_or((&end, ""));
        let (stalled, fields) = stalled.split_once(" fields ").unwrap_or((stalled, ""));
        let mut end = end.to_owned();
        for (name, value) in [(" stalled ", stalled), (" fields ", fields)] {
            if case.want.contains(name) {
                end = end + name + value;
            }
        }
        if end != case.want {
            writeln!(wrong, "{}: got {end}, want {}", case.name, case.want).unwrap();
        }
    }
    wrong
}

#[test]
fn the_interpreter_moves_cop0_registers_like_the_hardware() {
    let cases = cases();
    let wrong = mismatches(cases.iter().map(|case| (case, in_the_interpreter(case).0)));
    assert!(wrong.is_empty(), "\n{wrong}");
}

#[test]
fn the_dynamic_lane_ends_like_the_hardware() {
    let cases = cases_for_every_lane();
    for issue_clock in [None, Some(TransferPolicy::Carry)] {
        set_issue_timing(issue_clock);
        let wrong = mismatches(cases.iter().map(|case| (case, in_the_dynamic_lane(case).0)));
        assert!(wrong.is_empty(), "\n{issue_clock:?}\n{wrong}");
    }
    set_issue_timing(None);
}

#[test]
fn the_stepper_ends_like_the_hardware() {
    let cases = cases_for_the_stepper();
    let wrong = mismatches(cases.iter().map(|case| (case, in_the_stepper(case).0)));
    assert!(wrong.is_empty(), "\n{wrong}");
}

/// A console would go round this one until an interrupt.
#[test]
fn a_chain_of_jumps_without_an_end_stops_loudly() {
    let to_itself = 0x0800_0000 | (VRAM >> 2 & 0x03ff_ffff);
    let case = Case {
        name: "J to itself in its own slot".to_owned(),
        words: vec![to_itself, to_itself],
        status: 0,
        args: [0; 4],
        want: String::new(),
    };
    let end = in_the_dynamic_lane(&case).0;
    assert!(end.contains("UnsupportedInstruction"), "{end}");
}

#[test]
fn native_code_moves_cop0_registers_like_the_hardware_and_the_interpreter() {
    let cases = cases();
    let mut programs: Vec<&[u32]> = cases.iter().map(|case| &case.words[..]).collect();
    programs.sort_unstable();
    programs.dedup();

    let mut source = format!(
        "#![allow(unused_imports)]\nuse fn64_cpu_runtime::*;\nconst BANK: u64 = {BANK:#x};\n{}",
        include_str!("support/cop0_registers_harness.rs")
    );
    for (index, words) in programs.iter().enumerate() {
        source.push_str(&emit_bank_runner(
            &BankInput {
                name: &format!("program_{index}"),
                bank: BankId::new(BANK),
                vram: VRAM,
                words,
            },
            LinkCallLowering::RuntimeResolved,
        ));
    }
    source.push_str(
        "type Runner = fn(ExecutionKey, InstructionBudget, &mut RecompContext, &mut Rdram) -> BlockRun;\n\
         const CASES: &[(Runner, u32, [u64; 4], &[u32])] = &[\n",
    );
    for case in &cases {
        let program = programs.binary_search(&&case.words[..]).unwrap();
        writeln!(
            source,
            "(program_{program}, {}, {:?}, &{:?}),",
            case.status, case.args, case.words
        )
        .unwrap();
    }
    source.push_str(
        "];\nfn main() {
    std::panic::set_hook(Box::new(|_| {}));
    for &(runner, status, args, words) in CASES {
        let (end, registers) = report(status, args, words, |key, budget, ctx, mem| {
            Ok::<_, ()>(runner(key, budget, ctx, mem))
        });
        println!(\"{end}\\n{registers}\");
    }
}\n",
    );

    let out_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    let source_path = out_dir.join("fn64_cop0_registers.rs");
    let binary_path = out_dir.join("fn64_cop0_registers");
    std::fs::write(&source_path, source).expect("write the native COP0 source");
    let mut compile = Command::new(std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into()));
    compile.arg("--edition=2021").arg(&source_path);
    current_dev_interpreter_link_spec().apply_to_rustc(&mut compile);
    let compiled = compile
        .arg("-o")
        .arg(&binary_path)
        .output()
        .expect("invoke rustc");
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let run = Command::new(&binary_path)
        .output()
        .expect("run the native COP0 cases");
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );

    let stdout = String::from_utf8(run.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 2 * cases.len());
    let native = || cases.iter().zip(lines.chunks_exact(2));
    let wrong = mismatches(native().map(|(case, lines)| (case, lines[0].to_owned())));
    assert!(wrong.is_empty(), "\n{wrong}");
    for (case, lines) in native() {
        assert_eq!(
            lines[1],
            in_the_interpreter(case).1,
            "registers after {}",
            case.name
        );
    }
}

/// Block-clock misaligned COP1 transfers must agree across the dynamic block
/// lane, an ordinary generated bank, and a fixed native turn: a wide KUSEG
/// miss raises TLBL/TLBS refill (`0x8000_0000`), a low-word mapped hit raises
/// AdEL/AdES (`0x8000_0180`), and CU1=0 always takes CoprocessorUnusable first.
#[test]
fn cop1_misaligned_wide_address_matches_across_dynamic_bank_and_fixed_turn() {
    const WIDE_MISS: u64 = 0x0000_0001_0040_0001;
    const LOW_HIT: u64 = MAPPED | 1;
    const REFILL: u32 = 0x8000_0000;
    const GENERAL: u32 = 0x8000_0180;

    struct Row {
        name: String,
        words: Vec<u32>,
        status: u32,
        a0: u64,
        want_vector: u32,
        want_exc_code: u32,
        want_bd: bool,
    }

    let mut rows = Vec::new();
    for (op_name, opcode, store) in [
        ("lwc1", 0x31u32, false),
        ("ldc1", 0x35, false),
        ("swc1", 0x39, true),
        ("sdc1", 0x3d, true),
    ] {
        let word = opcode << 26 | A0 << 21 | 2 << 16;
        let tlb_code = if store { 3 } else { 2 };
        let addr_code = if store { 5 } else { 4 };
        for slot in [false, true] {
            let words = if slot {
                vec![JR_RA, word]
            } else {
                vec![word, JR_RA, NOP]
            };
            rows.push(Row {
                name: format!("{op_name} wide miss, slot {slot}"),
                words: words.clone(),
                status: CU1,
                a0: WIDE_MISS,
                want_vector: REFILL,
                want_exc_code: tlb_code,
                want_bd: slot,
            });
            rows.push(Row {
                name: format!("{op_name} low-word hit, slot {slot}"),
                words: words.clone(),
                status: CU1,
                a0: LOW_HIT,
                want_vector: GENERAL,
                want_exc_code: addr_code,
                want_bd: slot,
            });
            rows.push(Row {
                name: format!("{op_name} wide miss CU1=0, slot {slot}"),
                words,
                status: 0,
                a0: WIDE_MISS,
                want_vector: GENERAL,
                want_exc_code: 11,
                want_bd: slot,
            });
        }
    }

    let mut programs: Vec<&[u32]> = rows.iter().map(|row| &row.words[..]).collect();
    programs.sort_unstable();
    programs.dedup();

    let mut source = format!(
        "#![allow(unused_imports)]\nuse fn64_cpu_runtime::*;\nconst BANK: u64 = {BANK:#x};\n{}",
        include_str!("support/cop0_registers_harness.rs")
    );
    for (index, words) in programs.iter().enumerate() {
        source.push_str(&emit_bank_runner(
            &BankInput {
                name: &format!("bank_{index}"),
                bank: BankId::new(BANK),
                vram: VRAM,
                words,
            },
            LinkCallLowering::RuntimeResolved,
        ));
        let block = TurnBlock {
            start_va: VRAM,
            words,
            next_word: None,
            code_follows: false,
        };
        let layout = block.layout();
        assert_eq!(
            layout.turns()[0],
            words.len() as u8,
            "fixed native turn must admit program {index}: {words:#x?}"
        );
        let bank = TurnBank {
            bank: BankId::new(BANK),
            extent: VRAM..VRAM + words.len() as u32 * 4,
            calls: LinkCallLowering::RuntimeResolved,
        };
        let shards = block
            .emit(&bank, words.len(), |shard| format!("fixed_{index}_{shard}"))
            .expect("emit fixed native turn");
        assert_eq!(shards.len(), 1);
        source.push_str(&shards[0].source);
    }

    source.push_str(
        "type Runner = fn(ExecutionKey, InstructionBudget, &mut RecompContext, &mut Rdram) -> BlockRun;\n\
         fn run_fault(status: u32, a0: u64, words: &[u32], runner: Runner) -> String {\n\
             let mut ctx = context(status, [a0, 0, 0, 0]);\n\
             let mut storage = vec![0u8; 0x4000];\n\
             for (vaddr, &word) in (0xffff_ffff_0000_0000 | u64::from(VRAM)..).step_by(4).zip(words) {\n\
                 Rdram::new(&mut storage).store_w(vaddr, word);\n\
             }\n\
             fn64_cpu_runtime::cpi::reset_icache();\n\
             fn64_cpu_runtime::cpi::block_fetch_cost(VRAM, VRAM & 0x1fff_ffff, 16);\n\
             let run = runner(\n\
                 ExecutionKey::new(BankId::new(BANK), GuestPc::new(VRAM)),\n\
                 InstructionBudget::new(128).unwrap(),\n\
                 &mut ctx,\n\
                 &mut Rdram::new(&mut storage),\n\
             );\n\
             let BlockExit::Fault(fault) = run.exit else {\n\
                 panic!(\"expected fault, got {:?}\", run.exit);\n\
             };\n\
             let vector = fault.enter_exception(&mut ctx).expect(\"enter exception\").get();\n\
             format!(\n\
                 \"vec={vector:#x} cause={:#x} bd={} epc={:#x} bad={:#x} ctx={:#x} xctx={:#x} ehi={:#x}\",\n\
                 ctx.cop0_cause,\n\
                 ctx.cop0_cause >> 31,\n\
                 ctx.cop0_epc,\n\
                 ctx.cop0_badvaddr,\n\
                 ctx.cop0_context,\n\
                 ctx.cop0_xcontext,\n\
                 ctx.cop0_entry_hi,\n\
             )\n\
         }\n\
         const CASES: &[(Runner, Runner, u32, u64, &[u32])] = &[\n",
    );
    for row in &rows {
        let program = programs.binary_search(&&row.words[..]).unwrap();
        writeln!(
            source,
            "(bank_{program}, fixed_{program}_0, {}, {}, &{:?}),",
            row.status, row.a0, row.words
        )
        .unwrap();
    }
    source.push_str(
        "];\nfn main() {\n\
             for &(bank_fn, fixed_fn, status, a0, words) in CASES {\n\
                 println!(\"{}\", run_fault(status, a0, words, bank_fn));\n\
                 println!(\"{}\", run_fault(status, a0, words, fixed_fn));\n\
             }\n\
         }\n",
    );

    let out_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    let source_path = out_dir.join("fn64_cop1_misaligned_wide.rs");
    let binary_path = out_dir.join("fn64_cop1_misaligned_wide");
    std::fs::write(&source_path, source).expect("write cop1 misaligned wide source");
    let mut compile = Command::new(std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into()));
    compile.arg("--edition=2021").arg(&source_path);
    current_dev_interpreter_link_spec().apply_to_rustc(&mut compile);
    let compiled = compile
        .arg("-o")
        .arg(&binary_path)
        .output()
        .expect("invoke rustc");
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let run = Command::new(&binary_path)
        .output()
        .expect("run cop1 misaligned wide probe");
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let stdout = String::from_utf8(run.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 2 * rows.len());

    set_issue_timing(None);
    let mut wrong = String::new();
    for (row, pair) in rows.iter().zip(lines.chunks_exact(2)) {
        let mut ctx = context(row.status, [row.a0, 0, 0, 0]);
        let mut storage = vec![0u8; 0x4000];
        for (vaddr, &word) in (0xffff_ffff_0000_0000 | u64::from(VRAM)..)
            .step_by(4)
            .zip(&row.words)
        {
            Rdram::new(&mut storage).store_w(vaddr, word);
        }
        fn64_cpu_runtime::cpi::reset_icache();
        fn64_cpu_runtime::cpi::block_fetch_cost(VRAM, VRAM & 0x1fff_ffff, 16);
        let run = DynamicMappedUnitCatalogV1::new([0x5a; 32])
            .unwrap()
            .activate_and_run_basic_block_fast(
                ExecutionKey::new(BankId::new(BANK), GuestPc::new(VRAM)),
                InstructionBudget::new(128).unwrap(),
                &mut ctx,
                &mut Rdram::new(&mut storage),
                |_| false,
                |_| false,
            )
            .expect("dynamic block execution")
            .run;
        let BlockExit::Fault(fault) = run.exit else {
            panic!("{}: expected fault, got {:?}", row.name, run.exit);
        };
        let vector = fault.enter_exception(&mut ctx).expect("enter exception").get();
        let dyn_line = format!(
            "vec={vector:#x} cause={:#x} bd={} epc={:#x} bad={:#x} ctx={:#x} xctx={:#x} ehi={:#x}",
            ctx.cop0_cause,
            ctx.cop0_cause >> 31,
            ctx.cop0_epc,
            ctx.cop0_badvaddr,
            ctx.cop0_context,
            ctx.cop0_xcontext,
            ctx.cop0_entry_hi,
        );
        if vector != row.want_vector
            || (ctx.cop0_cause >> 2 & 31) != row.want_exc_code
            || (ctx.cop0_cause >> 31 != 0) != row.want_bd
            || ctx.cop0_epc != GuestPc::new(VRAM).sign_extended()
        {
            writeln!(wrong, "{}: dynamic unexpected {dyn_line}", row.name).unwrap();
        }
        if pair[0] != dyn_line {
            writeln!(wrong, "{}: bank={} vs dyn={dyn_line}", row.name, pair[0]).unwrap();
        }
        if pair[1] != dyn_line {
            writeln!(wrong, "{}: fixed={} vs dyn={dyn_line}", row.name, pair[1]).unwrap();
        }
    }
    assert!(wrong.is_empty(), "\n{wrong}");
}

/// Status.RE (bit 25) reverses endianness in User mode only (EXL=ERL=0,
/// KSU>=2): instruction fetches XOR PA by 4, byte and partial accesses by 7,
/// halfwords by 6, words by 4, doublewords by 0, and unmapped faults keep the
/// raw virtual address in BadVAddr. Verified on the dynamic lane (block +
/// issue fetch, RE=1 -> RE=0 on the same page, jump-in-delay-slot fetch,
/// plain/partial/LL loads and stores, non-User inactivity, and raw BadVAddr)
/// and on the stepper for RE=1 instruction fetch.
#[test]
fn reverse_endian_user_mode_matches_across_lanes() {
    const RE: u32 = 1 << 25;
    const USER_RE_32: u32 = CU1 | RE | (2 << 3);
    const USER_RE_64: u32 = CU1 | RE | (2 << 3) | (1 << 5); // UX=1
    const SUP_RE: u32 = CU1 | RE | (1 << 3);
    const KERN_RE: u32 = CU1 | RE;
    const USER_RE_EXL: u32 = USER_RE_32 | EXL;
    const FIXTURE: [u8; 8] = [0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01];

    let swap_pairs = |words: &[u32]| -> Vec<u32> {
        let mut out = words.to_vec();
        if out.len() & 1 != 0 {
            out.push(NOP);
        }
        for pair in out.chunks_exact_mut(2) {
            pair.swap(0, 1);
        }
        out
    };

    // 1. Instruction fetch ^ 4 + RE=1 -> RE=0 cache-coherence toggle on the same page.
    let prog = [
        0x2402_0001u32, // addiu v0, zero, 1
        0x0002_1040,    // sll   v0, v0, 1   -> 2
        0x2442_0003,    // addiu v0, v0, 3   -> 5
        0x0000_000c,    // syscall
    ];
    let swapped = swap_pairs(&prog);
    for status in [USER_RE_32, USER_RE_64] {
        for issue_clock in [None, Some(TransferPolicy::Carry)] {
            set_issue_timing(issue_clock);
            let mut ctx = context(status, [0; 4]);
            let mut storage = vec![0u8; 0x4000];
            for (i, &w) in swapped.iter().enumerate() {
                Rdram::new(&mut storage).store_w(0xffff_ffff_8000_1000 + i as u64 * 4, w);
            }
            let mut catalog = DynamicMappedUnitCatalogV1::new([0x5a; 32]).unwrap();
            let run = catalog
                .activate_and_run_basic_block_fast(
                    ExecutionKey::new(BankId::new(BANK), GuestPc::new(MAPPED_VRAM)),
                    InstructionBudget::new(64).unwrap(),
                    &mut ctx,
                    &mut Rdram::new(&mut storage),
                    |_| false,
                    |_| false,
                )
                .expect("RE=1 dynamic fetch")
                .run;
            assert!(matches!(
                run.exit,
                BlockExit::Fault(CpuFault {
                    kind: CpuFaultKind::Exception {
                        exception: CpuException::Syscall,
                        ..
                    },
                    ..
                })
            ));
            assert_eq!(ctx.r(2), 5, "RE=1 dynamic fetch result ({issue_clock:?})");

            // Now clear RE on the SAME catalog and page, overwrite with unswapped
            // code returning 9, and verify the L1 cache does not reuse the RE=1 block.
            let prog_re0 = [0x2402_0009u32, 0x0000_000c]; // addiu v0, zero, 9; syscall
            for (i, &w) in prog_re0.iter().enumerate() {
                Rdram::new(&mut storage).store_w(0xffff_ffff_8000_1000 + i as u64 * 4, w);
            }
            ctx.cop0_status &= !RE;
            ctx.set_r(2, 0);
            let run0 = catalog
                .activate_and_run_basic_block_fast(
                    ExecutionKey::new(BankId::new(BANK), GuestPc::new(MAPPED_VRAM)),
                    InstructionBudget::new(64).unwrap(),
                    &mut ctx,
                    &mut Rdram::new(&mut storage),
                    |_| false,
                    |_| false,
                )
                .expect("RE=0 dynamic fetch after RE=1")
                .run;
            assert!(matches!(
                run0.exit,
                BlockExit::Fault(CpuFault {
                    kind: CpuFaultKind::Exception {
                        exception: CpuException::Syscall,
                        ..
                    },
                    ..
                })
            ));
            assert_eq!(ctx.r(2), 9, "RE=0 dynamic fetch must not reuse RE=1 block");
        }
        set_issue_timing(None);
    }

    // Stepper agrees on RE=1 instruction fetch.
    {
        let mut ctx = context(USER_RE_32, [0; 4]);
        let mut storage = vec![0u8; 0x4000];
        for (i, &w) in swapped.iter().enumerate() {
            Rdram::new(&mut storage).store_w(0xffff_ffff_8000_1000 + i as u64 * 4, w);
        }
        let mut pc = CodeAddress::current(&ctx, GuestPc::new(MAPPED_VRAM));
        for _ in 0..4 {
            let mut mem = Rdram::new(&mut storage);
            let Stepped::Done(run) = SteppedWord::fetch(&ctx, &mem, BankId::new(BANK), pc)
                .expect("stepper RE=1 fetch")
                .execute(&mut ctx, &mut mem)
            else {
                panic!("unexpected delay slot");
            };
            match run.exit {
                BlockExit::Checkpoint(next) => pc = CodeAddress::current(&ctx, next.pc),
                BlockExit::Fault(CpuFault {
                    kind: CpuFaultKind::Exception {
                        exception: CpuException::Syscall,
                        ..
                    },
                    ..
                }) => break,
                other => panic!("unexpected exit {other:?}"),
            }
        }
        assert_eq!(ctx.r(2), 5);
    }

    // 2. Data loads, stores, partial loads/stores, COP1, LL/SC, unmapped raw BadVAddr,
    //    and non-User modes (Kernel/Supervisor/EXL) where RE must be inactive.
    let load_cases: &[(&str, u32, u32, u64, u64)] = &[
        // (name, status, word, initial_v0, expected_v0)
        ("LB RE=1", USER_RE_32, 0x8082_0000, 0, 0x01),
        ("LBU RE=1", USER_RE_32, 0x9082_0000, 0, 0x01),
        ("LH RE=1", USER_RE_32, 0x8482_0000, 0, 0x0201),
        ("LHU RE=1", USER_RE_32, 0x9482_0000, 0, 0x0201),
        ("LW RE=1", USER_RE_32, 0x8c82_0000, 0, 0x0403_0201),
        ("LWU RE=1", USER_RE_64, 0x9c82_0000, 0, 0x0403_0201),
        ("LD RE=1", USER_RE_64, 0xdc82_0000, 0, 0x0807_0605_0403_0201),
        ("LL RE=1", USER_RE_32, 0xc082_0000, 0, 0x0403_0201),
        ("LLD RE=1", USER_RE_64, 0xd082_0000, 0, 0x0807_0605_0403_0201),
        ("LWL+0 RE=1", USER_RE_32, 0x8882_0000, 0x00ef_0102, 0x01ef_0102),
        ("LWR+1 RE=1", USER_RE_32, 0x9882_0001, 0x00ef_0102, 0x0004_0302),
        ("LDL+0 RE=1", USER_RE_64, 0x6882_0000, 0x1122_3344_5566_7788, 0x0122_3344_5566_7788),
        ("LDR+1 RE=1", USER_RE_64, 0x6c82_0001, 0x1122_3344_5566_7788, 0x1108_0706_0504_0302),
        // Non-User modes must NOT reverse endianness even when Status.RE=1.
        ("LB Kernel RE=1", KERN_RE, 0x8082_0000, 0, 0x08),
        ("LB Supervisor RE=1", SUP_RE, 0x8082_0000, 0, 0x08),
        ("LB User EXL=1 RE=1", USER_RE_EXL, 0x8082_0000, 0, 0x08),
    ];
    for &(name, status, word, init_v0, want) in load_cases {
        let mut ctx = context(status, [MAPPED, 0, 0, 0]);
        ctx.set_r(2, init_v0);
        let mut storage = vec![0u8; 0x4000];
        for (i, &b) in FIXTURE.iter().enumerate() {
            Rdram::new(&mut storage).store_b(0xffff_ffff_8000_2000 + i as u64, u32::from(b));
        }
        let words = [word, 0x0000_000c]; // op; syscall
        let is_re = ctx.reverse_endian_active();
        let stored = if is_re { swap_pairs(&words) } else { words.to_vec() };
        for (i, &w) in stored.iter().enumerate() {
            Rdram::new(&mut storage).store_w(0xffff_ffff_8000_1000 + i as u64 * 4, w);
        }
        let mut catalog = DynamicMappedUnitCatalogV1::new([0x5a; 32]).unwrap();
        let _ = catalog
            .activate_and_run_basic_block_fast(
                ExecutionKey::new(BankId::new(BANK), GuestPc::new(MAPPED_VRAM)),
                InstructionBudget::new(64).unwrap(),
                &mut ctx,
                &mut Rdram::new(&mut storage),
                |_| false,
                |_| false,
            )
            .unwrap();
        assert_eq!(ctx.r(2), want, "{name}");
    }

    // 3. Unmapped access under RE=1 keeps raw BadVAddr (no ^7 / ^6 / ^4 tweak).
    {
        let unmapped = MAPPED + 0x4000;
        let mut ctx = context(USER_RE_32, [unmapped, 0, 0, 0]);
        let mut storage = vec![0u8; 0x4000];
        let words = swap_pairs(&[0x8082_0000, NOP]); // lb v0, 0(a0)
        for (i, &w) in words.iter().enumerate() {
            Rdram::new(&mut storage).store_w(0xffff_ffff_8000_1000 + i as u64 * 4, w);
        }
        let mut catalog = DynamicMappedUnitCatalogV1::new([0x5a; 32]).unwrap();
        let run = catalog
            .activate_and_run_basic_block_fast(
                ExecutionKey::new(BankId::new(BANK), GuestPc::new(MAPPED_VRAM)),
                InstructionBudget::new(64).unwrap(),
                &mut ctx,
                &mut Rdram::new(&mut storage),
                |_| false,
                |_| false,
            )
            .unwrap()
            .run;
        let BlockExit::Fault(fault) = run.exit else {
            panic!("expected TLBL fault, got {:?}", run.exit);
        };
        fault.enter_exception(&mut ctx);
        assert_eq!(ctx.cop0_badvaddr, unmapped);
    }

    // 4. Partial stores (SWL, SWR, SDL, SDR) and plain stores (SB, SH, SW, SD) under RE=1.
    let store_cases: &[(&str, u32, u32, u64, u64)] = &[
        ("SB RE=1", USER_RE_32, 0xa082_0000, 0x81, 0xaaaa_aaaa_aaaa_aa81),
        ("SH RE=1", USER_RE_32, 0xa482_0000, 0x92a3, 0xaaaa_aaaa_aaaa_92a3),
        ("SW RE=1", USER_RE_32, 0xac82_0000, 0xb4c5_d6e7, 0xaaaa_aaaa_b4c5_d6e7),
        ("SD RE=1", USER_RE_64, 0xfc82_0000, 0x1122_3344_5566_7788, 0x1122_3344_5566_7788),
        ("SWL+0 RE=1", USER_RE_32, 0xa882_0000, 0x5060_7080, 0xaaaa_aaaa_aaaa_aa50),
        ("SWR+1 RE=1", USER_RE_32, 0xb882_0001, 0x5060_7080, 0xaaaa_aaaa_6070_80aa),
        ("SDL+0 RE=1", USER_RE_64, 0xb082_0000, 0x1020_3040_5060_7080, 0xaaaa_aaaa_aaaa_aa10),
        ("SDR+1 RE=1", USER_RE_64, 0xb482_0001, 0x1020_3040_5060_7080, 0x2030_4050_6070_80aa),
    ];
    for &(name, status, word, val, want_qword) in store_cases {
        let mut ctx = context(status, [MAPPED, 0, 0, 0]);
        ctx.set_r(2, val);
        let mut storage = vec![0u8; 0x4000];
        storage[0x2000..0x2008].fill(0xaa);
        let words = swap_pairs(&[word, 0x0000_000c]);
        for (i, &w) in words.iter().enumerate() {
            Rdram::new(&mut storage).store_w(0xffff_ffff_8000_1000 + i as u64 * 4, w);
        }
        let mut catalog = DynamicMappedUnitCatalogV1::new([0x5a; 32]).unwrap();
        let _ = catalog
            .activate_and_run_basic_block_fast(
                ExecutionKey::new(BankId::new(BANK), GuestPc::new(MAPPED_VRAM)),
                InstructionBudget::new(64).unwrap(),
                &mut ctx,
                &mut Rdram::new(&mut storage),
                |_| false,
                |_| false,
            )
            .unwrap();
        let actual = Rdram::new(&mut storage).load_d(0xffff_ffff_8000_2000);
        assert_eq!(actual, want_qword, "{name}");
    }

    // 5. N1: a jump in a jump's delay slot under User+RE must fetch the target
    //    word through ^ 4 on both Block and Issue dynamic clocks.
    {
        let target_a = MAPPED_VRAM + 0x20;
        let target_b = MAPPED_VRAM + 0x40;
        let j = |va: u32| 0x0800_0000 | ((va >> 2) & 0x03ff_ffff);
        for issue_clock in [None, Some(TransferPolicy::Carry)] {
            set_issue_timing(issue_clock);
            let mut ctx = context(USER_RE_32, [0; 4]);
            let mut storage = vec![0u8; 0x4000];
            // Entry at MAPPED_VRAM: j target_a; j target_b (swapped pair for RE=1).
            let entry_words = swap_pairs(&[j(target_a), j(target_b)]);
            for (i, &w) in entry_words.iter().enumerate() {
                Rdram::new(&mut storage).store_w(0xffff_ffff_8000_1000 + i as u64 * 4, w);
            }
            // target_a (0x1020): word 0 = addiu v0, zero, 1; word 1 = addiu v0, zero, 0x10
            // Stored swapped for RE=1 so fetching target_a reads addiu v0, zero, 1.
            let target_a_words = swap_pairs(&[0x2402_0001, 0x2402_0010]);
            for (i, &w) in target_a_words.iter().enumerate() {
                Rdram::new(&mut storage).store_w(0xffff_ffff_8000_1020 + i as u64 * 4, w);
            }
            let target_b_words = swap_pairs(&[0x0000_000c, NOP]);
            for (i, &w) in target_b_words.iter().enumerate() {
                Rdram::new(&mut storage).store_w(0xffff_ffff_8000_1040 + i as u64 * 4, w);
            }
            let mut catalog = DynamicMappedUnitCatalogV1::new([0x5a; 32]).unwrap();
            let _ = catalog
                .activate_and_run_basic_block_fast(
                    ExecutionKey::new(BankId::new(BANK), GuestPc::new(MAPPED_VRAM)),
                    InstructionBudget::new(64).unwrap(),
                    &mut ctx,
                    &mut Rdram::new(&mut storage),
                    |_| false,
                    |_| false,
                )
                .expect("User+RE jump-in-delay-slot");
            assert_eq!(
                ctx.r(2),
                1,
                "User+RE jump-in-delay-slot fetched wrong target word ({issue_clock:?})"
            );
        }
        set_issue_timing(None);
    }
}

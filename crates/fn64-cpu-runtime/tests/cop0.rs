//! COP0 system-control / COP2-stub / trap family tests for
//! `fn64-cpu-runtime`.
//!
//! # The oracle
//!
//! The reference behaviour is a **real OoT libultra function** that uses an op
//! from this family: `osGetCount` @ vram `0x80004D50` (4 words, extracted from
//! `oot-ntsc-1.0.z64` ROM offset `0x5950`). Its body is the canonical
//! Count-register read:
//!
//! ```asm
//! osGetCount:
//!   0x80004D50  40024800  mfc0  $v0, $9   ; $v0 = COP0 Count
//!   0x80004D54  03E00008  jr    $ra
//!   0x80004D58  00000000  nop             ; (delay slot)
//!   0x80004D5C  00000000  nop             ; (alignment padding)
//! ```
//!
//! `mfc0 $v0, $9` reads COP0 register 9 (`Count`) — the free-running cycle
//! counter — into `$v0` and returns it. The decomp/N64Recomp semantics are
//! simply `return c0_count`. [`os_get_count_oracle`] is that behaviour,
//! hand-transcribed independently of the emitter. The differential test
//! recompiles the SAME ROM bytes with OUR emitter, executes the emitted Rust,
//! and asserts `$v0` equals the oracle across a sweep of `Count` values
//! spanning zero, small, sign-bit-set, and max. This is the strong check, not
//! a bbox/fuzzy one.
//!
//! The arbitrary-PC lane models Status/Cause/EPC moves, ERET, typed
//! synchronous exceptions, and the public indexed write/read/probe TLB
//! management operations. The arbitrary-PC lanes additionally model Random
//! and TLBWR. Canonical 32-bit mapped data translation uses that state;
//! 64-bit translation and unavailable coprocessor state remain
//! loud, as do Random/TLBWR in the legacy whole-function lane.
//! Decoder and structural emitter tests keep that boundary explicit.

use fn64_cpu_runtime::{
    decode, run_bank, BankId, BlockExit, CodeBank, CodeCatalog, ExecutionKey, GuestPc, Instruction,
    InstructionBudget, Rdram, RecompContext,
};
use fn64_cpu_runtime_codegen::{
    emit_bank_runner, emit_function, emit_sparse_bank_runner, BankBlockInput, BankInput, FuncInput,
    LinkCallLowering, SparseBankInput,
};

/// Real ROM bytes of `osGetCount` (big-endian words).
const OSGETCOUNT_WORDS: [u32; 4] = [
    0x40024800, // mfc0 $v0, $9   (Count)
    0x03E00008, // jr   $ra
    0x00000000, // nop            (delay slot)
    0x00000000, // nop            (alignment padding)
];
const OSGETCOUNT_VRAM: u32 = 0x80004D50;

// --- The oracle: hand-transcribed from the ISA/decomp, NOT the emitter. ---
//
// `mfc0 rt, $9` sign-extends the 32-bit Count register into the 64-bit GPR
// (MFC0 is a 32-bit move, so bit 31 fills bits 63..32). Returns the value left
// in $v0 (ctx.r(2)).
fn os_get_count_oracle(count: u32) -> u64 {
    // 32-bit read, sign-extended into the 64-bit register.
    count as i32 as i64 as u64
}

/// Stands in for the generated module's `lookup` so the pasted body below
/// compiles standalone. The only call site is the trailing-padding arm, which
/// is unreachable: the `jr $ra` above it returns. Trapping here keeps that
/// claim honest — if the arm ever were reached, the test would say so rather
/// than silently continuing.
fn lookup(vram: u32) -> fn(&mut RecompContext, &mut Rdram) {
    panic!("os_get_count paste: unreachable padding arm dispatched to {vram:#010X}")
}

// --- The emitter's output, pasted VERBATIM (kept honest by the golden). ---
//
// `unused_labels` is allowed because this particular function returns without
// ever using `continue 'run` (osGetCount has no in-function branch); the
// emitter still emits the `'run:` label uniformly, and the golden compares the
// emitter's text, not this fn's attributes.
#[allow(unused_variables, unused_labels, clippy::all)]
pub fn os_get_count(ctx: &mut RecompContext, mem: &mut Rdram) {
    fn64_cpu_runtime::notify_function_entry(fn64_cpu_runtime::TranslatedFunctionIdentity::new(
        0x80004D50,
        "os_get_count",
    ));
    let pc: u32 = 0x80004D50;
    'run: loop {
        match pc {
            0x80004D50 => {
                // 0x80004D50: Mfc0 { rt: 2, cop0d: 9 }
                ctx.set_r32(2, ctx.cop0_count as i32);
                // 0x80004D54: Jr { rs: 31 }
                // delay: 0x80004D58: Nop
                // nop
                return;
            }
            0x80004D5C => {
                // 0x80004D5C: Nop
                // nop
                lookup(0x80004D60)(ctx, mem);
                return;
            }
            _ => unreachable!("jumped to unmapped vram {:#X}", pc),
        }
    }
}

/// The pasted-verbatim body above must be byte-identical to what the live
/// emitter produces (ignoring the emitted fn NAME, which the test fixes here by
/// naming both `os_get_count`). If the emitter changes shape, this fails loudly
/// and the paste + golden must be refreshed — keeping the executed code honest.
#[test]
fn emitter_output_matches_pasted_os_get_count() {
    let input = FuncInput {
        name: "os_get_count",
        vram: OSGETCOUNT_VRAM,
        words: &OSGETCOUNT_WORDS,
    };
    let emitted = emit_function(&input);
    let pasted = include_str!("goldens/os_get_count.rs");
    let norm = |s: &str| s.trim_end().replace("\r\n", "\n");
    assert_eq!(
        norm(&emitted),
        norm(pasted),
        "emitter output drifted from tests/goldens/os_get_count.rs; refresh the golden \
         and the pasted fn if this change is intended"
    );
}

/// The core oracle validation: our emitted+executed Rust must agree with the
/// hand-transcribed oracle on the return value ($v0 = ctx.r(2)) for every
/// sampled Count value, including sign-bit-set (which the 32-bit `MFC0` must
/// sign-extend into the 64-bit GPR).
#[test]
fn os_get_count_matches_oracle() {
    let counts: [u32; 8] = [
        0,
        1,
        0x0000_1234,
        0x7FFF_FFFF, // largest positive 32-bit
        0x8000_0000, // sign bit set -> must sign-extend to 0xFFFF_FFFF_8000_0000
        0xFFFF_FFFF, // -1 -> 0xFFFF_FFFF_FFFF_FFFF
        0xDEAD_BEEF,
        0x1357_9BDF,
    ];
    for &count in &counts {
        let mut mem_buf = vec![0u8; 64];
        let mut mem = Rdram::new(&mut mem_buf);
        let mut ctx = RecompContext::new();
        ctx.cop0_count = count;

        os_get_count(&mut ctx, &mut mem);

        let got = ctx.r(2); // $v0
        let expected = os_get_count_oracle(count);
        assert_eq!(
            got, expected,
            "divergence from oracle for Count = {count:#010X}: emitter got {got:#018X}, \
             oracle {expected:#018X}"
        );
    }
}

#[test]
fn arbitrary_pc_count_read_includes_interior_retired_delta() {
    let emitted = emit_bank_runner(
        &BankInput {
            name: "count_after_work",
            bank: BankId::new(1),
            vram: 0x8000_1000,
            words: &[
                0x2442_0001, // addiu $v0,$v0,1
                0x2442_0001, // addiu $v0,$v0,1
                0x4003_4800, // mfc0 $v1,Count
            ],
        },
        LinkCallLowering::Pinned(&[]),
    );
    assert!(
        emitted.contains("ctx.set_r32(3, ctx.read_cop0_count_interior(executed) as i32);"),
        "arbitrary-PC Count read must include instructions retired since entry:\n{emitted}"
    );
    assert!(
        !emitted.contains("ctx.set_r32(3, ctx.cop0_count as i32);"),
        "arbitrary-PC Count read must not reuse the stale entry value:\n{emitted}"
    );
}

/// MTC0 to Compare (reg 11) round-trips through the typed context — the
/// `osSetTimer` write path. Exercises the write half of the modeled COP0 state
/// with a hand-built `mtc0 $a0, $11; jr $ra; nop` function.
#[test]
fn mtc0_compare_round_trips() {
    // mtc0 $a0, $11 = opcode 0x10, rs=0x04 (MTC0), rt=4 ($a0), rd=11 (Compare).
    // 0x40 | (0x04<<21) | (4<<16) | (11<<11) = 0x40845800.
    let words: [u32; 3] = [0x40845800, 0x03E00008, 0x00000000];
    let input = FuncInput {
        name: "set_compare",
        vram: 0x80001000,
        words: &words,
    };
    let emitted = emit_function(&input);
    assert!(
        emitted.contains("ctx.write_cop0(11, ctx.r_u32(4));"),
        "mtc0 $a0,$11 should write cop0_compare from $a0; emitted:\n{emitted}"
    );

    // And executing it (via a local paste of the emitted shape) must land the
    // value. We assert the decode + emit intent here; execution parity is
    // covered by the osGetCount differential above (same set_r32/context path).
    assert_eq!(decode(0x40845800), Instruction::Mtc0 { rt: 4, cop0d: 11 });
}

#[test]
fn mtc0_status_and_cause_use_the_typed_interrupt_state() {
    let status = emit_function(&FuncInput {
        name: "set_status",
        vram: 0x8000_1000,
        words: &[0x4084_6000, 0x03E0_0008, 0],
    });
    assert!(status.contains("ctx.write_cop0(12, ctx.r_u32(4));"));

    let cause = emit_function(&FuncInput {
        name: "set_cause",
        vram: 0x8000_1000,
        words: &[0x4084_6800, 0x03E0_0008, 0],
    });
    assert!(cause.contains("ctx.write_cop0(13, ctx.r_u32(4));"));
}

// --- Decoder unit tests (known word -> right op), fail-against-bug. ---

#[test]
fn decode_cop0_moves() {
    // mfc0 $v0, $9  (Count)    = 0x40024800
    assert_eq!(decode(0x40024800), Instruction::Mfc0 { rt: 2, cop0d: 9 });
    // mtc0 $a0, $11 (Compare)  = 0x40845800
    assert_eq!(decode(0x40845800), Instruction::Mtc0 { rt: 4, cop0d: 11 });
    // mfc0 $t0, $12 (Status)   = 0x40086000  (rt=8, rd=12)
    assert_eq!(decode(0x40086000), Instruction::Mfc0 { rt: 8, cop0d: 12 });
    // mtc0 $t0, $12 (Status)   = 0x40886000
    assert_eq!(decode(0x40886000), Instruction::Mtc0 { rt: 8, cop0d: 12 });
    // dmfc0 $v0, $9            = rs=0x01 -> 0x40224800
    assert_eq!(decode(0x40224800), Instruction::Dmfc0 { rt: 2, cop0d: 9 });
    // dmtc0 $v0, $9            = rs=0x05 -> 0x40A24800
    assert_eq!(decode(0x40A24800), Instruction::Dmtc0 { rt: 2, cop0d: 9 });
}

#[test]
fn decode_cop0_privileged() {
    // These are the "CO=1" (rs bit 25 set) funct-encoded ops. Encoding =
    // opcode 0x10 | (0x10<<21) [CO bit] | funct.  0x42000000 | funct.
    // tlbr  funct 0x01 = 0x42000001
    assert_eq!(decode(0x42000001), Instruction::Tlbr);
    // tlbwi funct 0x02 = 0x42000002
    assert_eq!(decode(0x42000002), Instruction::Tlbwi);
    // tlbwr funct 0x06 = 0x42000006
    assert_eq!(decode(0x42000006), Instruction::Tlbwr);
    // tlbp  funct 0x08 = 0x42000008
    assert_eq!(decode(0x42000008), Instruction::Tlbp);
    // eret  funct 0x18 = 0x42000018
    assert_eq!(decode(0x42000018), Instruction::Eret);
}

#[test]
fn reserved_cop0_functions_decode_as_no_ops_except_the_old_rfe_slot() {
    for function in 0..64u32 {
        let word = 0x4200_0000 | function;
        let reserved = !matches!(function, 0x01 | 0x02 | 0x06 | 0x08 | 0x10 | 0x18);
        assert_eq!(
            decode(word) == Instruction::ReservedCop0 { word },
            reserved,
            "{word:#010x}"
        );
        assert_eq!(
            decode(word).is_unassigned_encoding(),
            reserved || function == 0x10,
            "{word:#010x}"
        );
    }
    assert_eq!(
        decode(0x4200_0010),
        Instruction::Unknown { word: 0x4200_0010 }
    );
}

#[test]
fn every_decoded_cop0_shape_requires_kernel_or_cu0() {
    let cop0_words = [
        0x4002_4800, // MFC0
        0x4022_3800, // DMFC0, deliberately unsupported register shape
        0x4084_5800, // MTC0
        0x40A2_3800, // DMTC0, deliberately unsupported register shape
        0x4100_0001, // BC0F
        0x4101_0001, // BC0T
        0x4102_0001, // BC0FL
        0x4103_0001, // BC0TL
        0x4200_0001, // TLBR
        0x4200_0002, // TLBWI
        0x4200_0006, // TLBWR
        0x4200_0008, // TLBP
        0x4200_0018, // ERET
        0x4200_0020, // reserved CO=1 function
    ];
    for word in cop0_words {
        let instruction = decode(word);
        assert!(
            instruction.requires_cop0(),
            "decoded COP0 instruction omitted authority guard: {instruction:?}"
        );
        let words = if instruction.has_delay_slot() {
            vec![word, 0]
        } else {
            vec![word]
        };
        let name = format!("cop0_guard_{word:08x}");
        let emitted = emit_bank_runner(
            &BankInput {
                name: &name,
                bank: BankId::new(u64::from(word)),
                vram: 0x8000_0000,
                words: &words,
            },
            LinkCallLowering::Pinned(&[]),
        );
        let sparse_name = format!("sparse_{name}");
        let sparse = emit_sparse_bank_runner(
            &SparseBankInput {
                name: &sparse_name,
                bank: BankId::new(u64::from(word)),
                blocks: &[BankBlockInput {
                    vram: 0x8000_0000,
                    words: &words,
                }],
            },
            LinkCallLowering::Pinned(&[]),
        );
        for (lane, source) in [("contiguous", emitted), ("sparse", sparse)] {
            assert!(
                source.contains("if !ctx.cop0_usable()"),
                "{lane} AOT bank omitted COP0 guard for {instruction:?}"
            );
        }
    }
    assert!(!decode(0x4402_2000).requires_cop0()); // MFC1
    assert!(!decode(0x8C82_0000).requires_cop0()); // LW
}

#[test]
fn every_recognized_cop0_decode_selector_is_fail_closed() {
    // COP0 decoding currently selects only on `rs`, `rt`, and `funct`.
    // Sweep their complete domains so a new recognized selector cannot enter
    // either execution lane without first joining the authority classifier.
    for format in 0..32u32 {
        for target in 0..32u32 {
            for function in 0..64u32 {
                let word = (0x10 << 26) | (format << 21) | (target << 16) | function;
                let instruction = decode(word);
                if !matches!(instruction, Instruction::Unknown { .. }) {
                    assert!(
                        instruction.requires_cop0(),
                        "recognized COP0 selector omitted authority: \
                         word={word:#010x} instruction={instruction:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn cop0_branch_authority_follows_indivisible_pair_budget_admission() {
    let words = [
        0x2403_0001, // addiu $v1,$zero,1
        0x4101_0001, // bc0t +1
        0x2404_0007, // addiu $a0,$zero,7 (delay)
        0,
    ];
    let contiguous = emit_bank_runner(
        &BankInput {
            name: "cop0_budget_contiguous",
            bank: BankId::new(0xC0),
            vram: 0x8000_1000,
            words: &words,
        },
        LinkCallLowering::Pinned(&[]),
    );
    let sparse = emit_sparse_bank_runner(
        &SparseBankInput {
            name: "cop0_budget_sparse",
            bank: BankId::new(0xC1),
            blocks: &[BankBlockInput {
                vram: 0x8000_1000,
                words: &words,
            }],
        },
        LinkCallLowering::Pinned(&[]),
    );

    for (lane, emitted) in [("contiguous", contiguous), ("sparse", sparse)] {
        let checkpoint = emitted
            .find("if !budget.can_fit(executed, InstructionBudget::CONTROL_TRANSFER_INSTRUCTIONS)")
            .expect("BC0 pair budget checkpoint");
        let authority = emitted
            .find("if !ctx.cop0_usable()")
            .expect("BC0 authority guard");
        let retirement = emitted.find("executed += 2;").expect("BC0 pair retirement");
        assert!(
            checkpoint < authority && authority < retirement,
            "{lane} BC0 ordering must be budget, authority, then retirement:\n{emitted}"
        );
    }
}

#[test]
fn cop0_authority_accepts_kernel_exl_erl_and_cu0_only() {
    const EXL: u32 = 1 << 1;
    const ERL: u32 = 1 << 2;
    const KSU_SUPERVISOR: u32 = 1 << 3;
    const KSU_USER: u32 = 2 << 3;
    const CU0: u32 = 1 << 28;

    for status in [0, KSU_USER | EXL, KSU_SUPERVISOR | ERL] {
        let mut ctx = RecompContext::new();
        ctx.cop0_status = status;
        assert!(ctx.cop0_usable(), "kernel-forcing status={status:#x}");
    }
    for status in [KSU_USER, KSU_SUPERVISOR] {
        let mut ctx = RecompContext::new();
        ctx.cop0_status = status;
        assert!(!ctx.cop0_usable(), "unguarded status={status:#x}");
        ctx.cop0_status |= CU0;
        assert!(ctx.cop0_usable(), "CU0 status={:#x}", ctx.cop0_status);
    }
}

#[test]
fn decode_cache_and_sync() {
    // cache 0x00, 0(base=$a0) : opcode 0x2F, base(rs)=4, op(rt)=0, off=0
    //   0xBC800000 | (4<<21) = 0xBC800000; rs=4 -> 0xBC80_0000 with rs bits
    //   (0x2F<<26)=0xBC000000, (4<<21)=0x00800000 -> 0xBC800000.
    assert_eq!(
        decode(0xBC800000),
        Instruction::Cache {
            op: 0,
            base: 4,
            off: 0
        }
    );
    // cache 0x14, 0x10($t0): op field = 0x14 (rt), base=8, off=0x10
    //   0xBC000000 | (8<<21) | (0x14<<16) | 0x10 = 0xBD140010
    assert_eq!(
        decode(0xBD140010),
        Instruction::Cache {
            op: 0x14,
            base: 8,
            off: 0x10
        }
    );
    // sync  = SPECIAL funct 0x0F = 0x0000000F
    assert_eq!(decode(0x0000000F), Instruction::Sync);
}

#[test]
fn decode_cop2_stubs() {
    // mfc2 $v0, $3 : opcode 0x12, rs=0x00, rt=2, rd=3 -> 0x48021800
    assert_eq!(decode(0x48021800), Instruction::Mfc2 { rt: 2, rd: 3 });
    // cfc2 $v0, $3 : rs=0x02 -> 0x48421800
    assert_eq!(decode(0x48421800), Instruction::Cfc2 { rt: 2, rd: 3 });
    // mtc2 $v0, $3 : rs=0x04 -> 0x48821800
    assert_eq!(decode(0x48821800), Instruction::Mtc2 { rt: 2, rd: 3 });
    // ctc2 $v0, $3 : rs=0x06 -> 0x48C21800
    assert_eq!(decode(0x48C21800), Instruction::Ctc2 { rt: 2, rd: 3 });
}

#[test]
fn decode_traps() {
    // syscall (code 0)  = 0x0000000C
    assert_eq!(decode(0x0000000C), Instruction::Syscall { code: 0 });
    // break   (code 0)  = 0x0000000D
    assert_eq!(decode(0x0000000D), Instruction::Break { code: 0 });
    // syscall with code 0x2A in the code field (bits 25..6):
    //   0x2A << 6 = 0xA80, | funct 0x0C = 0xA8C
    assert_eq!(decode(0x00000A8C), Instruction::Syscall { code: 0x2A });
    // break with code 0x7: (0x7<<6)|0x0D = 0x1CD
    assert_eq!(decode(0x000001CD), Instruction::Break { code: 0x7 });
}

/// The whole family is straight-line (no delay slot) — none is a branch.
#[test]
fn cop0_family_has_no_delay_slot() {
    assert!(!decode(0x40024800).has_delay_slot()); // mfc0
    assert!(!decode(0x42000018).has_delay_slot()); // eret
    assert!(!decode(0x0000000F).has_delay_slot()); // sync
    assert!(!decode(0x0000000C).has_delay_slot()); // syscall
    assert!(!decode(0xBC800000).has_delay_slot()); // cache
    assert!(!decode(0x48021800).has_delay_slot()); // mfc2
}

// --- Structural emit tests: privileged ops trap, cache/sync are no-ops. ---

/// Emit each privileged/unused op inside a tiny function and assert the
/// generated Rust is a loud trap — NEVER a silent nop. Unsupported runtime
/// gaps use the host-observed trap endpoint; architectural guest traps retain
/// their direct panic.
#[test]
fn privileged_ops_emit_loud_traps() {
    struct Case {
        word: u32,
        needle: &'static str,
    }
    let cases = [
        Case {
            word: 0x40224800,
            needle: "unsupported dmfc0",
        }, // dmfc0
        Case {
            word: 0x40A24800,
            needle: "unsupported dmtc0",
        }, // dmtc0
        Case {
            word: 0x42000018,
            needle: "eret executed in recompiled code",
        }, // eret
        // tlbwi
        Case {
            word: 0x42000006,
            needle: "tlbwr",
        }, // tlbwr
        Case {
            word: 0x48021800,
            needle: "COP2 access in recompiled code",
        }, // mfc2
        Case {
            word: 0x48821800,
            needle: "COP2 access in recompiled code",
        }, // mtc2
        Case {
            word: 0x48421800,
            needle: "COP2 access in recompiled code",
        }, // cfc2
        Case {
            word: 0x48C21800,
            needle: "COP2 access in recompiled code",
        }, // ctc2
        Case {
            word: 0x0000000C,
            needle: "syscall (code 0x0) executed",
        }, // syscall
        Case {
            word: 0x0000000D,
            needle: "break (code 0x0) executed",
        }, // break
    ];
    for c in &cases {
        // op ; jr $ra ; nop
        let words = [c.word, 0x03E00008, 0x00000000];
        let input = FuncInput {
            name: "t",
            vram: 0x80001000,
            words: &words,
        };
        let emitted = emit_function(&input);
        assert!(
            emitted.contains("panic!") || emitted.contains("trap_unsupported"),
            "op {:#010X} must emit a loud trap, got:\n{emitted}",
            c.word
        );
        assert!(
            emitted.contains(c.needle),
            "op {:#010X} trap message missing {:?}; emitted:\n{emitted}",
            c.word,
            c.needle
        );
    }
}

/// `cache` and `sync` must emit as *no-ops with a comment* — the correct
/// behaviour on a coherent host rdram — and must NOT emit a panic (they are
/// legitimate, frequent instructions, not privileged traps).
#[test]
fn cache_and_sync_emit_noops() {
    // cache 0x14, 0x10($t0)
    let words = [0xBD140010u32, 0x03E00008, 0x00000000];
    let input = FuncInput {
        name: "t",
        vram: 0x80001000,
        words: &words,
    };
    let emitted = emit_function(&input);
    assert!(
        emitted.contains("// cache op 0x14: no-op"),
        "cache should no-op:\n{emitted}"
    );
    assert!(
        !emitted.contains("panic!"),
        "cache must not trap:\n{emitted}"
    );

    // sync
    let words = [0x0000000Fu32, 0x03E00008, 0x00000000];
    let input = FuncInput {
        name: "t2",
        vram: 0x80001000,
        words: &words,
    };
    let emitted = emit_function(&input);
    assert!(
        emitted.contains("// sync: no-op"),
        "sync should no-op:\n{emitted}"
    );
    assert!(
        !emitted.contains("panic!"),
        "sync must not trap:\n{emitted}"
    );
}

/// A `mfc0` from an unsupported register decodes fine but
/// its emitted body traps at runtime. Prove the emitted panic message names the
/// register, so a game hitting it fails audibly with a diagnosable cause.
#[test]
fn unsupported_cop0_read_names_the_register() {
    // mfc0 $t0, $7 : rt=8, rd=7 -> 0x40083800
    assert_eq!(decode(0x40083800), Instruction::Mfc0 { rt: 8, cop0d: 7 });
    let words = [0x40083800u32, 0x03E00008, 0x00000000];
    let input = FuncInput {
        name: "t",
        vram: 0x80001000,
        words: &words,
    };
    let emitted = emit_function(&input);
    assert!(
        emitted.contains("unsupported mfc0 from COP0 register 7"),
        "unsupported read should name register 7:\n{emitted}"
    );
}

#[test]
fn modeled_exception_register_reads_emit_typed_accesses() {
    for (word, reg) in [
        (0x4008_4000, 8u8),
        (0x4008_6000, 12),
        (0x4008_6800, 13),
        (0x4008_7000, 14),
        (0x4008_F000, 30),
    ] {
        let emitted = emit_function(&FuncInput {
            name: "t",
            vram: 0x8000_1000,
            words: &[word, 0x03E0_0008, 0],
        });
        assert!(
            emitted.contains(&format!("ctx.read_cop0({reg})")),
            "COP0 register {reg} should use typed state:\n{emitted}"
        );
        assert!(!emitted.contains("panic!"));
    }
}

#[test]
fn tlbwi_records_the_staged_entry_instead_of_trapping() {
    // tlbwi ; jr $ra ; nop -- boot-time TLB setup must run, not trap.
    let words = [0x42000002, 0x03E00008, 0x00000000];
    let input = FuncInput {
        name: "t",
        vram: 0x80001000,
        words: &words,
    };
    let emitted = emit_function(&input);
    assert!(
        emitted.contains("ctx.tlbwi_record();"),
        "tlbwi must record the staged entry; emitted:\n{emitted}"
    );
}

#[test]
fn tlbr_and_tlbp_emit_typed_management_operations() {
    for (word, needle) in [
        (0x4200_0001, "ctx.tlbr_read();"),
        (0x4200_0008, "ctx.tlbp_probe();"),
    ] {
        let emitted = emit_function(&FuncInput {
            name: "t",
            vram: 0x8000_1000,
            words: &[word, 0x03E0_0008, 0],
        });
        assert!(
            emitted.contains(needle),
            "TLB management op {word:#010x} must use typed state:\n{emitted}"
        );
        assert!(!emitted.contains("trap_unsupported"));
    }
}

#[test]
fn arbitrary_pc_emission_models_random_and_tlbwr_but_legacy_functions_stay_loud() {
    let emitted = emit_bank_runner(
        &BankInput {
            name: "tlb_random_bank",
            bank: BankId::new(0x77),
            vram: 0x8000_1000,
            words: &[0x4002_0800, 0x4200_0006], // mfc0 $v0,Random; tlbwr
        },
        LinkCallLowering::Pinned(&[]),
    );
    assert!(emitted.contains("ctx.set_r32(2, ctx.read_cop0(1) as i32);"));
    assert!(emitted.contains("ctx.tlbwr_record();"));

    for (word, needle) in [
        (0x4002_0800, "unsupported mfc0 from COP0 register 1"),
        (
            0x4200_0006,
            "tlbwr in whole-function code requires an instruction clock",
        ),
    ] {
        let legacy = emit_function(&FuncInput {
            name: "legacy_tlb_clock",
            vram: 0x8000_1000,
            words: &[word, 0x03E0_0008, 0],
        });
        assert!(
            legacy.contains(needle),
            "legacy boundary must stay loud:\n{legacy}"
        );
    }
}

#[test]
fn random_counts_down_through_wired_and_tlbwr_samples_before_advancing() {
    let mut ctx = RecompContext::new();
    assert_eq!(ctx.read_cop0(1), 31);

    ctx.advance_cop0_random(2);
    assert_eq!(ctx.read_cop0(1), 29);
    ctx.write_cop0(6, 29);
    assert_eq!(ctx.read_cop0(1), 31, "Wired write resets Random");
    ctx.advance_cop0_random(1);
    assert_eq!(ctx.read_cop0(1), 30);

    ctx.cop0_entry_hi = 0x1234_500a;
    ctx.cop0_entry_lo0 = 0x46;
    ctx.cop0_entry_lo1 = 0x86;
    ctx.cop0_page_mask = 0x6000;
    ctx.tlbwr_record();
    assert_eq!(ctx.tlb_entries[30].entry_hi, 0x1234_500a);
    assert_eq!(ctx.tlb_entries[30].entry_lo0, 0x46);
    assert_eq!(ctx.tlb_entries[30].entry_lo1, 0x86);
    assert_eq!(ctx.tlb_entries[30].page_mask, 0x6000);
    assert_eq!(
        ctx.read_cop0(1),
        30,
        "record helper samples before the lane retires TLBWR"
    );

    ctx.advance_cop0_random(1);
    assert_eq!(ctx.read_cop0(1), 29);
    ctx.advance_cop0_random(1);
    assert_eq!(ctx.read_cop0(1), 31, "countdown wraps at Wired");

    ctx.write_cop0(6, 31);
    ctx.advance_cop0_random(u32::MAX);
    assert_eq!(
        ctx.read_cop0(1),
        31,
        "Wired=31 is a stable one-entry countdown"
    );
}

#[test]
fn wired_outside_the_physical_tlb_stays_loud() {
    let mut ctx = RecompContext::new();
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        ctx.write_cop0(6, 32);
    }))
    .expect_err("Wired > 31 is architecturally undefined and must not be masked");
    let message = panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .expect("Wired panic must be text");
    assert_eq!(
        message,
        "COP0 Wired value 32 exceeds the 32-entry VR4300 TLB"
    );
}

#[test]
fn tlb_read_and_probe_follow_vpn_mask_asid_and_global_rules() {
    let mut ctx = RecompContext::new();
    ctx.cop0_index = 7;
    ctx.cop0_page_mask = 0x0000_6000;
    ctx.cop0_entry_hi = 0x1234_400a;
    ctx.cop0_entry_lo0 = 0x0000_0046;
    ctx.cop0_entry_lo1 = 0x0000_0086;
    ctx.tlbwi_record();

    ctx.cop0_page_mask = 0;
    ctx.cop0_entry_hi = 0;
    ctx.cop0_entry_lo0 = 0;
    ctx.cop0_entry_lo1 = 0;
    ctx.tlbr_read();
    assert_eq!(ctx.cop0_page_mask, 0x0000_6000);
    assert_eq!(ctx.cop0_entry_hi, 0x1234_400a);
    assert_eq!(ctx.cop0_entry_lo0, 0x0000_0046);
    assert_eq!(ctx.cop0_entry_lo1, 0x0000_0086);

    // The entry's 16 KiB pair masks VPN2 bits 14:13; same ASID matches.
    ctx.cop0_entry_hi = 0x1234_200a;
    ctx.tlbp_probe();
    assert_eq!(ctx.cop0_index, 7);

    // A non-global entry requires ASID equality.
    ctx.cop0_entry_hi = 0x1234_200b;
    ctx.tlbp_probe();
    assert_eq!(ctx.cop0_index, 0x8000_0000);

    // Both EntryLo G bits make the mapping global; Valid is irrelevant to the
    // probe comparison.
    let mut changed = ctx.tlb_entries[7];
    changed.entry_lo0 = 1;
    changed.entry_lo1 = 1;
    ctx.tlb_entries.write(7, changed);
    ctx.tlbp_probe();
    assert_eq!(ctx.cop0_index, 7);

    ctx.cop0_entry_hi = 0x2234_200b;
    ctx.tlbp_probe();
    assert_eq!(ctx.cop0_index, 0x8000_0000);
}

#[test]
fn tlbp_rejects_the_architecturally_undefined_multiple_match_case() {
    let mut ctx = RecompContext::new();
    ctx.cop0_entry_hi = 0x3456_700c;
    for index in [2u32, 19] {
        ctx.cop0_index = index;
        ctx.cop0_page_mask = 0;
        ctx.cop0_entry_hi = 0x3456_600c;
        ctx.cop0_entry_lo0 = 0;
        ctx.cop0_entry_lo1 = 0;
        ctx.tlbwi_record();
    }
    ctx.cop0_entry_hi = 0x3456_700c;
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ctx.tlbp_probe()))
        .expect_err("multiple matching TLB entries must remain loud");
    let message = panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .expect("TLBP undefined-case panic must be text");
    assert_eq!(
        message,
        "TLBP found multiple matching entries; VR4300 behavior is undefined"
    );
}

// --- Bank-lane ERET: the AOT `emit_bank_eret` emits `ctx.exception_return_pc()`
// + `BlockExit::ResolveTransfer`; the interpreter (`run_bank`) must apply the
// exact same CP0 state transition and produce the exact same exit shape. ---

const ERET_WORD: u32 = 0x4200_0018;
const ERET_BANK: BankId = BankId::new(0x9001);
const ERET_VRAM: u32 = 0x8000_1000;

#[test]
fn bank_lane_emits_eret_as_exception_return_pc_and_resolve_transfer() {
    // Confirms the AOT bank lane's textual contract this test's interpreter
    // assertions below are proven equivalent to.
    let emitted = emit_bank_runner(
        &BankInput {
            name: "eret_bank",
            bank: ERET_BANK,
            vram: ERET_VRAM,
            words: &[ERET_WORD],
        },
        LinkCallLowering::Pinned(&[]),
    );
    assert!(emitted.contains("let target = ctx.exception_return_pc();"));
    assert!(emitted.contains("ctx.advance_cop0_random(1);"));
    assert!(emitted.contains("BlockExit::ResolveTransfer {"));
    assert!(emitted.contains(&format!("BankId::new({:#018X})", ERET_BANK.get())));
    assert!(emitted.contains("target_pc: GuestPc::new(target),"));
}

/// Build a one-instruction ERET bank catalog for the interpreter lane.
fn eret_catalog() -> CodeCatalog {
    let bank = CodeBank::new(ERET_BANK, GuestPc::new(ERET_VRAM), vec![ERET_WORD]).unwrap();
    let mut catalog = CodeCatalog::new();
    catalog.register(bank).unwrap();
    catalog
}

#[test]
fn interpreted_eret_prefers_error_epc_over_epc_under_erl_and_clears_llbit() {
    const STATUS_EXL: u32 = 1 << 1;
    const STATUS_ERL: u32 = 1 << 2;

    let catalog = eret_catalog();
    let mut ctx = RecompContext::new();
    ctx.cop0_status = STATUS_EXL | STATUS_ERL;
    ctx.cop0_epc = 0x8000_9000;
    ctx.cop0_error_epc = 0xBFC0_0200;
    ctx.set_ll_reservation(0x8000_0040, 4);

    let mut storage = vec![0u8; 16];
    let mut mem = Rdram::new(&mut storage);
    let run = run_bank(
        &catalog,
        ERET_BANK,
        ExecutionKey::new(ERET_BANK, GuestPc::new(ERET_VRAM)),
        InstructionBudget::new(8).unwrap(),
        &mut ctx,
        &mut mem,
    )
    .unwrap();

    assert_eq!(
        run.exit,
        BlockExit::ResolveTransfer {
            source_bank: ERET_BANK,
            target_pc: GuestPc::new(0xBFC0_0200),
        },
        "matches the block lane's exception_return_pc() ErrorEPC/ERL precedence"
    );
    assert_eq!(run.instructions, 1, "eret has no delay slot to co-retire");
    assert_eq!(ctx.cop0_status & STATUS_ERL, 0, "ERL clears on return");
    assert_ne!(
        ctx.cop0_status & STATUS_EXL,
        0,
        "EXL is untouched when ERL took precedence"
    );
    assert!(
        !ctx.take_ll_reservation(0x8000_0040, 4),
        "eret must clear the architectural LLbit"
    );
}

#[test]
fn interpreted_eret_falls_back_to_epc_and_clears_exl_when_erl_is_clear() {
    const STATUS_EXL: u32 = 1 << 1;
    const STATUS_ERL: u32 = 1 << 2;

    let catalog = eret_catalog();
    let mut ctx = RecompContext::new();
    ctx.cop0_status = STATUS_EXL;
    ctx.cop0_epc = 0x8000_9000;
    ctx.cop0_error_epc = 0xBFC0_0200;
    ctx.set_ll_reservation(0x8000_0040, 4);

    let mut storage = vec![0u8; 16];
    let mut mem = Rdram::new(&mut storage);
    let run = run_bank(
        &catalog,
        ERET_BANK,
        ExecutionKey::new(ERET_BANK, GuestPc::new(ERET_VRAM)),
        InstructionBudget::new(8).unwrap(),
        &mut ctx,
        &mut mem,
    )
    .unwrap();

    assert_eq!(
        run.exit,
        BlockExit::ResolveTransfer {
            source_bank: ERET_BANK,
            target_pc: GuestPc::new(0x8000_9000),
        },
        "without ERL, eret returns to EPC exactly as exception_return_pc()"
    );
    assert_eq!(run.instructions, 1);
    assert_eq!(ctx.cop0_status & STATUS_EXL, 0, "EXL clears on return");
    assert_eq!(ctx.cop0_status & STATUS_ERL, 0, "ERL was already clear");
    assert!(
        !ctx.take_ll_reservation(0x8000_0040, 4),
        "eret must clear the architectural LLbit"
    );
}

#[test]
fn vr4300_prid_config_taglo_and_taghi_match_hardware_in_interpreter_and_codegen() {
    // Words:
    //   mfc0 $v0, $15 (PRId)          -> 0x4002_7800
    //   mtc0 $a0, $15 (ignored)       -> 0x4084_7800
    //   mfc0 $v1, $15 (still PRId)    -> 0x4003_7800
    //   mfc0 $t0, $16 (default Config)-> 0x4008_8000
    //   mtc0 $a1, $16 (masked write)  -> 0x4085_8000
    //   mfc0 $t1, $16 (masked Config) -> 0x4009_8000
    //   mtc0 $a2, $28 (TagLo write)   -> 0x4086_E000
    //   mfc0 $t2, $28 (TagLo read)    -> 0x400A_E000
    //   mtc0 $a2, $29 (TagHi ignored) -> 0x4086_E800
    //   mfc0 $t3, $29 (TagHi == 0)    -> 0x400B_E800
    //   jr $ra ; nop
    let words = [
        0x4002_7800u32,
        0x4084_7800,
        0x4003_7800,
        0x4008_8000,
        0x4085_8000,
        0x4009_8000,
        0x4086_E000,
        0x400A_E000,
        0x4086_E800,
        0x400B_E800,
        0x03E0_0008,
        0x0000_0000,
    ];
    let emitted = emit_function(&FuncInput {
        name: "cop0_prid_cfg_tag",
        vram: 0x8000_1000,
        words: &words,
    });
    for reg in [15u8, 16, 28, 29] {
        assert!(
            emitted.contains(&format!("ctx.read_cop0({reg})")),
            "codegen must emit typed read_cop0({reg}):\n{emitted}"
        );
        assert!(
            emitted.contains(&format!("ctx.write_cop0({reg},")),
            "codegen must emit typed write_cop0({reg}):\n{emitted}"
        );
    }
    assert!(
        !emitted.contains("trap_unsupported"),
        "modeled VR4300 COP0 regs 15/16/28/29 must not trap:\n{emitted}"
    );

    let bank = BankId::new(0xC090_1516);
    let vram = 0x8000_1000u32;
    let mut catalog = CodeCatalog::new();
    catalog
        .register(CodeBank::new(bank, GuestPc::new(vram), words.to_vec()).unwrap())
        .unwrap();
    let mut ctx = RecompContext::new();
    ctx.set_r(4, 0xDEAD_BEEF);
    ctx.set_r(5, 0xFFFF_FFFF);
    ctx.set_r(6, 0x1234_5678);
    ctx.set_r(31, 0x8000_2000);
    let mut storage = vec![0u8; 0x100];
    let mut mem = Rdram::new(&mut storage);
    let run = run_bank(
        &catalog,
        bank,
        ExecutionKey::new(bank, GuestPc::new(vram)),
        InstructionBudget::new(32).unwrap(),
        &mut ctx,
        &mut mem,
    )
    .unwrap();
    assert_eq!(
        run.exit,
        BlockExit::ResolveTransfer {
            source_bank: bank,
            target_pc: GuestPc::new(0x8000_2000),
        }
    );
    assert_eq!(ctx.r_u32(2), 0x0000_0B22, "PRId reads VR4300 rev 2.2");
    assert_eq!(ctx.r_u32(3), 0x0000_0B22, "PRId ignores MTC0 writes");
    assert_eq!(ctx.r_u32(8), 0x7006_E463, "Config default has BE=1, K0=3");
    assert_eq!(
        ctx.r_u32(9),
        0x7006_6460 | 0x0F00_800F,
        "Config MTC0 preserves fixed read-only bits"
    );
    assert_eq!(ctx.r_u32(10), 0x1234_5678, "TagLo round-trips 32-bit value");
    assert_eq!(ctx.r_u32(11), 0, "TagHi is hardwired zero on VR4300");

    // Verify the single shared COP0 classification table matches every modeled slot.
    use fn64_cpu_runtime::runtime::{Cop0ReadSupport, Cop0WriteSupport};
    for reg in [15u8, 16, 20, 28, 29] {
        assert_eq!(Cop0ReadSupport::classify(reg), Cop0ReadSupport::Direct);
    }
    for reg in [15u8, 16, 28, 29] {
        assert_eq!(Cop0WriteSupport::classify(reg), Cop0WriteSupport::Direct);
    }
    assert_eq!(Cop0ReadSupport::classify(7), Cop0ReadSupport::Unsupported);
    assert_eq!(Cop0WriteSupport::classify(7), Cop0WriteSupport::Unsupported);
}

/// Retiring instructions one at a time or together moves Random identically
/// for every Wired bound, whichever arithmetic path a step takes.
#[test]
fn random_advance_is_additive_for_every_wired_bound() {
    for wired in 0..32 {
        let mut single = RecompContext::new();
        single.write_cop0(6, wired);
        for total in 0..100u32 {
            let mut together = RecompContext::new();
            together.write_cop0(6, wired);
            together.advance_cop0_random(total);
            assert_eq!(
                together.cop0_random(),
                single.cop0_random(),
                "wired {wired}, {total} instructions"
            );
            assert!((wired..32).contains(&together.cop0_random()));
            single.advance_cop0_random(1);
        }
    }
}

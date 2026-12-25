use fn64_cpu_runtime::{cpi::TransferPolicy, BankId};
use fn64_cpu_runtime_codegen::{
    emit::TurnClock, BankBlockInput, DenseBankShardInput, LinkCallLowering, SparseBankInput,
    TurnBank, TurnBlock,
};
use std::{env, fmt::Write, fs, path::PathBuf};

#[path = "exact.rs"]
mod exact;
#[allow(dead_code)]
#[path = "random.rs"]
mod random;

const START: u32 = 0x8000_2000;
const BANK: BankId = BankId::new(0xb007);

// Synthetic dependency positions. No captured instructions or memory.
fn slip() -> Vec<u32> {
    let mut words = vec![0; 55];
    words[2] = 0x8fa8_0000; // lw t0,0(sp)
    words[3] = 0x0108_4821; // addu t1,t0,t0
    words[16] = 0x4080_6000; // mtc0 zero,Status
    words[46..].copy_from_slice(&[
        0xdfaa_0000,
        0x0140_0013, // ld t2,0(sp) / mtlo t2
        0xdfab_0008,
        0x0160_0011, // ld t3,8(sp) / mthi t3
        0x8fac_0000,
        0x408c_7000, // lw t4,0(sp) / mtc0 t4,EPC
        0x8fad_0008,
        0x11a0_0001,
        0, // lw t5,8(sp) / beq t5,zero,+1 / nop
    ]);
    words.extend([0x1000_0001, 0]); // guard pair beyond the observation window
    words
}

/// Write Compare t0 ahead of the Count just read, late in a slice, then poll
/// Cause. The write is in the read's block, in the slot of the branch behind it,
/// or in a second block together with the read.
fn compare_writes() -> [(&'static str, Vec<u32>); 3] {
    const MFC0_T1_COUNT: u32 = 0x4009_4800;
    const ADDU_T1_T0: u32 = 0x0128_4821;
    const MTC0_T1_COMPARE: u32 = 0x4089_5800;
    const B_NEXT: u32 = 0x1000_0001;
    const POLL: [u32; 4] = [0x400a_6800, 0x256b_0001, 0x1000_fffd, 0]; // mfc0 t2,Cause / addiu t3,1 / b
    let after = |code: &[u32]| [&[0; 40][..], code, &POLL].concat();
    [
        (
            "compare",
            after(&[MFC0_T1_COUNT, ADDU_T1_T0, MTC0_T1_COMPARE]),
        ),
        (
            "compare_in_slot",
            after(&[MFC0_T1_COUNT, ADDU_T1_T0, B_NEXT, MTC0_T1_COMPARE]),
        ),
        (
            "compare_second_block",
            after(&[B_NEXT, 0, MFC0_T1_COUNT, ADDU_T1_T0, MTC0_T1_COMPARE]),
        ),
    ]
}

// Only the synthetic oracle dispatches between clocks at run time. Each arm
// contains a real runner with a single clock baked into its turn macros.
fn variants(out: &mut String, name: &str, emit: impl Fn(TurnClock) -> String) {
    writeln!(out, "pub fn {name}(entry: ExecutionKey, budget: InstructionBudget, ctx: &mut RecompContext, mem: &mut Rdram) -> BlockRun {{").unwrap();
    out.push_str("use fn64_cpu_runtime::cpi::{transfer_policy, TransferPolicy::*};\nmatch transfer_policy() {\n");
    for policy in [
        None,
        Some(TransferPolicy::Carry),
        Some(TransferPolicy::Clear),
    ] {
        writeln!(out, "{policy:?} => {{").unwrap();
        out.push_str(&emit(TurnClock::fixture(policy)));
        writeln!(out, "{name}(entry, budget, ctx, mem) }}").unwrap();
    }
    out.push_str("}\n}\n");
}

fn resident(out: &mut String, name: &str, words: &[u32]) {
    resident_at(out, name, words, START);
}

fn resident_at(out: &mut String, name: &str, words: &[u32], start: u32) {
    writeln!(
        out,
        "pub const {}: &[u32] = &{words:?};",
        name.to_uppercase()
    )
    .unwrap();
    variants(out, name, |clock| dense_source(clock, name, words, start));
}

fn dense_source(clock: TurnClock, name: &str, words: &[u32], start: u32) -> String {
    let end = start + words.len() as u32 * 4;
    clock
        .dense(
            &DenseBankShardInput {
                name,
                bank: BANK,
                image_vram_start: start,
                image_vram_end: end,
                artifact_vram_start: start,
                artifact_vram_end: end,
                shard_vram_start: start,
                words,
                delay_lookahead: None,
                verify_live_words: true,
            },
            LinkCallLowering::RuntimeResolved,
        )
        .unwrap()
}

fn emit(out: &mut String, name: &str, words: &[u32]) {
    emit_at(out, name, words, START);
}

fn emit_at(out: &mut String, name: &str, words: &[u32], start: u32) {
    resident_at(out, name, words, start);
    let fixed = format!("{name}_fixed");
    variants(out, &fixed, |clock| {
        fixed_source(clock, &fixed, words, start)
    });
}

fn fixed_source(clock: TurnClock, name: &str, words: &[u32], start: u32) -> String {
    let calls = LinkCallLowering::RuntimeResolved;
    let end = start + words.len() as u32 * 4;
    let block = TurnBlock {
        start_va: start,
        words,
        next_word: None,
        code_follows: false,
    };
    let bank = TurnBank {
        bank: BANK,
        extent: start..end,
        calls,
    };
    let mut shards = block
        .emit_for_clock(clock, &bank, 128, |_| name.to_owned())
        .unwrap();
    assert_eq!(shards.len(), 1);
    shards.remove(0).source
}

fn sparse(out: &mut String, name: &str, words: &[u32]) {
    sparse_at(out, name, words, START);
}

fn sparse_at(out: &mut String, name: &str, words: &[u32], start: u32) {
    let blocks = [BankBlockInput { vram: start, words }];
    variants(out, name, |clock| sparse_source(clock, name, &blocks));
}

fn sparse_source(clock: TurnClock, name: &str, blocks: &[BankBlockInput]) -> String {
    let bank = SparseBankInput {
        name,
        bank: BANK,
        blocks,
        verify_live_words: true,
    };
    clock.sparse(&bank, LinkCallLowering::RuntimeResolved)
}

/// Random programs, in the three shapes of a native bank and only on the issue
/// clock. The sparse one has a gap.
fn random_banks(out: &mut String) {
    let clock = TurnClock::fixture(Some(TransferPolicy::Carry));
    let mut table = String::new();
    // Some of them hold SYSCALL or BREAK.
    out.push_str("#[allow(unreachable_code)]\nmod random_banks { use super::*;\n");
    for seed in 0..random::BANKS {
        let name = |shape: &str| format!("random_{seed}_{shape}");
        let program = random::random(seed);
        let words = &program.words[..random::NATIVE_WORDS];
        out.push_str(&dense_source(clock, &name("dense"), words, program.at));
        out.push_str(&fixed_source(clock, &name("fixed"), words, program.at));
        let blocks = [0..30, 34..random::NATIVE_WORDS].map(|part| BankBlockInput {
            vram: program.at + 4 * part.start as u32,
            words: &program.words[part],
        });
        out.push_str(&sparse_source(clock, &name("sparse"), &blocks));
        let shapes = ["dense", "sparse", "fixed"].map(name).join(", ");
        writeln!(table, "[{shapes}],").unwrap();
    }
    writeln!(out, "/// Dense, sparse, fixed turns, by seed.").unwrap();
    writeln!(
        out,
        "pub const RANDOM: &[[GeneratedBankFn; 3]] = &[{table}];"
    )
    .unwrap();
    out.push_str("}\npub use random_banks::RANDOM;\n");
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=exact.rs");
    println!("cargo:rerun-if-changed=random.rs");
    let mut out = String::new();
    let cu1 = [0x4501_0001, 0, 0x03e0_0008, 0]; // bc1t +1 / nop / jr ra / nop
    emit(&mut out, "cu1", &cu1);
    sparse(&mut out, "cu1_sparse", &cu1);
    exact::emit_all(&mut out);
    random_banks(&mut out);
    let slip = slip();
    emit(&mut out, "slip", &slip);
    sparse(&mut out, "slip_sparse", &slip);
    // b +1 / lw t0,0(sp) / addu t1,t0,t0 / guard
    let pair = [0x1000_0001, 0x8fa8_0000, 0x0108_4821, 0x1000_0001, 0];
    emit(&mut out, "pair", &pair);
    sparse(&mut out, "pair_sparse", &pair);
    // sw t0,0(t0) / mfc0 t1,Count / padding / guard pair
    emit(
        &mut out,
        "store",
        &[0xad08_0000, 0x4009_4800, 0, 0, 0, 0x1000_0001, 0],
    );
    // Each Count destination survives to the end, including across arbitrary
    // checkpoints. The EPC write forces a dynamic turn end without a deadline.
    let mut probes = vec![0x4080_7000];
    probes.extend((1..=24).map(|rt| 0x4000_4800 | rt << 16));
    probes.extend([0x1000_0001, 0]);
    emit(&mut out, "probes", &probes);
    // MTC0 Count followed by two samples, and a Compare write at cycle
    // four including the harness entry. The last pair guards the probe.
    let set_count = [0, 0x4088_4800, 0x4009_4800, 0, 0x400a_4800, 0x1000_0001, 0];
    emit(&mut out, "set_count", &set_count);
    sparse(&mut out, "set_count_sparse", &set_count);
    // MTC0 Count followed by a multiply-read interlock and enough NOPs to span
    // cold I-cache lines, testing that post-write stalls stay out of the write's
    // offset across dense, fixed-turn, sparse, and dynamic lanes.
    let mut set_count_post_stalls = vec![0, 0x4088_4800, 0x0000_0018, 0x0000_5812, 0x4009_4800];
    set_count_post_stalls.extend([0; 14]);
    set_count_post_stalls.extend([0x400a_4800, 0x1000_0001, 0]);
    emit(&mut out, "set_count_post_stalls", &set_count_post_stalls);
    sparse(
        &mut out,
        "set_count_post_stalls_sparse",
        &set_count_post_stalls,
    );
    // CACHE fetches its line and invalidates it, so MTC0 Count behind it in the
    // same line is fetched once more.
    let set_count_after_cache = [
        0x3c0b_8000, 0xbd60_2000, 0x4088_4800, 0x4009_4800, 0, 0x400a_4800, 0x1000_0001, 0,
    ];
    emit(&mut out, "set_count_after_cache", &set_count_after_cache);
    sparse(&mut out, "set_count_after_cache_sparse", &set_count_after_cache);
    let ack = [0, 0, 0x4088_5800, 0x4009_4800, 0, 0x1000_0001, 0];
    emit(&mut out, "ack", &ack);
    sparse(&mut out, "ack_sparse", &ack);
    let set_slot = [0x1000_0001, 0x4088_4800, 0x4009_4800, 0, 0x1000_0001, 0];
    resident(&mut out, "set_slot", &set_slot);
    sparse(&mut out, "set_slot_sparse", &set_slot);
    let mut ack_slot = set_slot;
    ack_slot[1] = 0x4088_5800; // mtc0 t0,Compare
    resident(&mut out, "ack_slot", &ack_slot);
    sparse(&mut out, "ack_slot_sparse", &ack_slot);
    let fault_slot = [0x0100_0008, 0x4080_4800]; // jr t0 / mtc0 zero,Count
    resident(&mut out, "fault_slot", &fault_slot);
    sparse(&mut out, "fault_slot_sparse", &fault_slot);
    // Hit invalidate I at 0(sp), on a separate warm line.
    let cache = [0xbfb0_0000, 0, 0x1000_0001, 0];
    emit(&mut out, "invalidate", &cache);
    sparse(&mut out, "invalidate_sparse", &cache);
    // Taken beq and annulled bnel. Fixed turns leave CACHE slots dynamic.
    let slots = [0x1000_0001, cache[0], 0x5400_0001, cache[0], 0x1000_0001, 0];
    resident(&mut out, "slots", &slots);
    sparse(&mut out, "slots_sparse", &slots);
    // MULT / NOP / dmfc0 t0,Count / guard pair
    let wide_count = [0x18, 0, 0x4028_4800, 0x1000_0001, 0];
    emit(&mut out, "wide_count", &wide_count);
    sparse(&mut out, "wide_count_sparse", &wide_count);
    // MULT / NOP / b +1 / mfc0 t0,Count. COUNT slots stay dynamic in fixed turns.
    let slot_count = [0x18, 0, 0x1000_0001, 0x4008_4800, 0x1000_0001, 0];
    resident(&mut out, "slot_count", &slot_count);
    sparse(&mut out, "slot_count_sparse", &slot_count);
    // MULT / sw / lw / mfc0 t1,Count / b +1 / sw
    let bus = [
        0x18,
        0xac80_0000,
        0x8c88_0000,
        0x4009_4800,
        0x1000_0001,
        0xac80_0000,
        0x1000_0001,
        0,
    ];
    emit(&mut out, "bus", &bus);
    let mut count = [0; 66];
    count[63] = 0x4008_4800;
    count[64] = 0x1000_0001;
    emit(&mut out, "cold", &count);
    sparse(&mut out, "cold_sparse", &count);
    let mut annul = [0; 11];
    annul[7..].copy_from_slice(&[0x5400_0001, 0x18, 0x1000_0001, 0]); // bnel false / mult
    emit(&mut out, "annul", &annul);
    sparse(&mut out, "annul_sparse", &annul);
    annul[7] = 0x0412_fff8; // bltzall zero,START / mult zero,zero
    emit(&mut out, "link_annul", &annul);
    sparse(&mut out, "link_annul_sparse", &annul);
    // Fixed turns leave ERET and SYSCALL to the dynamic lane.
    out.push_str("mod terminal_words { use super::*;\n");
    let return_words = [0x8fa8_0000, 0x4200_0018]; // lw t0,0(sp) / eret
    resident(&mut out, "return_words", &return_words);
    sparse(&mut out, "return_words_sparse", &return_words);
    let trap = [0x8d09_0000, 0x0000_000c]; // lw t1,0(t0) / syscall
    resident(&mut out, "trap", &trap);
    sparse(&mut out, "trap_sparse", &trap);
    out.push_str("}\npub use terminal_words::*;\n");
    // KSEG1 alias of START. Sample Count, then attempt an unbacked load.
    let uncached = [0x4008_4800, 0x8c89_0000, 0x1000_0001, 0];
    emit_at(&mut out, "uncached", &uncached, 0xa000_2000);
    sparse_at(&mut out, "uncached_sparse", &uncached, 0xa000_2000);
    let mut replace = [0; 11];
    replace[0] = 0x8fa8_0000; // lw t0,0(sp)
    replace[1] = 0xac88_0020; // sw t0,32(a0)
    replace[9] = 0x1000_0001;
    emit(&mut out, "replace", &replace);
    // End the prior cache line with a store, then fail a load or its pair.
    for (name, tail) in [
        ("bad_load", [0x8c89_0000, 0, 0x1000_0001, 0]),
        ("bad_pair", [0x1100_0001, 0x8c89_0000, 0x1000_0001, 0]),
    ] {
        let mut words = vec![0; 7];
        words.push(if name == "bad_load" {
            0xafa0_0000
        } else {
            0x8fa8_0000
        });
        words.extend(tail);
        emit(&mut out, name, &words);
        sparse(&mut out, &format!("{name}_sparse"), &words);
    }
    let mut split = [0; 11];
    split[7..].copy_from_slice(&[0x1100_0001, 0x8c89_0000, 0x1000_0001, 0]);
    emit(&mut out, "bad_split", &split);
    sparse(&mut out, "bad_split_sparse", &split);
    let mut jump = [0; 10];
    jump[6] = 0x0080_0008; // jr a0 / nop. The next line is not fetched.
    jump[8] = 0x1000_0001;
    emit(&mut out, "misaligned", &jump);
    sparse(&mut out, "misaligned_sparse", &jump);
    // beq a0,zero,+9 to the third line, with b +3 from there in its slot.
    let mut chain = [0; 24];
    chain[6..8].copy_from_slice(&[0x1080_0009, 0x1000_0003]);
    chain[16] = 0x2408_0007; // li t0,7
    resident(&mut out, "chain", &chain);
    sparse(&mut out, "chain_sparse", &chain);
    for (name, words) in compare_writes() {
        emit(&mut out, name, &words);
        sparse(&mut out, &format!("{name}_sparse"), &words);
    }
    // Faulting CACHE (misaligned +2 KSEG0 operand) straight in a flattened
    // segment and inside a branch delay slot, for dense, sparse and fixed-turn
    // shards across both Block and Issue clocks.
    let cache_fault = [
        0x2408_000b, // addiu t0, zero, 11
        0x3c0a_8000, // lui t2, 0x8000
        0xbd40_0002, // cache 0x00, 2(t2) -> AddressErrorLoad (EPC = PC + 8, BD = false)
        0x2409_0063, // addiu t1, zero, 99 (must not execute)
        0x1000_ffff, // b .
        0,
    ];
    emit(&mut out, "xcache_fault", &cache_fault);
    sparse(&mut out, "xcache_fault_sparse", &cache_fault);
    let cache_slot_fault = [
        0x2408_0011, // addiu t0, zero, 17
        0x3c0a_8000, // lui t2, 0x8000
        0x1000_0002, // beq zero, zero, +2 -> AddressErrorLoad in slot (EPC = PC + 8, BD = true)
        0xbd40_0002, // cache 0x00, 2(t2)
        0x2409_0063, // addiu t1, zero, 99 (must not execute)
        0x2409_0058, // addiu t1, zero, 88 (must not execute)
        0x1000_ffff, // b .
        0,
    ];
    emit(&mut out, "xcache_slot_fault", &cache_slot_fault);
    sparse(&mut out, "xcache_slot_fault_sparse", &cache_slot_fault);
    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("runners.rs"),
        out,
    )
    .unwrap();
}

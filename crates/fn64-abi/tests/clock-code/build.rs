use fn64_cpu_runtime::BankId;
use fn64_cpu_runtime_codegen::{
    emit_dense_bank_shard_runner_function, emit_sparse_bank_runner_function, BankBlockInput,
    DenseBankShardInput, LinkCallLowering, SparseBankInput, TurnBank, TurnBlock,
};
use std::{env, fmt::Write, fs, path::PathBuf};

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

fn resident(out: &mut String, name: &str, words: &[u32]) {
    writeln!(
        out,
        "pub const {}: &[u32] = &{words:?};",
        name.to_uppercase()
    )
    .unwrap();
    let end = START + words.len() as u32 * 4;
    let calls = LinkCallLowering::RuntimeResolved;
    *out += &emit_dense_bank_shard_runner_function(
        &DenseBankShardInput {
            name,
            bank: BANK,
            image_vram_start: START,
            image_vram_end: end,
            artifact_vram_start: START,
            artifact_vram_end: end,
            shard_vram_start: START,
            words,
            delay_lookahead: None,
            verify_live_words: true,
        },
        calls,
    )
    .unwrap();
}

fn emit(out: &mut String, name: &str, words: &[u32]) {
    resident(out, name, words);
    let calls = LinkCallLowering::RuntimeResolved;
    let end = START + words.len() as u32 * 4;
    let block = TurnBlock {
        start_va: START,
        words,
        next_word: None,
        code_follows: false,
    };
    let bank = TurnBank {
        bank: BANK,
        extent: START..end,
        calls,
    };
    let shards = block.emit(&bank, 128, |_| format!("{name}_fixed")).unwrap();
    assert_eq!(shards.len(), 1);
    *out += &shards[0].source;
}

fn sparse(out: &mut String, name: &str, words: &[u32]) {
    *out += &emit_sparse_bank_runner_function(
        &SparseBankInput {
            name,
            bank: BANK,
            blocks: &[BankBlockInput { vram: START, words }],
        },
        LinkCallLowering::RuntimeResolved,
    );
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let mut out = String::new();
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
    let ack = [0, 0, 0x4088_5800, 0x4009_4800, 0, 0x1000_0001, 0];
    emit(&mut out, "ack", &ack);
    sparse(&mut out, "ack_sparse", &ack);
    let set_slot = [0x1000_0001, 0x4088_4800, 0x4009_4800, 0, 0x1000_0001, 0];
    resident(&mut out, "set_slot", &set_slot);
    sparse(&mut out, "set_slot_sparse", &set_slot);
    // Hit invalidate I at 0(sp), on a separate warm line.
    let cache = [0xbfb0_0000, 0, 0x1000_0001, 0];
    emit(&mut out, "invalidate", &cache);
    sparse(&mut out, "invalidate_sparse", &cache);
    // Taken beq and annulled bnel. Fixed turns leave CACHE slots dynamic.
    let slots = [0x1000_0001, cache[0], 0x5400_0001, cache[0], 0x1000_0001, 0];
    resident(&mut out, "slots", &slots);
    sparse(&mut out, "slots_sparse", &slots);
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
    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("runners.rs"),
        out,
    )
    .unwrap();
}

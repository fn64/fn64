//! Programs for the #1087 exactness tests. Synthetic words only.
use super::random::i_type;
use super::{emit, emit_at, resident, sparse, sparse_at, START};

const B_SELF: u32 = 0x1000_FFFF;
const ADDIU_T1: u32 = 0x2529_0001; // addiu t1,t1,1
const LW_T0: u32 = 0x8fa8_0000; // lw t0,0(sp)
const DDIV: u32 = 0x0108_001e; // ddiv t0,t0

/// `words`, then `b self / nop`.
fn spin_after(words: &[u32]) -> Vec<u32> {
    [words, &[B_SELF, 0]].concat()
}

/// Code that a span may have to leave in the middle of a long wait.
fn slow() -> [(&'static str, Vec<u32>); 4] {
    // b +12 into the middle of the next line, and on into the one after it.
    let mut jump = vec![ADDIU_T1; 20];
    (jump[0], jump[1], jump[15]) = (0x1000_000c, 0, DDIV);
    // cache Hit_Invalidate_I on the next line, 0x2000 - 0x20 below sp.
    let mut drop_line = vec![ADDIU_T1; 12];
    drop_line[2] = i_type(0x2f, 29, 0x10, 0u32.wrapping_sub(0x2000 - 0x20));
    [
        // mflo t1 behind the division
        (
            "xdivide",
            vec![LW_T0, DDIV, 0x0000_4812, ADDIU_T1, 0, 0, 0, 0, ADDIU_T1],
        ),
        ("xland", jump),
        ("xdrop", drop_line),
        // A loop of its own, ahead of the closing one.
        ("xcounting", vec![B_SELF, ADDIU_T1]),
    ]
}

pub fn emit_all(out: &mut String) {
    let mut all = |name: &str, words: Vec<u32>| {
        emit(out, name, &words);
        sparse(out, &format!("{name}_sparse"), &words);
    };
    // Set Compare in a slot. Bracket each Cause sample with Count, keep
    // any early signal in t7, and read Cause again after reaching the target.
    all("xbracket", spin_after(&[
        0x0000_0018, 0x0000_5812, // mult zero,zero / mflo t3
        0x4009_4800, 0x0128_4821, // mfc0 t1,Count / addu t1,t1,t0
        0x1000_0001, 0x4089_5800, // b next / mtc0 t1,Compare
        0x400b_4800, 0x402a_6800, 0x400c_4800, // Count, Cause, Count
        0x0189_682b, 0x314e_8000, 0x000e_702b, // t4 < t1 / mask IP7 / bool
        0x01cd_7024, 0x01ee_7825, // and t6,t6,t5 / or t7,t7,t6
        0x15a0_fff7, 0, // bnez t5,loop / nop
        0x400a_6800, 0x2410_0001, // mfc0 t2,Cause / addiu s0,zero,1
    ]));
    all("xline", spin_after(&[0; 24]));
    // lw t0,0(sp) / addu t1,t0,t0
    all(
        "xload",
        spin_after(&[0, 0, 0, 0x8fa8_0000, 0x0108_4821, 0, 0, 0]),
    );
    // mult zero,zero
    all("xmult", spin_after(&[0, 0, 0, 0x18, 0, 0, 0, 0]));
    // beq zero,zero,+2 / addiu t1,t1,1 / skipped
    all(
        "xbranch",
        spin_after(&[0, 0, 0, 0x1000_0002, 0x2529_0001, 0, 0, 0, 0]),
    );
    // jal +3 / addiu t1,t1,1 / skipped
    let jal = 0x0c00_0000 | ((START + 24) >> 2) & 0x03ff_ffff;
    all("xjal", spin_after(&[0, 0, 0, jal, 0x2529_0001, 0, 0, 0, 0]));
    // b +4 with jal +8 in its slot, whose own is at word 6. Then b +1 in b +1.
    let jal = 0x0c00_0000 | ((START + 36) >> 2) & 0x03ff_ffff;
    let mut chain = vec![ADDIU_T1; 12];
    (chain[1], chain[2]) = (0x1000_0004, jal);
    (chain[9], chain[10]) = (0x1000_0001, 0x1000_0001);
    all("xchain", spin_after(&chain));
    // bnel zero,zero,+2 / addiu t1,t1,1, annulled
    all(
        "xannul",
        spin_after(&[0, 0, 0, 0x5400_0002, 0x2529_0001, 0, 0, 0]),
    );
    // Load-use, multiply, taken branch and its slot.
    all(
        "xmixed",
        spin_after(&[
            0,
            0x8fa8_0000,
            0x0108_4821,
            0x18,
            0,
            0x1000_0001,
            0x2529_0001,
            0,
            0,
        ]),
    );
    // sw a1,12(a0): PI_WR_LEN, entered 0 to 8 words before it.
    let mut dma = vec![0; 8];
    dma.push(0xac85_000c);
    dma.extend([0; 40]);
    all("xdma", spin_after(&dma));
    // sw zero,16(a3): acknowledge VI / mfc0 t1,Cause
    all(
        "xack",
        spin_after(&[0, 0, 0xace0_0010, 0, 0x4009_6800, 0, 0]),
    );
    // The read starts a line the test leaves cold. lw t1,8(a2): MI_INTR.
    let cold = |word| {
        let mut words = vec![0; 8];
        words.extend([word, 0, 0]);
        spin_after(&words)
    };
    all("xcold_mi", cold(0x8cc9_0008));
    all("xcold_vi", cold(0x8ce9_0010)); // lw t1,16(a3): VI_CURRENT
                                        // sw a1,0(s0): cart / nops / lw t1,16(a0): PI_STATUS
    let mut cart = vec![0; 8];
    cart.push(0xae05_0000);
    cart.extend([0; 47]);
    cart.extend([0x8c89_0010, 0]);
    all("xcart", spin_after(&cart));
    // lw t0,0(sp) / addu t1,t0,t0 / mfc0 t2,Count
    all(
        "xsave",
        spin_after(&[0, 0, 0x8fa8_0000, 0x0108_4821, 0x400a_4800, 0]),
    );
    // mtc0 a1 to Compare, to Status, to Count and back into t1
    all(
        "xcompare",
        spin_after(&[0, 0, 0x4085_5800, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
    );
    all("xstatus", spin_after(&[0, 0, 0x4085_6000, 0, 0, 0, 0]));
    // An interrupt gate, shut and opened three times: ori t2,zero,0x401 /
    // ori t3,zero,0x8401, which admits one more line / mtc0 zero,Status /
    // mtc0 t2,Status / mtc0 t1,EPC / mfc0 t0,EPC
    let (off, on) = (0x4080_6000, 0x408a_6000);
    all(
        "xgate",
        spin_after(&[
            0x340a_0401,
            0x340b_8401,
            off,
            ADDIU_T1,
            on,
            ADDIU_T1,
            off,
            on,
            off,
            0x4089_7000,
            0x4008_7000,
            on,
            ADDIU_T1,
            0x408b_6000,
            ADDIU_T1,
            ADDIU_T1,
        ]),
    );
    // b +1 / mfc0 t1,Count, then b +1 / mfc0 t2,Random
    all(
        "xslotread",
        spin_after(&[
            0,
            LW_T0,
            0x1000_0001,
            0x4009_4800,
            0,
            0x1000_0001,
            0x400a_0800,
            0,
        ]),
    );
    // lui t3,0xa000 / sw a1,0(sp) (cached) / sw a1,0x4100(t3) (uncached)
    all(
        "xrepeat",
        spin_after(&[0x3c0b_a000, 0xafa5_0000, 0xad65_4100, 0, 0, 0, 0, 0]),
    );
    // lui t3,0xa000 / ori t3,t3,0x4000 / ll t0,0(t3) / sc t1,0(t3): in KSEG1
    all(
        "xlocked",
        spin_after(&[
            0x3c0b_a000,
            0x356b_4000,
            0xc168_0000,
            ADDIU_T1,
            0xe169_0000,
            0,
        ]),
    );
    all(
        "xcount",
        spin_after(&[0, 0, 0x4085_4800, 0, 0x4009_4800, 0, 0]),
    );
    // lw t1,0(t7), with t7 unmapped
    all("xmiss", spin_after(&[0, 0, 0, 0x8de9_0000, 0, 0]));
    // sw a1,16(s1): SP_STATUS
    all("xsignal", spin_after(&[0, 0, 0, 0xae25_0010, 0, 0]));
    // Plain words that call 0x80007000, with a NOP or a PI_STATUS load in the
    // slot.
    for (name, slot) in [("xcall", 0), ("xcall_bus", 0x8c88_0010)] {
        let jal = 0x0c00_0000 | (0x8000_7000 >> 2) & 0x03ff_ffff;
        all(name, spin_after(&[0, jal, slot, ADDIU_T1]));
    }
    for (name, words) in slow() {
        all(name, spin_after(&words));
    }
    // b self / nop, cached and uncached
    all("xspin", vec![B_SELF, 0]);
    emit_at(out, "xspin_uncached", &[B_SELF, 0], 0xa000_2000);
    sparse_at(out, "xspin_uncached_sparse", &[B_SELF, 0], 0xa000_2000);
    for (name, words) in slow() {
        let (name, words) = (format!("{name}_uncached"), spin_after(&words));
        emit_at(out, &name, &words, 0xa000_2000);
        sparse_at(out, &format!("{name}_sparse"), &words, 0xa000_2000);
    }
    // mfc0 t1,Count / syscall. Then eret to the fifth word, over two that must
    // not run: addiu t1,t1,1
    out.push_str("#[allow(unreachable_code)]\nmod xentry_words { use super::*;\n");
    let entry = spin_after(&[0, 0, 0x4009_4800, 0x0000_000c]);
    resident(out, "xentry", &entry);
    sparse(out, "xentry_sparse", &entry);
    let eret = spin_after(&[0, 0x4200_0018, 0x2529_0001, 0x2529_0001, 0, 0, 0, 0]);
    resident(out, "xeret", &eret);
    sparse(out, "xeret_sparse", &eret);
    out.push_str("}\npub use xentry_words::*;\n");
}

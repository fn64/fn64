//! Random programs for the #1087 exactness tests. Synthetic words only.

const PC: u32 = 0x8000_2000;
/// [`PC`] in KSEG1.
const UNCACHED: u32 = PC | 0x2000_0000;
const ADDIU_T1: u32 = 0x2529_0001; // addiu t1,t1,1
const SYSCALL: u32 = 0x0000_000c;

const IE: u32 = 1;
const IM_RCP: u32 = 1 << 10;
const IM_TIMER: u32 = 1 << 15;
const CU1: u32 = 1 << 29;

/// SplitMix64, so that a seed names a program for good.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ z >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ z >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ z >> 31
    }
    pub fn below(&mut self, n: u32) -> u32 {
        (self.next() % u64::from(n)) as u32
    }
    pub fn pick(&mut self, from: &[u32]) -> u32 {
        from[self.below(from.len() as u32) as usize]
    }
    /// One of t0 to t6.
    fn t(&mut self) -> u32 {
        8 + self.below(7)
    }
}

pub fn i_type(op: u32, rs: u32, rt: u32, imm: u32) -> u32 {
    op << 26 | rs << 21 | rt << 16 | imm & 0xffff
}

/// lui, ori
pub fn load(register: u32, value: u32) -> [u32; 2] {
    [
        i_type(15, 0, register, value >> 16),
        i_type(13, register, register, value),
    ]
}

// Set by the program's first words.
const STATUS_ON: u32 = 18;
const STATUS_OFF: u32 = 19;
const CODE: u32 = 20;
const CODE_WORD: u32 = 21;
const MIDDLE: u32 = 22;
const MISALIGNED: u32 = 23;
/// [`STATUS_ON`] without the RCP line.
const STATUS_PART: u32 = 24;
const FCSR_TRAPS: u32 = 30;

/// Any word but a control transfer.
fn word(rng: &mut Rng, len: u32, rewrites: bool) -> u32 {
    let (a, b, c) = (rng.t(), rng.t(), rng.t());
    let f = |rng: &mut Rng| 2 * rng.below(5);
    let (fa, fb, fc) = (f(rng), f(rng), f(rng));
    match rng.below(100) {
        0..=17 => i_type(9, a, b, rng.next() as u32), // addiu
        18..=29 => {
            // addu, subu, xor, sltu, daddu, dsubu, add, dsub
            let funct = rng.pick(&[0x21, 0x21, 0x23, 0x26, 0x2b, 0x2d, 0x2f, 0x20, 0x2e]);
            a << 21 | b << 16 | c << 11 | funct
        }
        // mult, multu, div, dmult, ddiv
        30..=33 => a << 21 | b << 16 | rng.pick(&[0x18, 0x19, 0x1a, 0x1c, 0x1e]),
        34..=35 => c << 11 | rng.pick(&[0x10, 0x12]), // mfhi, mflo
        36..=49 => {
            // lb, lh, lwl, lw, lbu, lhu, lwr, ll, ld, ldl
            let (op, align) = [
                (0x20, 1),
                (0x21, 2),
                (0x22, 1),
                (0x23, 4),
                (0x23, 4),
                (0x24, 1),
                (0x25, 2),
                (0x26, 1),
                (0x30, 4),
                (0x37, 8),
                (0x1a, 1),
            ][rng.below(11) as usize];
            let align = if rng.below(25) == 0 { 1 } else { align };
            i_type(op, 29, a, rng.below(0x200) / align * align)
        }
        50..=60 => {
            // sb, sh, swl, sw, swr, sc, sd, sdr
            let (op, align) = [
                (0x28, 1),
                (0x29, 2),
                (0x2a, 1),
                (0x2b, 4),
                (0x2b, 4),
                (0x2e, 1),
                (0x38, 4),
                (0x3f, 8),
                (0x2d, 1),
            ][rng.below(9) as usize];
            let align = if rng.below(25) == 0 { 1 } else { align };
            i_type(op, 29, a, rng.below(0x200) / align * align)
        }
        61..=62 => i_type(rng.pick(&[0x23, 0x2b, 0x31, 0x39]), 15, a, 0), // TLB miss
        63..=64 => i_type(0x23, 4, a, 0x10),                              // PI_STATUS
        65..=66 => i_type(0x23, 6, a, 0x08),                              // MI_INTR
        67 => i_type(0x23, 7, a, 0x10),                                   // VI_CURRENT
        68 => i_type(0x2b, 4, 5, 0x10),                                   // clears PI
        69..=70 => {
            let move_from = rng.pick(&[0x4000_0000, 0x4020_0000]); // mfc0, dmfc0
            move_from | a << 16 | rng.pick(&[1, 7, 9, 9, 11, 12, 13, 14]) << 11
        }
        71..=72 => 0x4080_6000 | rng.pick(&[STATUS_ON, STATUS_ON, STATUS_OFF, STATUS_PART]) << 16,
        73 => 0x4080_0000 | a << 16 | rng.pick(&[9, 14]) << 11, // mtc0 Count, EPC
        74 => rng.pick(&[0x4200_0001, 0x4200_0008, 0x4200_0003]), // tlbr, tlbp, reserved
        // cache on the instruction and the data cache, over the program
        75..=76 => i_type(
            0x2f,
            CODE,
            rng.pick(&[0x00, 0x10, 0x01, 0x15]),
            4 * rng.below(len),
        ),
        77 if rewrites => i_type(0x2b, CODE, CODE_WORD, 4 * (18 + rng.below(len - 18))), // over itself
        78 => a << 21 | b << 16 | rng.pick(&[0x34, 0x36, 0x32]), // teq, tne, tlt
        79 => rng.pick(&[SYSCALL, 0x0000_000d, 0x0000_000f]),    // syscall, break, sync
        80..=83 => 0x4480_0000 | a << 16 | fa << 11,             // mtc1
        84..=85 => 0x4400_0000 | a << 16 | fa << 11,             // mfc1
        86..=93 => {
            let fmt = rng.pick(&[0x4600_0000, 0x4620_0000]);
            // add, sub, mul, div, mov, cvt.w, c.lt, c.eq
            let funct = rng.pick(&[0, 1, 2, 3, 6, 0x24, 0x3c, 0x32]);
            let ft = if funct < 4 || funct >= 0x30 { fb } else { 0 };
            let fd = if funct < 0x30 { fc } else { 0 };
            fmt | ft << 16 | fa << 11 | fd << 6 | funct
        }
        94 => 0x4680_0020 | fa << 11 | fb << 6, // cvt.s.w
        95..=96 => i_type(rng.pick(&[0x31, 0x39]), 29, fa, 4 * rng.below(0x80)), // lwc1, swc1
        97 => i_type(rng.pick(&[0x35, 0x3d]), 29, fa, 8 * rng.below(0x40)), // ldc1, sdc1
        98 => 0x44c0_f800 | rng.pick(&[0, 0, FCSR_TRAPS]) << 16, // ctc1
        _ => 0,
    }
}

/// A branch or jump that stays between the first words and the closing jumps.
fn transfer(rng: &mut Rng, at: u32, len: u32) -> u32 {
    let ahead = 1 + rng.below((len - at - 2).min(7));
    let (a, b) = (rng.t(), rng.t());
    match rng.below(16) {
        0..=3 => i_type(rng.pick(&[4, 5]), a, b, ahead), // beq, bne
        4..=6 => i_type(rng.pick(&[20, 21]), a, b, ahead), // beql, bnel
        7 => i_type(rng.pick(&[6, 7, 22, 23]), a, 0, ahead), // blez, bgtz and likely
        8..=9 => i_type(1, a, rng.pick(&[0, 1, 2, 16, 17, 18, 19]), ahead), // regimm
        10..=11 => 0x4500_0000 | rng.below(4) << 16 | ahead, // bc1f, bc1t and likely
        12..=13 => 0x0c00_0000 | (PC >> 2 & 0x03ff_ffff) + at + 1 + ahead, // jal
        14 => MIDDLE << 21 | 31 << 11 | 9,               // jalr
        _ => rng.pick(&[MIDDLE, MISALIGNED]) << 21 | 8,  // jr
    }
}

/// Whether [`transfer`] made a word that writes ra: jal, jalr, bltzal, bgezal
/// and their likely forms.
fn links(word: u32) -> bool {
    match word >> 26 {
        0 => word & 0x3f == 9,
        1 => word >> 20 & 1 == 1,
        op => op == 3,
    }
}

/// A program and the seeds after it, for what the test around it varies.
pub struct Random {
    pub at: u32,
    pub words: Vec<u32>,
    /// Status for the first words, with interrupts off.
    pub status: u32,
    pub rest: Rng,
}

/// How many seeds have native banks.
pub const BANKS: u64 = 24;

/// How many words a native bank takes: all that the seed chose, and the first of
/// the jumps that close the program.
pub const NATIVE_WORDS: usize = 96;

/// `rewrites` allows stores over the program itself.
pub fn random(seed: u64, rewrites: bool) -> Random {
    const LEN: u32 = 80;
    let mut rng = Rng(seed);
    let at = if rng.below(4) == 0 { UNCACHED } else { PC };
    let mut on = IE | rng.pick(&[0, IM_RCP]) | IM_TIMER;
    if rng.below(4) != 0 {
        on |= CU1;
    }
    let mut words = [
        load(STATUS_ON, on),
        load(STATUS_OFF, on & !1),
        load(STATUS_PART, on & !IM_RCP),
        load(CODE, at),
        load(CODE_WORD, ADDIU_T1),
        load(MIDDLE, at + 4 * (30 + rng.below(30))),
        load(MISALIGNED, at + 4 * (30 + rng.below(30)) + 2),
        load(FCSR_TRAPS, 0xf80),
    ]
    .concat();
    // The handler returns behind the word, so no interrupt may skip these.
    words.push(0x4080_6000 | STATUS_ON << 16);
    while (words.len() as u32) < LEN {
        if words.len() as u32 + 3 < LEN && rng.below(6) == 0 {
            if rng.below(3) == 0 {
                // addiu ra: what the old link allows, the new one may not
                words.push(i_type(9, CODE, 31, 2));
            }
            let transfer = transfer(&mut rng, words.len() as u32, LEN);
            words.push(transfer);
            if links(transfer) && rng.below(2) == 0 {
                words.push(match rng.below(3) {
                    // add t0 to t6 that overflows
                    0 => CODE << 21 | CODE << 16 | rng.t() << 11 | 0x20,
                    // lw through the new link, at times misaligned
                    _ => i_type(0x23, 31, rng.t(), 2 * rng.below(8)),
                });
                continue;
            }
        }
        words.push(word(&mut rng, LEN, rewrites));
    }
    // An interrupt on one of these jumps returns behind it.
    let again = 0x0800_0000 | (PC >> 2 & 0x03ff_ffff) + 16;
    words.extend([again, 0].repeat(64));
    Random {
        at,
        words,
        status: on & !IE,
        rest: rng,
    }
}

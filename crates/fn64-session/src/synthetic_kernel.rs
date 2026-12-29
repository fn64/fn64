//! Test cartridge: a synthetic kernel that keeps every saved owner busy with
//! VI, AI, PI, SP and DP interrupts, RDP fills, an RSP loop with vector state,
//! FPU and TLB writes, and a Count-dependent accumulator.
//!
//! One process may publish one ROM image, so every session test boots this one.

use crate::discover::{BootBank, DiscoverOptions, PreparedRom};
use asm::*;

const ENTRY: u32 = 0x8000_0400;
const ROM_START: u32 = 0x1000;
const BANK_LEN: u32 = 0x10_0000;

#[allow(dead_code)]
mod asm {
    pub const ZERO: u32 = 0;
    pub const T0: u32 = 8;
    pub const T1: u32 = 9;
    pub const T2: u32 = 10;
    pub const T3: u32 = 11;
    pub const S0: u32 = 16;
    pub const S1: u32 = 17;
    pub const S2: u32 = 18;
    pub const S3: u32 = 19;
    pub const S4: u32 = 20;
    pub const S5: u32 = 21;
    pub const K0: u32 = 26;
    pub const K1: u32 = 27;

    fn i(op: u32, rs: u32, rt: u32, imm: u32) -> u32 {
        op << 26 | rs << 21 | rt << 16 | (imm & 0xffff)
    }
    fn r(rs: u32, rt: u32, rd: u32, sa: u32, funct: u32) -> u32 {
        rs << 21 | rt << 16 | rd << 11 | sa << 6 | funct
    }
    pub fn lui(rt: u32, imm: u32) -> u32 { i(15, 0, rt, imm) }
    pub fn ori(rt: u32, rs: u32, imm: u32) -> u32 { i(13, rs, rt, imm) }
    pub fn andi(rt: u32, rs: u32, imm: u32) -> u32 { i(12, rs, rt, imm) }
    pub fn addiu(rt: u32, rs: u32, imm: i32) -> u32 { i(9, rs, rt, imm as u32) }
    pub fn lw(rt: u32, at: i32, rs: u32) -> u32 { i(35, rs, rt, at as u32) }
    pub fn sw(rt: u32, at: i32, rs: u32) -> u32 { i(43, rs, rt, at as u32) }
    pub fn addu(rd: u32, rs: u32, rt: u32) -> u32 { r(rs, rt, rd, 0, 33) }
    pub fn xor(rd: u32, rs: u32, rt: u32) -> u32 { r(rs, rt, rd, 0, 38) }
    pub fn sll(rd: u32, rt: u32, sa: u32) -> u32 { r(0, rt, rd, sa, 0) }
    pub fn srl(rd: u32, rt: u32, sa: u32) -> u32 { r(0, rt, rd, sa, 2) }
    pub fn mfc0(rt: u32, rd: u32) -> u32 { 16 << 26 | rt << 16 | rd << 11 }
    pub fn mtc0(rt: u32, rd: u32) -> u32 { 16 << 26 | 4 << 21 | rt << 16 | rd << 11 }
    pub fn mtc1(rt: u32, fs: u32) -> u32 { 17 << 26 | 4 << 21 | rt << 16 | fs << 11 }
    pub fn mfc1(rt: u32, fs: u32) -> u32 { 17 << 26 | rt << 16 | fs << 11 }
    pub fn add_s(fd: u32, fs: u32, ft: u32) -> u32 { 17 << 26 | 16 << 21 | ft << 16 | fs << 11 | fd << 6 }
    pub fn beq(rs: u32, rt: u32, words: i32) -> u32 { i(4, rs, rt, words as u32) }
    pub fn bne(rs: u32, rt: u32, words: i32) -> u32 { i(5, rs, rt, words as u32) }
    pub fn j(target: u32) -> u32 { 2 << 26 | (target >> 2 & 0x03ff_ffff) }
    pub const ERET: u32 = 0x4200_0018;
    pub const TLBWI: u32 = 0x4200_0002;
    pub const NOP: u32 = 0;
}
/// `rt = value; *(address) = rt`, through `T0`/`T1`.
fn store(code: &mut Vec<u32>, address: u32, value: u32) {
    code.extend([
        lui(T0, address >> 16),
        ori(T0, T0, address & 0xffff),
        lui(T1, value >> 16),
        ori(T1, T1, value & 0xffff),
        sw(T1, 0, T0),
    ]);
}

const HANDLER: u32 = 0x8000_4000;
/// One word per MI interrupt source: how often the handler serviced it.
pub(crate) const COUNTERS: u32 = 0x8011_0000;
/// The first word the boot code stores, and its value.
pub(crate) const FIRST_STORE: (u32, u32) = (0x8010_0000, 0x64);
const DISPLAY_LIST: u32 = 0x0018_0000;
const FRAMEBUFFER: u32 = 0x0020_0000;

/// `lw a0,0x40(0); loop: addiu a0,1; vaddc v1,v1,v2; bne a0,a1; sw; break`
fn rsp_program() -> Vec<u32> {
    let vaddc = 0x4a00_0000 | 2 << 16 | 1 << 11 | 1 << 6 | 0x14;
    vec![
        lw(4, 0x40, 0),
        addiu(5, 4, 0x400),
        addiu(4, 4, 1),
        vaddc,
        bne(4, 5, -3),
        NOP,
        sw(4, 0x40, 0),
        0x0000_000d,
        NOP,
    ]
}

fn boot_code() -> Vec<u32> {
    let mut code = Vec::new();
    store(&mut code, FIRST_STORE.0, FIRST_STORE.1);
    // The general exception vector jumps to the handler. Stored uncached, where
    // the instruction cache finds it.
    store(&mut code, 0xa000_0180, j(HANDLER));
    store(&mut code, 0xa000_0184, NOP);
    for (index, word) in rsp_program().into_iter().enumerate() {
        store(&mut code, 0xa400_1000 + 4 * index as u32, word);
    }
    // 320x240 16-bit NTSC scanout, interrupt on half-line 2.
    for (register, value) in [
        (0x00, 0x3202),
        (0x04, FRAMEBUFFER),
        (0x08, 320),
        (0x0c, 2),
        (0x14, 0x03e5_2239),
        (0x18, 0x20d),
        (0x1c, 0xc15),
        (0x20, 0x0c15_0c15),
        (0x24, 0x006c_02ec),
        (0x28, 0x0025_01ff),
        (0x2c, 0x000e_0204),
        (0x30, 0x200),
        (0x34, 0x400),
    ] {
        store(&mut code, 0xa440_0000 + register, value);
    }
    // One 16-bit fill rectangle; the main loop patches the colour.
    for (index, word) in [
        0x2700_0000, 0, // SyncPipe
        0xff10_013f, FRAMEBUFFER, // SetColorImage, RGBA16, 320 wide
        0xed00_0000, 0x0050_03c0, // SetScissor 320x240
        0xef30_0000, 0, // SetOtherModes: fill cycle
        0xf700_0000, 0, // SetFillColor
        0xf64f_c3bc, 0, // FillRectangle
        0xe900_0000, 0, // SyncFull
    ]
    .into_iter()
    .enumerate()
    {
        store(&mut code, 0xa000_0000 + DISPLAY_LIST + 4 * index as u32, word);
    }
    store(&mut code, 0xa450_0008, 1);
    store(&mut code, 0xa450_0010, 1103);
    store(&mut code, 0xa450_0014, 15);
    // Unmask SP, AI, VI, PI and DP.
    store(&mut code, 0xa430_000c, 0x2 | 0x20 | 0x80 | 0x200 | 0x800);
    // Kick one of each interrupt source; the handler keeps them going.
    store(&mut code, 0xa450_0000, 0x0030_0000);
    store(&mut code, 0xa450_0004, 0x800);
    store(&mut code, 0xa460_0000, 0x0040_0000);
    store(&mut code, 0xa460_0004, 0x1002_0000);
    store(&mut code, 0xa460_000c, 0x7fff);
    store(&mut code, 0xa404_0010, 0x1 | 0x4 | 0x100);
    code.extend([
        lui(S0, COUNTERS >> 16),
        lui(S1, 0x1234),
        ori(S1, S1, 0x5678),
        lui(S2, 0xa030),
        ori(T0, ZERO, 0),
        // Status: IE, IM2, CU1.
        lui(T1, 0x2000),
        ori(T1, T1, 0x0401),
        mtc0(T1, 12),
        lui(T1, 0x3f80),
        mtc1(T1, 0),
        mtc1(T1, 2),
    ]);
    let top = code.len();
    code.extend([
        // A xorshift step stirred with Count.
        sll(T1, S1, 13),
        xor(S1, S1, T1),
        srl(T1, S1, 17),
        xor(S1, S1, T1),
        sll(T1, S1, 5),
        xor(S1, S1, T1),
        mfc0(T1, 9),
        addu(S1, S1, T1),
        // Scatter it over the AI and PI buffers.
        andi(T1, S1, 0x0ffc),
        addu(T1, T1, S2),
        sw(S1, 0, T1),
        // FPU accumulator.
        add_s(0, 0, 2),
        mfc1(T1, 0),
        sw(T1, 0x100, S0),
        // Rewrite TLB entry 3 with an address-space tag from the state.
        ori(T1, ZERO, 3),
        mtc0(T1, 0),
        andi(T1, S1, 0xff),
        mtc0(T1, 10),
        TLBWI,
        // A new fill colour for the next RDP kick.
        lui(T1, 0xa000 + (DISPLAY_LIST >> 16)),
        sw(S1, 0x24, T1),
    ]);
    code.extend([addiu(S5, S5, 1), andi(T1, S5, 0xff)]);
    let back = top as i32 - code.len() as i32 - 1;
    code.extend([
        bne(T1, ZERO, back),
        NOP,
        // Idle until the handler counts the next VI interrupt.
        lw(T2, 4 * 3, S0),
        lw(T1, 4 * 3, S0),
        beq(T1, T2, -2),
        NOP,
    ]);
    let back = top as i32 - code.len() as i32 - 1;
    code.extend([beq(ZERO, ZERO, back), NOP]);
    code
}

/// Acknowledge every pending source, count it, and start its next operation.
/// Uses only `K0`, `K1`, `S3` and `S4`, which the main loop leaves alone.
fn handler_code() -> Vec<u32> {
    let mut code = vec![lui(K0, 0xa430), lw(S4, 8, K0)];
    let mut on = |bit: u32, body: Vec<u32>| {
        code.extend([andi(K1, S4, 1 << bit), beq(K1, ZERO, body.len() as i32 + 5), NOP]);
        code.extend([
            lui(K1, COUNTERS >> 16),
            lw(S3, 4 * bit as i32, K1),
            addiu(S3, S3, 1),
            sw(S3, 4 * bit as i32, K1),
        ]);
        code.extend(body);
    };
    // SP: clear the interrupt and BREAK.
    on(0, vec![
        lui(K0, 0xa404),
        ori(K1, ZERO, 0x8 | 0x4),
        sw(K1, 0x10, K0),
    ]);
    // AI: acknowledge, queue the next buffer.
    on(2, vec![
        lui(K0, 0xa450),
        sw(ZERO, 0xc, K0),
        lui(K1, 0x0030),
        sw(K1, 0, K0),
        ori(K1, ZERO, 0x800),
        sw(K1, 4, K0),
    ]);
    // VI: acknowledge, run the RSP program again, submit the display list.
    on(3, vec![
        lui(K0, 0xa440),
        sw(ZERO, 0x10, K0),
        lui(K0, 0xa408),
        sw(ZERO, 0, K0),
        lui(K0, 0xa404),
        ori(K1, ZERO, 0x1 | 0x100),
        sw(K1, 0x10, K0),
        lui(K0, 0xa410),
        ori(K1, ZERO, 1),
        sw(K1, 0xc, K0),
        lui(K1, DISPLAY_LIST >> 16),
        sw(K1, 0, K0),
        addiu(K1, K1, 0x38),
        sw(K1, 4, K0),
    ]);
    // PI: acknowledge, copy a different ROM window each time.
    on(4, vec![
        lui(K0, 0xa460),
        ori(K1, ZERO, 2),
        sw(K1, 0x10, K0),
        lui(K1, 0x0040),
        sw(K1, 0, K0),
        andi(S3, S3, 0xff),
        sll(S3, S3, 8),
        lui(K1, 0x1002),
        addu(K1, K1, S3),
        sw(K1, 4, K0),
        ori(K1, ZERO, 0x7fff),
        sw(K1, 0xc, K0),
    ]);
    // DP: acknowledge through MI_MODE.
    on(5, vec![lui(K0, 0xa430), ori(K1, ZERO, 0x800), sw(K1, 0, K0)]);
    code.extend([ERET, NOP]);
    code
}

pub(crate) fn synthetic_kernel() -> PreparedRom {
    let mut rom = vec![0; (ROM_START + BANK_LEN) as usize];
    rom[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
    rom[8..12].copy_from_slice(&ENTRY.to_be_bytes());
    rom[0x3b..0x3f].copy_from_slice(b"NTSE");
    let mut place = |address: u32, code: Vec<u32>| {
        for (index, word) in code.into_iter().enumerate() {
            let at = (address - ENTRY + ROM_START) as usize + index * 4;
            rom[at..at + 4].copy_from_slice(&word.to_be_bytes());
        }
    };
    place(ENTRY, boot_code());
    place(HANDLER, handler_code());
    for (index, byte) in rom[0x2_0000..0xf_0000].iter_mut().enumerate() {
        *byte = (index * 7 + index / 251) as u8;
    }
    let bank = BootBank {
        rom_start: ROM_START,
        rom_end: ROM_START + BANK_LEN,
        va_start: ENTRY,
        decoded: None,
    };
    PreparedRom::from_boot_bank(rom, bank, DiscoverOptions::default())
}

//! Clean-room synthetic N64 ROM generator (open-IPL3 ELF32 big-endian MIPS).
//!
//! Produces a self-contained, zero-copyrighted `.z64` cartridge image that
//! boots through `fn64-session`'s standard `PreparedRom::discover` ->
//! `install` -> `start` path, executes real VR4300 guest instructions, submits
//! real N64 RDP `FillRectangle` display lists through `fn64-render-wgpu`,
//! triggers VI scanout at 60 Hz, and queues low-volume AI DMA PCM audio.

const ENTRY: u32 = 0x8000_0400;
const HANDLER: u32 = 0x8000_4000;
const FRAME_COUNTER_VA: u32 = 0x8011_0000;
const DISPLAY_LIST_PHYS: u32 = 0x0018_0000;
const DISPLAY_LIST_VA: u32 = 0xa018_0000;
const FRAMEBUFFER_PHYS: u32 = 0x0020_0000;
const AUDIO_BUF_PHYS: u32 = 0x0030_0000;
const AUDIO_BUF_VA: u32 = 0xa030_0000;

const ELF_ROM_OFFSET: usize = 0x1000;
const CODE_ELF_OFFSET: usize = 0x100;
const CODE_ROM_OFFSET: usize = ELF_ROM_OFFSET + CODE_ELF_OFFSET;
const SEGMENT_LEN: usize = 0x1_0000;
const ROM_LEN: usize = 0x10_2000;

#[allow(dead_code)]
mod asm {
    pub const ZERO: u32 = 0;
    pub const T0: u32 = 8;
    pub const T1: u32 = 9;
    pub const T2: u32 = 10;
    pub const T3: u32 = 11;
    pub const T4: u32 = 12;
    pub const T5: u32 = 13;
    pub const S0: u32 = 16;
    pub const S1: u32 = 17;
    pub const S2: u32 = 18;
    pub const K0: u32 = 26;
    pub const K1: u32 = 27;

    fn i(op: u32, rs: u32, rt: u32, imm: u32) -> u32 {
        (op << 26) | (rs << 21) | (rt << 16) | (imm & 0xffff)
    }
    fn r(rs: u32, rt: u32, rd: u32, sa: u32, funct: u32) -> u32 {
        (rs << 21) | (rt << 16) | (rd << 11) | (sa << 6) | funct
    }
    pub fn lui(rt: u32, imm: u32) -> u32 {
        i(15, 0, rt, imm)
    }
    pub fn ori(rt: u32, rs: u32, imm: u32) -> u32 {
        i(13, rs, rt, imm)
    }
    pub fn andi(rt: u32, rs: u32, imm: u32) -> u32 {
        i(12, rs, rt, imm)
    }
    pub fn addiu(rt: u32, rs: u32, imm: i32) -> u32 {
        i(9, rs, rt, imm as u32)
    }
    pub fn lw(rt: u32, at: i32, rs: u32) -> u32 {
        i(35, rs, rt, at as u32)
    }
    pub fn sw(rt: u32, at: i32, rs: u32) -> u32 {
        i(43, rs, rt, at as u32)
    }
    pub fn addu(rd: u32, rs: u32, rt: u32) -> u32 {
        r(rs, rt, rd, 0, 33)
    }
    pub fn or(rd: u32, rs: u32, rt: u32) -> u32 {
        r(rs, rt, rd, 0, 37)
    }
    pub fn sll(rd: u32, rt: u32, sa: u32) -> u32 {
        r(0, rt, rd, sa, 0)
    }
    pub fn mtc0(rt: u32, rd: u32) -> u32 {
        (16 << 26) | (4 << 21) | (rt << 16) | (rd << 11)
    }
    pub fn beq(rs: u32, rt: u32, words: i32) -> u32 {
        i(4, rs, rt, words as u32)
    }
    pub fn bne(rs: u32, rt: u32, words: i32) -> u32 {
        i(5, rs, rt, words as u32)
    }
    pub fn j(target: u32) -> u32 {
        (2 << 26) | ((target >> 2) & 0x03ff_ffff)
    }
    pub const ERET: u32 = 0x4200_0018;
    pub const NOP: u32 = 0;
}

use asm::*;

const fn rgba5551(r: u8, g: u8, b: u8) -> u16 {
    (((r >> 3) as u16) << 11) | (((g >> 3) as u16) << 6) | (((b >> 3) as u16) << 1) | 1
}

const fn fill_color_word(r: u8, g: u8, b: u8) -> u32 {
    let px = rgba5551(r, g, b) as u32;
    (px << 16) | px
}

const fn fill_rect_words(x0: u32, y0: u32, x1_excl: u32, y1_excl: u32) -> [u32; 2] {
    let xl = (x1_excl - 1) << 2;
    let yl = (y1_excl - 1) << 2;
    let xh = x0 << 2;
    let yh = y0 << 2;
    [0xf600_0000 | (xl << 12) | yl, (xh << 12) | yh]
}

fn store(code: &mut Vec<u32>, address: u32, value: u32) {
    code.extend([
        lui(T0, address >> 16),
        ori(T0, T0, address & 0xffff),
        lui(T1, value >> 16),
        ori(T1, T1, value & 0xffff),
        sw(T1, 0, T0),
    ]);
}

/// Build the initial RDP display list words and return `(words, moving_bar_word_offset)`.
fn initial_display_list() -> (Vec<u32>, usize) {
    let mut dl: Vec<u32> = Vec::new();
    // SyncPipe, SetColorImage (RGBA16, 320 wide), SetScissor (320x240), SetOtherModes (Fill cycle)
    dl.extend([
        0x2700_0000,
        0,
        0xff10_013f,
        FRAMEBUFFER_PHYS,
        0xed00_0000,
        0x0050_03c0,
        0xef30_0000,
        0,
    ]);

    // 8 SMPTE-style color bars across y = 0..176 (40 px wide each = 320 px total)
    let bars: [(u8, u8, u8); 8] = [
        (240, 240, 240), // White
        (240, 224, 32),  // Yellow
        (32, 224, 240),  // Cyan
        (32, 224, 64),   // Green
        (224, 48, 224),  // Magenta
        (232, 48, 48),   // Red
        (40, 88, 240),   // Blue
        (32, 40, 56),    // Slate
    ];
    for (idx, (r, g, b)) in bars.into_iter().enumerate() {
        let x0 = (idx as u32) * 40;
        let x1 = x0 + 40;
        let rect = fill_rect_words(x0, 0, x1, 176);
        dl.extend([0xf700_0000, fill_color_word(r, g, b), rect[0], rect[1]]);
    }

    // Lower dark navy track band (y = 176..240)
    let band = fill_rect_words(0, 176, 320, 240);
    dl.extend([0xf700_0000, fill_color_word(16, 24, 40), band[0], band[1]]);

    // Accent strip (y = 176..184)
    let strip = fill_rect_words(0, 176, 320, 184);
    dl.extend([
        0xf700_0000,
        fill_color_word(64, 184, 255),
        strip[0],
        strip[1],
    ]);

    // Animated moving bright-amber block inside the track (y = 192..224, 32 px wide)
    dl.extend([0xf700_0000, fill_color_word(255, 192, 32)]);
    let moving_rect_word_index = dl.len();
    let initial_moving = fill_rect_words(16, 192, 48, 224);
    dl.extend(initial_moving);

    // 4 red corner registration markers (8x8) to verify zero crop/stride distortion
    dl.extend([0xf700_0000, fill_color_word(255, 32, 32)]);
    for rect in [
        fill_rect_words(0, 0, 8, 8),
        fill_rect_words(312, 0, 320, 8),
        fill_rect_words(0, 232, 8, 240),
        fill_rect_words(312, 232, 320, 240),
    ] {
        dl.extend(rect);
    }

    // SyncFull triggers DP interrupt
    dl.extend([0xe900_0000, 0]);
    (dl, moving_rect_word_index)
}

fn boot_code(dl: &[u32], moving_rect_word_index: usize) -> Vec<u32> {
    let mut code = Vec::new();
    // Install general exception vector -> HANDLER
    store(&mut code, 0xa000_0180, j(HANDLER));
    store(&mut code, 0xa000_0184, NOP);
    store(&mut code, FRAME_COUNTER_VA, 0);

    // Populate a gentle low-volume stereo triangle-wave PCM buffer in RDRAM for AI DMA
    // 512 stereo 16-bit samples = 2048 bytes (0x800).
    for sample_idx in 0..512u32 {
        let phase = (sample_idx % 64) as i32;
        let tri = if phase < 32 { phase - 16 } else { 48 - phase };
        let amp = (tri * 64) as i16 as u16 as u32;
        let stereo_word = (amp << 16) | amp;
        store(&mut code, AUDIO_BUF_VA + sample_idx * 4, stereo_word);
    }

    // Program VI for 320x240 RGBA5551 NTSC scanout
    for (register, value) in [
        (0x00, 0x3202),
        (0x04, FRAMEBUFFER_PHYS),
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

    // Write initial RDP display list into uncached RDRAM
    for (index, &word) in dl.iter().enumerate() {
        store(&mut code, DISPLAY_LIST_VA + (index as u32) * 4, word);
    }

    // Configure AI (44.1 kHz / 22.05 kHz range) and start first DMA
    store(&mut code, 0xa450_0008, 1); // AI_CONTROL: DMA enable
    store(&mut code, 0xa450_0010, 1103); // AI_DACRATE
    store(&mut code, 0xa450_0014, 15); // AI_BITRATE
    store(&mut code, 0xa450_0000, AUDIO_BUF_PHYS);
    store(&mut code, 0xa450_0004, 0x800);

    // Unmask AI (bit 2), VI (bit 3), DP (bit 5) interrupts in MI_MASK
    store(&mut code, 0xa430_000c, 0x20 | 0x80 | 0x800);

    // Enable CPU interrupts (Status: IE | IM2)
    code.extend([
        lui(S0, FRAME_COUNTER_VA >> 16),
        lui(S1, DISPLAY_LIST_VA >> 16),
        ori(
            S1,
            S1,
            (DISPLAY_LIST_VA & 0xffff) + (moving_rect_word_index as u32) * 4,
        ),
        lui(T1, 0x0000),
        ori(T1, T1, 0x0401),
        mtc0(T1, 12),
    ]);

    // Main loop: wait for VI interrupt to increment FRAME_COUNTER, then patch
    // the moving bar's X coordinates in the RDP display list.
    // x0 = 16 + ((frame * 4) & 0xff), x1_excl = x0 + 32 (stays inside 16..304)
    let loop_top = code.len();
    code.extend([
        // T2 = last_seen frame count
        lw(T2, 0, S0),
        // spin until frame_counter != T2
        lw(T3, 0, S0),
        beq(T3, T2, -2),
        NOP,
        // Compute x0 = 16 + ((T3 << 2) & 0xff)
        sll(T4, T3, 2),
        andi(T4, T4, 0x00ff),
        addiu(T4, T4, 16),
        // xl = (x0 + 31) << 2; yl = 223 << 2 = 0x37c
        addiu(T5, T4, 31),
        sll(T5, T5, 14), // (x0 + 31) << 2 << 12
        lui(T0, 0xf600),
        or(T0, T0, T5),
        ori(T0, T0, 223 << 2),
        sw(T0, 0, S1),
        // xh = x0 << 2; yh = 192 << 2 = 0x300
        sll(T5, T4, 14), // x0 << 2 << 12
        ori(T5, T5, 192 << 2),
        sw(T5, 4, S1),
    ]);
    let back = (loop_top as i32) - (code.len() as i32) - 1;
    code.extend([beq(ZERO, ZERO, back), NOP]);
    code
}

fn handler_code(dl_byte_len: u32) -> Vec<u32> {
    let mut code = vec![lui(K0, 0xa430), lw(S2, 8, K0)];
    let mut on = |bit: u32, body: Vec<u32>| {
        code.extend([
            andi(K1, S2, 1 << bit),
            beq(K1, ZERO, body.len() as i32 + 1),
            NOP,
        ]);
        code.extend(body);
    };

    // AI (bit 2): acknowledge and re-queue audio buffer
    on(
        2,
        vec![
            lui(K0, 0xa450),
            sw(ZERO, 0x0c, K0),
            lui(K1, AUDIO_BUF_PHYS >> 16),
            sw(K1, 0x00, K0),
            ori(K1, ZERO, 0x800),
            sw(K1, 0x04, K0),
        ],
    );

    // VI (bit 3): acknowledge VI, increment frame counter, submit RDP display list
    on(
        3,
        vec![
            lui(K0, 0xa440),
            sw(ZERO, 0x10, K0), // VI_CURRENT = 0 acknowledges VI interrupt
            // Increment frame counter at FRAME_COUNTER_VA
            lui(K0, FRAME_COUNTER_VA >> 16),
            lw(K1, 0, K0),
            addiu(K1, K1, 1),
            sw(K1, 0, K0),
            // Submit RDP display list (DPC_STATUS clr_xbus, DPC_START, DPC_END)
            lui(K0, 0xa410),
            ori(K1, ZERO, 1),
            sw(K1, 0x0c, K0),
            lui(K1, DISPLAY_LIST_PHYS >> 16),
            sw(K1, 0x00, K0),
            addiu(K1, K1, dl_byte_len as i32),
            sw(K1, 0x04, K0),
        ],
    );

    // DP (bit 5): acknowledge DP interrupt via MI_MODE
    on(
        5,
        vec![lui(K0, 0xa430), ori(K1, ZERO, 0x800), sw(K1, 0x00, K0)],
    );

    code.extend([ERET, NOP]);
    code
}

/// Build a valid big-endian `.z64` N64 ROM carrying an uncompressed MIPS ELF32
/// payload at `0x1000` (bootable via `fn64_session::PreparedRom::discover`).
pub fn build_synthetic_rom() -> Vec<u8> {
    let (dl, moving_idx) = initial_display_list();
    let dl_byte_len = (dl.len() * 4) as u32;
    let boot = boot_code(&dl, moving_idx);
    let handler = handler_code(dl_byte_len);

    let mut rom = vec![0u8; ROM_LEN];
    // Standard .z64 big-endian header
    rom[0x00..0x04].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
    rom[0x08..0x0c].copy_from_slice(&ENTRY.to_be_bytes());
    rom[0x20..0x34].copy_from_slice(b"FN64 ANDROID POC    ");
    rom[0x3b..0x3f].copy_from_slice(b"NTSE");

    // 32-bit big-endian MIPS ET_EXEC ELF header at 0x1000
    let elf = &mut rom[ELF_ROM_OFFSET..];
    elf[0x00..0x04].copy_from_slice(b"\x7fELF");
    elf[0x04] = 1; // ELFCLASS32
    elf[0x05] = 2; // ELFDATA2MSB
    elf[0x06] = 1; // EV_CURRENT
    elf[0x10..0x12].copy_from_slice(&2u16.to_be_bytes()); // ET_EXEC
    elf[0x12..0x14].copy_from_slice(&8u16.to_be_bytes()); // EM_MIPS
    elf[0x14..0x18].copy_from_slice(&1u32.to_be_bytes()); // EV_CURRENT
    elf[0x18..0x1c].copy_from_slice(&ENTRY.to_be_bytes()); // e_entry
    elf[0x1c..0x20].copy_from_slice(&0x40u32.to_be_bytes()); // e_phoff
    elf[0x28..0x2a].copy_from_slice(&52u16.to_be_bytes()); // e_ehsize
    elf[0x2a..0x2c].copy_from_slice(&32u16.to_be_bytes()); // e_phentsize
    elf[0x2c..0x2e].copy_from_slice(&1u16.to_be_bytes()); // e_phnum

    // Single PT_LOAD program header at elf+0x40
    let ph = &mut elf[0x40..0x60];
    ph[0x00..0x04].copy_from_slice(&1u32.to_be_bytes()); // PT_LOAD
    ph[0x04..0x08].copy_from_slice(&(CODE_ELF_OFFSET as u32).to_be_bytes()); // p_offset
    ph[0x08..0x0c].copy_from_slice(&ENTRY.to_be_bytes()); // p_vaddr
    ph[0x0c..0x10].copy_from_slice(&ENTRY.to_be_bytes()); // p_paddr
    ph[0x10..0x14].copy_from_slice(&(SEGMENT_LEN as u32).to_be_bytes()); // p_filesz
    ph[0x14..0x18].copy_from_slice(&(SEGMENT_LEN as u32).to_be_bytes()); // p_memsz
    ph[0x18..0x1c].copy_from_slice(&5u32.to_be_bytes()); // PF_R | PF_X
    ph[0x1c..0x20].copy_from_slice(&8u32.to_be_bytes()); // p_align

    // Place boot code at ENTRY and exception handler at HANDLER
    let mut place = |va: u32, words: &[u32]| {
        let base = CODE_ROM_OFFSET + (va - ENTRY) as usize;
        for (idx, word) in words.iter().enumerate() {
            let at = base + idx * 4;
            rom[at..at + 4].copy_from_slice(&word.to_be_bytes());
        }
    };
    place(ENTRY, &boot);
    place(HANDLER, &handler);

    rom
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::SilentAudioBackend;
    use fn64_session::headless::{boot_rom, BootOptions, SaveTypeChoice};

    #[test]
    fn synthetic_rom_boots_and_renders_animated_color_bars() {
        let handle = std::thread::Builder::new()
            .name("android-poc-synthetic-test".into())
            .stack_size(8 * 1024 * 1024)
            .spawn(|| {
                let rom = build_synthetic_rom();
                let info = boot_rom(
                    rom,
                    BootOptions {
                        save_type: SaveTypeChoice::None,
                        audio: Some(Box::new(SilentAudioBackend::new())),
                        log_tag: "android-poc-test",
                        wait_pc_telemetry: false,
                        host_kernel: false,
                        save_storage: None,
                        diag_entry_count: None,
                        diag_ipl3_stage2: false,
                        caches: fn64_runtime::CacheModel::Coherent,
                    },
                    None,
                );
                assert_eq!(info.cart_id, "NTSE");

                let interval = fn64_abi::vi_field_interval().unwrap_or(1_562_500);
                let mut frames: Vec<(usize, usize, Vec<u8>)> = Vec::new();
                for _ in 0..8 {
                    let target = fn64_abi::sim_time().saturating_add(interval);
                    let _ = fn64_abi::advance_virtual_time(target);
                    for _ in 0..256 {
                        if !fn64_abi::run_one_step() {
                            break;
                        }
                    }
                    if let Some(fn64_abi::PresentedPostViFieldDelivery::Ready { field, .. }) =
                        fn64_abi::take_presented_post_vi_field()
                    {
                        assert!(field.width() >= 320, "unexpected width {}", field.width());
                        assert!(
                            field.height() >= 200,
                            "unexpected height {}",
                            field.height()
                        );
                        frames.push((
                            field.width() as usize,
                            field.height() as usize,
                            field.rgba8().to_vec(),
                        ));
                    }
                }
                let _ = fn64_abi::teardown_and_reset_session();
                assert!(
                    frames.len() >= 4,
                    "expected >= 4 rendered post-VI frames, got {}",
                    frames.len()
                );
                // Verify non-uniform multi-color pixels (white bar vs red bar)
                let (w, h, ref last) = frames[frames.len() - 1];
                let sample_y = h / 4;
                let white_x = w / 16; // bar 0 (white)
                let red_x = (w * 11) / 16; // bar 5 (red)
                let white_px =
                    &last[(sample_y * w + white_x) * 4..(sample_y * w + white_x) * 4 + 4];
                let red_px = &last[(sample_y * w + red_x) * 4..(sample_y * w + red_x) * 4 + 4];
                assert!(
                    white_px[0] > 200 && white_px[1] > 200 && white_px[2] > 200,
                    "white={white_px:?} at ({white_x},{sample_y}) in {w}x{h}"
                );
                assert!(
                    red_px[0] > 180 && red_px[1] < 80 && red_px[2] < 80,
                    "red={red_px:?} at ({red_x},{sample_y}) in {w}x{h}"
                );
                // Verify frame animation moved the amber bar
                assert_ne!(
                    frames[1].2,
                    frames[frames.len() - 1].2,
                    "animated bar should differ between early and later VI fields"
                );
            })
            .expect("spawn test thread");
        handle.join().expect("synthetic ROM test panicked");
    }
}

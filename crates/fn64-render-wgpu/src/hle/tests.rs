use fn64_render::{
    DpFullSyncStatus, FrameStatus, OsTask, RenderBackend, RenderConfig, UcodeDigest, M_GFXTASK,
};
use fn64_runtime::{
    rsp::RspMemorySnapshot, RdramAddr, RdramView, RdramViewMut, RspMemory, TvType,
    RSP_MEMORY_BANK_SIZE,
};

use crate::production::WgpuBackend;

use super::{
    catalog, lower_display_list, lower_display_list_for_presentation, GraphicsHleCatalog,
    GraphicsHleOutcome, HleFallbackReason, KnownGraphicsUcode,
};

fn write_dl_words(rdram: &mut [u8], base_addr: u32, pairs: &[(u32, u32)]) {
    let mut view = RdramViewMut::from_storage(rdram);
    let mut off = base_addr;
    for &(w0, w1) in pairs {
        view.write_u32(RdramAddr::from_offset(off), w0);
        view.write_u32(RdramAddr::from_offset(off + 4), w1);
        off += 8;
    }
}

fn make_task(imem_addr: u32, dl_addr: u32) -> OsTask {
    OsTask {
        task_type: M_GFXTASK,
        flags: 0,
        ucode_boot: 0,
        ucode_boot_size: 0,
        ucode: imem_addr,
        ucode_size: RSP_MEMORY_BANK_SIZE as u32,
        ucode_data: 0,
        ucode_data_size: 0,
        dram_stack: 0,
        dram_stack_size: 0,
        output_buff: 0,
        output_buff_size: 0,
        data_ptr: dl_addr,
        data_size: 0,
    }
}

fn make_rsp_memory(imem: &[u8; RSP_MEMORY_BANK_SIZE]) -> RspMemory {
    RspMemory::from_snapshot(RspMemorySnapshot::from_complete_banks(
        [0u8; RSP_MEMORY_BANK_SIZE],
        *imem,
        1,
    ))
}

fn fill_mode_setothermode_h(f3dex2: bool) -> (u32, u32) {
    // CycleType::Fill = 3 at bit shift 20 (length 2) in other_mode_h.
    let val = 3u32 << 20;
    if f3dex2 {
        // F3DEX2 G_SETOTHERMODE_H (0xe3): sft = 32 - len - shift = 32 - 2 - 20 = 10, len-1 = 1
        ((0xe3u32 << 24) | (10 << 8) | 1, val)
    } else {
        // Fast3D/F3DEX G_SETOTHERMODE_H (0xba): shift = 20, len = 2
        ((0xbau32 << 24) | (20 << 8) | 2, val)
    }
}

fn cmd_dl(f3dex2: bool, push: bool, segmented_target: u32) -> (u32, u32) {
    let op: u32 = if f3dex2 { 0xde } else { 0x06 };
    let flag: u32 = if push { 0 } else { 1 };
    ((op << 24) | (flag << 16), segmented_target)
}

fn cmd_enddl(f3dex2: bool) -> (u32, u32) {
    let op: u32 = if f3dex2 { 0xdf } else { 0xb8 };
    (op << 24, 0)
}

fn cmd_setcimg_rgba16(width: u32, addr: u32) -> (u32, u32) {
    // fmt=0 (RGBA), size=2 (16b)
    let w0 = (0xffu32 << 24) | (2 << 19) | ((width - 1) & 0x3ff);
    (w0, addr)
}

fn cmd_setcimg_rgba32(width: u32, addr: u32) -> (u32, u32) {
    // fmt=0 (RGBA), size=3 (32b)
    let w0 = (0xffu32 << 24) | (3 << 19) | ((width - 1) & 0x3ff);
    (w0, addr)
}

fn cmd_setscissor(ulx: u32, uly: u32, lrx: u32, lry: u32) -> (u32, u32) {
    let w0 = (0xedu32 << 24) | ((ulx * 4) << 12) | (uly * 4);
    let w1 = ((lrx * 4) << 12) | (lry * 4);
    (w0, w1)
}

fn cmd_setfillcolor(color: u32) -> (u32, u32) {
    (0xf7u32 << 24, color)
}

fn cmd_fillrect(ulx: u32, uly: u32, lrx_inclusive: u32, lry_inclusive: u32) -> (u32, u32) {
    let w0 = (0xf6u32 << 24) | ((lrx_inclusive * 4) << 12) | (lry_inclusive * 4);
    let w1 = ((ulx * 4) << 12) | (uly * 4);
    (w0, w1)
}

fn cmd_fullsync() -> (u32, u32) {
    (0xe9u32 << 24, 0)
}

#[test]
fn catalog_admits_exact_imem_digest_and_rejects_single_byte_mutation() {
    let mut catalog = GraphicsHleCatalog::new();
    assert!(catalog.is_empty());

    let mut imem = [0x11u8; RSP_MEMORY_BANK_SIZE];
    let digest = catalog.admit_imem_text(&imem, KnownGraphicsUcode::F3dEx2);
    assert_eq!(catalog.len(), 1);
    assert_eq!(catalog.identify(digest), Some(KnownGraphicsUcode::F3dEx2));
    assert_eq!(
        catalog.identify_imem(&imem),
        (digest, Some(KnownGraphicsUcode::F3dEx2))
    );

    // Re-admitting same digest with same family is idempotent.
    catalog.admit_digest(digest, KnownGraphicsUcode::F3dEx2);
    assert_eq!(catalog.len(), 1);

    // 1-byte mutation must miss.
    imem[RSP_MEMORY_BANK_SIZE - 1] ^= 0x01;
    let (mutated_digest, found) = catalog.identify_imem(&imem);
    assert_ne!(mutated_digest, digest);
    assert_eq!(found, None);
}

#[test]
#[should_panic(expected = "cannot map to two graphics microcode families")]
fn catalog_rejects_conflicting_ucode_family_for_same_digest() {
    let mut catalog = GraphicsHleCatalog::new();
    let digest = UcodeDigest::from_text(&[0x5au8; RSP_MEMORY_BANK_SIZE]);
    catalog.admit_digest(digest, KnownGraphicsUcode::Fast3D);
    catalog.admit_digest(digest, KnownGraphicsUcode::F3dEx2);
}

#[test]
fn lower_display_list_handles_independently_authored_legacy_and_modern_families() {
    // Legacy family fixture: raw wire words authored directly for Fast3D / F3DEX / legacy S2DEX
    // (G_DL=0x06, G_ENDDL=0xb8, G_MOVEWORD=0xbc, G_SETOTHERMODE_H=0xba).
    for ucode in [
        KnownGraphicsUcode::Fast3D,
        KnownGraphicsUcode::F3dEx,
        KnownGraphicsUcode::S2dEx,
    ] {
        let mut rdram = vec![0u8; 0x20_000];
        // Subroutine at 0x2000:
        write_dl_words(
            &mut rdram,
            0x2000,
            &[
                (0xff10_000f, 0x0200_0400), // G_SETCIMG RGBA16 w=16 seg2+0x400
                (0xed00_0000, 0x0004_0020), // G_SETSCISSOR 0,0..16,8
                (0xba00_1402, 0x0030_0000), // legacy G_SETOTHERMODE_H shift=20 len=2 CycleType::Fill
                (0xf700_0000, 0xf801_f801), // G_SETFILLCOLOR
                (0xf603_c01c, 0x0000_0000), // G_FILLRECT 0,0..15,7
                (0xb800_0000, 0x0000_0000), // legacy G_ENDDL
            ],
        );
        // Main DL at 0x1000:
        write_dl_words(
            &mut rdram,
            0x1000,
            &[
                (0x0000_0000, 0x0000_0000), // G_NOOP
                (0xbc00_0806, 0x0001_0000), // legacy G_MOVEWORD index=0x06 offset=8 (seg 2)
                (0x0600_0000, 0x0000_2000), // legacy G_DL push=0 -> 0x2000
                (0xe900_0000, 0x0000_0000), // G_RDPFULLSYNC
                (0xb800_0000, 0x0000_0000), // legacy G_ENDDL
            ],
        );

        let lowered =
            lower_display_list(ucode, &rdram, &make_task(0x0000, 0x1000)).expect("legacy lower");
        assert_eq!(lowered.ucode(), ucode);
        assert_eq!(lowered.dp_full_sync(), DpFullSyncStatus::Reached);
        assert_eq!(lowered.rdp_words().len(), 12);
        assert_eq!(lowered.rdp_words()[1], 0x010400);
        assert_eq!(lowered.rdp_words()[4] & 0x00ff_ffff, 3u32 << 20);
    }

    // Modern family fixture: raw wire words authored directly for F3DEX2 / S2DEX2
    // (G_DL=0xde, G_ENDDL=0xdf, G_MOVEWORD=0xdb, G_SETOTHERMODE_H=0xe3).
    for ucode in [KnownGraphicsUcode::F3dEx2, KnownGraphicsUcode::S2dEx2] {
        let mut rdram = vec![0u8; 0x20_000];
        write_dl_words(
            &mut rdram,
            0x2000,
            &[
                (0xff10_000f, 0x0200_0400), // G_SETCIMG RGBA16 w=16 seg2+0x400
                (0xed00_0000, 0x0004_0020), // G_SETSCISSOR 0,0..16,8
                (0xe300_0a01, 0x0030_0000), // modern G_SETOTHERMODE_H sft=10 len-1=1 CycleType::Fill
                (0xf700_0000, 0xf801_f801), // G_SETFILLCOLOR
                (0xf603_c01c, 0x0000_0000), // G_FILLRECT 0,0..15,7
                (0xdf00_0000, 0x0000_0000), // modern G_ENDDL
            ],
        );
        write_dl_words(
            &mut rdram,
            0x1000,
            &[
                (0x0000_0000, 0x0000_0000), // G_NOOP
                (0xdb06_0008, 0x0001_0000), // modern G_MOVEWORD index=0x06 offset=8 (seg 2)
                (0xde00_0000, 0x0000_2000), // modern G_DL push=0 -> 0x2000
                (0xe900_0000, 0x0000_0000), // G_RDPFULLSYNC
                (0xdf00_0000, 0x0000_0000), // modern G_ENDDL
            ],
        );

        let lowered =
            lower_display_list(ucode, &rdram, &make_task(0x0000, 0x1000)).expect("modern lower");
        assert_eq!(lowered.ucode(), ucode);
        assert_eq!(lowered.dp_full_sync(), DpFullSyncStatus::Reached);
        assert_eq!(lowered.rdp_words().len(), 12);
        assert_eq!(lowered.rdp_words()[1], 0x010400);
        assert_eq!(lowered.rdp_words()[4] & 0x00ff_ffff, 3u32 << 20);
    }
}

#[test]
fn lower_display_list_handles_texrect_continuation_and_rejects_standalone_rdphalf2() {
    let mut rdram = vec![0u8; 0x10_000];
    // Valid F3DEX2 G_TEXRECT + G_RDPHALF_1 (0xe1) + G_RDPHALF_2 (0xf1) + ENDDL
    write_dl_words(
        &mut rdram,
        0x1000,
        &[
            (0xe404_0040, 0x0000_0000),
            (0xe100_0000, 0x0010_0020),
            (0xf100_0000, 0x0400_0400),
            cmd_enddl(true),
        ],
    );
    let lowered = lower_display_list(
        KnownGraphicsUcode::F3dEx2,
        &rdram,
        &make_task(0, 0x1000),
    )
    .expect("valid texrect lowers");
    assert_eq!(lowered.rdp_words(), &[0x2404_0040, 0, 0x0010_0020, 0x0400_0400]);

    // Standalone F3DEX2 G_RDPHALF_2 (0xf1) must NOT pass through as raw RDP.
    write_dl_words(
        &mut rdram,
        0x2000,
        &[(0xf100_0000, 0x1234_5678), cmd_enddl(true)],
    );
    let err = lower_display_list(KnownGraphicsUcode::F3dEx2, &rdram, &make_task(0, 0x2000))
        .unwrap_err();
    assert_eq!(
        err,
        HleFallbackReason::UnsupportedGbiOpcode {
            ucode: KnownGraphicsUcode::F3dEx2,
            opcode: 0xf1,
        }
    );

    // Malformed G_TEXRECT without G_RDPHALF_1/2 returns MalformedTexRectContinuation.
    write_dl_words(
        &mut rdram,
        0x3000,
        &[
            (0xe404_0040, 0x0000_0000),
            cmd_fullsync(),
            cmd_enddl(true),
        ],
    );
    let err = lower_display_list(KnownGraphicsUcode::F3dEx2, &rdram, &make_task(0, 0x3000))
        .unwrap_err();
    assert_eq!(err, HleFallbackReason::MalformedTexRectContinuation);
}

#[test]
fn lower_display_list_for_presentation_handles_legacy_rdphalf2_cont_and_raw_texrect() {
    let mut rdram = vec![0u8; 0x10_000];
    let fast3d = catalog::PresentationUcodeProfile::standard(KnownGraphicsUcode::Fast3D);

    // Legacy Fast3D/F3DEX G_TEXRECT + G_RDPHALF_2 (0xb3) + G_RDPHALF_CONT (0xb2).
    write_dl_words(
        &mut rdram,
        0x1000,
        &[
            (0xe404_0040, 0x0000_0000),
            (0xb300_0000, 0x0010_0020),
            (0xb200_0000, 0x0400_0400),
            cmd_enddl(false),
        ],
    );
    let lowered = lower_display_list_for_presentation(
        fast3d,
        &rdram,
        &make_task(0, 0x1000),
        crate::state::OtherMode::POWER_ON,
        None,
        None,
    )
    .expect("legacy 0xb3+0xb2 texrect lowers in presentation mode");
    assert_eq!(
        lowered.rdp_words(),
        &[0x2404_0040, 0, 0x0010_0020, 0x0400_0400]
    );

    // Raw 128-bit gDPTextureRectangle (single 64-bit S/T + dSdX/dTdY continuation word).
    write_dl_words(
        &mut rdram,
        0x2000,
        &[
            (0xe404_0040, 0x0000_0000),
            (0x0010_0020, 0x0400_0400),
            cmd_enddl(false),
        ],
    );
    let lowered = lower_display_list_for_presentation(
        fast3d,
        &rdram,
        &make_task(0, 0x2000),
        crate::state::OtherMode::POWER_ON,
        None,
        None,
    )
    .expect("raw 128-bit texrect lowers in presentation mode");
    assert_eq!(
        lowered.rdp_words(),
        &[0x2404_0040, 0, 0x0010_0020, 0x0400_0400]
    );

    // Truncated/malformed 0xb3 without 0xb2 must fail cleanly rather than
    // being misparsed as raw S/T coordinates.
    write_dl_words(
        &mut rdram,
        0x3000,
        &[
            (0xe404_0040, 0x0000_0000),
            (0xb300_0000, 0x0010_0020),
            cmd_enddl(false),
        ],
    );
    let err = lower_display_list_for_presentation(
        fast3d,
        &rdram,
        &make_task(0, 0x3000),
        crate::state::OtherMode::POWER_ON,
        None,
        None,
    )
    .unwrap_err();
    assert_eq!(err, HleFallbackReason::MalformedTexRectContinuation);
}

#[test]
fn lower_display_list_detects_call_stack_overflow_oob_and_unsupported_gbi() {
    let mut rdram = vec![0u8; 0x10_000];
    // Self-recursive G_DL call at 0x1000 -> exceeds 18-level stack.
    write_dl_words(&mut rdram, 0x1000, &[cmd_dl(true, true, 0x1000)]);
    assert_eq!(
        lower_display_list(KnownGraphicsUcode::F3dEx2, &rdram, &make_task(0, 0x1000)).unwrap_err(),
        HleFallbackReason::CallStackOverflow
    );

    // Out-of-bounds data_ptr.
    assert_eq!(
        lower_display_list(KnownGraphicsUcode::F3dEx2, &rdram, &make_task(0, 0x20_000)).unwrap_err(),
        HleFallbackReason::DisplayListOutOfBounds { pc: 0x20_000 }
    );

    // Unsupported GBI opcode (F3DEX2 G_TRI1 = 0x05).
    write_dl_words(&mut rdram, 0x2000, &[(0x0500_0204, 0), cmd_enddl(true)]);
    assert_eq!(
        lower_display_list(KnownGraphicsUcode::F3dEx2, &rdram, &make_task(0, 0x2000)).unwrap_err(),
        HleFallbackReason::UnsupportedGbiOpcode {
            ucode: KnownGraphicsUcode::F3dEx2,
            opcode: 0x05,
        }
    );

    // Malformed segment offset 0x0400 must NOT truncate to segment 0.
    write_dl_words(
        &mut rdram,
        0x3000,
        &[(0xdb06_0400, 0x0001_0000), cmd_enddl(true)],
    );
    assert_eq!(
        lower_display_list(KnownGraphicsUcode::F3dEx2, &rdram, &make_task(0, 0x3000)).unwrap_err(),
        HleFallbackReason::UnsupportedGbiOpcode {
            ucode: KnownGraphicsUcode::F3dEx2,
            opcode: 0xdb,
        }
    );

    // Invalid G_DL parameter byte (2, neither call=0 nor branch=1) must decline.
    write_dl_words(
        &mut rdram,
        0x4000,
        &[(0xde02_0000, 0x0000_2000), cmd_enddl(true)],
    );
    assert_eq!(
        lower_display_list(KnownGraphicsUcode::F3dEx2, &rdram, &make_task(0, 0x4000)).unwrap_err(),
        HleFallbackReason::UnsupportedGbiOpcode {
            ucode: KnownGraphicsUcode::F3dEx2,
            opcode: 0xde,
        }
    );
}

#[test]
fn wgpu_backend_process_task_executes_admitted_hle_rgba16_and_rgba32_bit_exact() {
    let (mut backend, _session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    backend
        .create(&RenderConfig {
            width: 16,
            height: 8,
            tv_type: TvType::Ntsc,
        })
        .expect("backend create");

    let imem = [0x42u8; RSP_MEMORY_BANK_SIZE];
    backend.admit_hle_imem_text(&imem, KnownGraphicsUcode::F3dEx2);

    let mut rdram = vec![0u8; 0x20_000];
    let mut rsp_mem = make_rsp_memory(&imem);

    // 1. RGBA16 full clear + partial overwrite at 0x10000 (16x8 = 256 bytes).
    let fb16_addr = 0x10000u32;
    let bg16: u16 = 0x07c1; // green
    let fg16: u16 = 0xf801; // red
    write_dl_words(
        &mut rdram,
        0x2000,
        &[
            cmd_setcimg_rgba16(16, fb16_addr),
            cmd_setscissor(0, 0, 16, 8),
            fill_mode_setothermode_h(true),
            cmd_setfillcolor((u32::from(bg16) << 16) | u32::from(bg16)),
            cmd_fillrect(0, 0, 15, 7),
            cmd_setfillcolor((u32::from(fg16) << 16) | u32::from(fg16)),
            cmd_fillrect(4, 2, 11, 5),
            cmd_fullsync(),
            cmd_enddl(true),
        ],
    );

    let status = backend
        .process_task(&mut rdram, &mut rsp_mem, &make_task(0x0000, 0x2000), 0)
        .expect("process_task ok");
    assert_eq!(status, FrameStatus::Complete);
    assert_eq!(backend.last_dp_full_sync(), DpFullSyncStatus::Reached);
    assert!(matches!(
        backend.last_hle_outcome(),
        Some(GraphicsHleOutcome::Executed {
            ucode: KnownGraphicsUcode::F3dEx2,
            dp_full_sync: DpFullSyncStatus::Reached,
            ..
        })
    ));

    let view = RdramView::from_storage(&rdram);
    for y in 0..8u32 {
        for x in 0..16u32 {
            let expected = if (4..=11).contains(&x) && (2..=5).contains(&y) {
                fg16
            } else {
                bg16
            };
            let got = view.read_u16(RdramAddr::from_offset(fb16_addr + (y * 16 + x) * 2));
            assert_eq!(got, expected, "RGBA16 mismatch at ({x}, {y})");
        }
    }

    // 2. RGBA32 fill at 0x12000 (16x8 = 512 bytes) via Fast3D.
    let imem_fast3d = [0x99u8; RSP_MEMORY_BANK_SIZE];
    backend.admit_hle_imem_text(&imem_fast3d, KnownGraphicsUcode::Fast3D);
    let mut rsp_mem_fast3d = make_rsp_memory(&imem_fast3d);

    let fb32_addr = 0x12000u32;
    let color32 = 0x1122_33ffu32;
    write_dl_words(
        &mut rdram,
        0x5000,
        &[
            cmd_setcimg_rgba32(16, fb32_addr),
            cmd_setscissor(0, 0, 16, 8),
            fill_mode_setothermode_h(false),
            cmd_setfillcolor(color32),
            cmd_fillrect(2, 1, 13, 6),
            cmd_fullsync(),
            cmd_enddl(false),
        ],
    );

    let status32 = backend
        .process_task(&mut rdram, &mut rsp_mem_fast3d, &make_task(0x4000, 0x5000), 0)
        .expect("process_task ok");
    assert_eq!(status32, FrameStatus::Complete);
    let view = RdramView::from_storage(&rdram);
    for y in 0..8u32 {
        for x in 0..16u32 {
            let expected = if (2..=13).contains(&x) && (1..=6).contains(&y) {
                color32
            } else {
                0
            };
            let got = view.read_u32(RdramAddr::from_offset(fb32_addr + (y * 16 + x) * 4));
            assert_eq!(got, expected, "RGBA32 mismatch at ({x}, {y})");
        }
    }
}

#[test]
fn intensity_hle_fill_publishes_one_byte_per_pixel() {
    let (mut backend, _session) = WgpuBackend::try_new().unwrap();
    backend.create(&RenderConfig::ntsc(16, 8)).unwrap();
    let imem = [0x42u8; RSP_MEMORY_BANK_SIZE];
    backend.admit_hle_imem_text(&imem, KnownGraphicsUcode::F3dEx2);
    let mut rdram = vec![0xabu8; 0x20_000];
    let mut rsp = make_rsp_memory(&imem);
    write_dl_words(
        &mut rdram,
        0x2000,
        &[
            (0xff48_000f, 0x0001_0000), // CI8
            cmd_setscissor(0, 0, 16, 8),
            fill_mode_setothermode_h(true),
            cmd_setfillcolor(0x1234_5678),
            cmd_fillrect(1, 0, 15, 7),
            cmd_fullsync(),
            cmd_enddl(true),
        ],
    );
    let status = backend
        .process_task(&mut rdram, &mut rsp, &make_task(0x0000, 0x2000), 0)
        .unwrap();
    assert_eq!(status, FrameStatus::Complete);
    let view = RdramView::from_storage(&rdram);
    for row in 0..8 {
        let start = 0x10000 + 16 * row;
        assert_eq!(view.read_u32(RdramAddr::from_offset(start)), 0xab34_5678);
        assert_eq!(view.read_u32(RdramAddr::from_offset(start + 12)), 0x1234_5678);
    }
    assert_eq!(view.read_u32(RdramAddr::from_offset(0x10080)), 0xabab_abab);
}

#[test]
fn wgpu_backend_process_task_falls_back_atomically_with_zero_rdram_mutation() {
    let (mut backend, _session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    backend
        .create(&RenderConfig {
            width: 16,
            height: 8,
            tv_type: TvType::Ntsc,
        })
        .expect("backend create");

    let admitted_imem = [0x77u8; RSP_MEMORY_BANK_SIZE];
    let unadmitted_imem = [0x88u8; RSP_MEMORY_BANK_SIZE];
    let admitted_digest = backend.admit_hle_imem_text(&admitted_imem, KnownGraphicsUcode::F3dEx2);
    let unadmitted_digest = UcodeDigest::from_text(&unadmitted_imem);

    let mut rdram = vec![0xabu8; 0x20_000];
    let mut rsp_admitted = make_rsp_memory(&admitted_imem);
    let mut rsp_unadmitted = make_rsp_memory(&unadmitted_imem);

    // Valid FillRectangle followed by a 4-bit color target.
    write_dl_words(
        &mut rdram,
        0x2000,
        &[
            cmd_setcimg_rgba16(16, 0x10000),
            cmd_setscissor(0, 0, 16, 8),
            fill_mode_setothermode_h(true),
            cmd_setfillcolor(0xf801_f801),
            cmd_fillrect(0, 0, 15, 7),
            (0xff40_000f, 0x0001_0000), // CI4 SetColorImage (0x3f) -> unsupported in HLE
            cmd_fullsync(),
            cmd_enddl(true),
        ],
    );

    let snapshot = rdram.clone();

    // Case 1: Unadmitted IMEM digest -> NeedsLle, zero RDRAM mutation.
    let status1 = backend
        .process_task(&mut rdram, &mut rsp_unadmitted, &make_task(0x1000, 0x2000), 0)
        .expect("process_task ok");
    assert_eq!(
        status1,
        FrameStatus::NeedsLle {
            ucode_sha256: unadmitted_digest.as_bytes(),
        }
    );
    assert_eq!(
        backend.last_hle_outcome(),
        Some(&GraphicsHleOutcome::FallbackToLle {
            digest: unadmitted_digest,
            reason: HleFallbackReason::UnadmittedDigest,
        })
    );
    assert_eq!(backend.last_dp_full_sync(), DpFullSyncStatus::NotReached);
    assert_eq!(rdram, snapshot, "unadmitted HLE must not mutate RDRAM");

    // Case 2: Admitted IMEM, valid FillRect followed by unsupported RDP opcode ->
    // NeedsLle, zero RDRAM mutation (two-phase atomicity).
    let status2 = backend
        .process_task(&mut rdram, &mut rsp_admitted, &make_task(0x0000, 0x2000), 0)
        .expect("process_task ok");
    assert_eq!(
        status2,
        FrameStatus::NeedsLle {
            ucode_sha256: admitted_digest.as_bytes(),
        }
    );
    assert_eq!(
        backend.last_hle_outcome(),
        Some(&GraphicsHleOutcome::FallbackToLle {
            digest: admitted_digest,
            reason: HleFallbackReason::UnsupportedRdpOpcode { opcode: 0x3f },
        })
    );
    assert_eq!(backend.last_dp_full_sync(), DpFullSyncStatus::NotReached);
    assert_eq!(
        rdram, snapshot,
        "declined HLE task must not commit partial FillRectangle writes to RDRAM"
    );

    // Case 3: Non-fill-cycle (CycleType::OneCycle = 0) FillRectangle declines atomically.
    write_dl_words(
        &mut rdram,
        0x3000,
        &[
            cmd_setcimg_rgba16(16, 0x10000),
            cmd_setscissor(0, 0, 16, 8),
            (0xef00_0000, 0x0000_0000), // CycleType::OneCycle
            cmd_setfillcolor(0xf801_f801),
            cmd_fillrect(0, 0, 15, 7),
            cmd_fullsync(),
            cmd_enddl(true),
        ],
    );
    let snapshot3 = rdram.clone();
    let status3 = backend
        .process_task(&mut rdram, &mut rsp_admitted, &make_task(0x0000, 0x3000), 0)
        .expect("process_task ok");
    assert_eq!(
        status3,
        FrameStatus::NeedsLle {
            ucode_sha256: admitted_digest.as_bytes(),
        }
    );
    assert_eq!(rdram, snapshot3);
}

#[test]
fn wgpu_backend_hle_injected_second_run_failure_is_atomic_and_preserves_state() {
    let (mut backend, _session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    backend
        .create(&RenderConfig {
            width: 16,
            height: 8,
            tv_type: TvType::Ntsc,
        })
        .expect("backend create");

    let imem = [0x55u8; RSP_MEMORY_BANK_SIZE];
    let digest = backend.admit_hle_imem_text(&imem, KnownGraphicsUcode::F3dEx2);
    let mut rsp_mem = make_rsp_memory(&imem);
    let mut rdram = vec![0x3cu8; 0x20_000];

    // Multi-target display list: run 0 fills 0x10000, run 1 fills 0x12000, plus SetZImage 0x18000.
    write_dl_words(
        &mut rdram,
        0x2000,
        &[
            (0xfe00_0000, 0x0001_8000), // G_SETZIMG 0x18000
            cmd_setcimg_rgba16(16, 0x10000),
            cmd_setscissor(0, 0, 16, 8),
            fill_mode_setothermode_h(true),
            cmd_setfillcolor(0x07c1_07c1),
            cmd_fillrect(0, 0, 15, 7),
            cmd_setcimg_rgba16(16, 0x12000),
            cmd_setfillcolor(0xf801_f801),
            cmd_fillrect(0, 0, 15, 7),
            cmd_fullsync(),
            cmd_enddl(true),
        ],
    );

    let rdram_before = rdram.clone();
    let status = backend
        .process_task_with_injected_run_failure(
            &mut rdram,
            &mut rsp_mem,
            &make_task(0x0000, 0x2000),
            Some(1),
        )
        .expect("process_task ok");
    assert_eq!(
        status,
        FrameStatus::NeedsLle {
            ucode_sha256: digest.as_bytes(),
        }
    );
    assert_eq!(
        rdram, rdram_before,
        "injected second-run failure must leave guest RDRAM 100% untouched"
    );
    assert_eq!(backend.last_dp_full_sync(), DpFullSyncStatus::NotReached);
    // Durable RDP state must remain unmutated (no SetZImage or SetColorImage leaked).
    assert_eq!(backend.rdp_state().z_image(), None);
    assert_eq!(backend.rdp_state().color_image(), None);
}

#[test]
fn wgpu_backend_hle_persists_rdp_state_across_tasks_and_resets_on_wrong_task() {
    let (mut backend, _session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    backend
        .create(&RenderConfig {
            width: 16,
            height: 8,
            tv_type: TvType::Ntsc,
        })
        .expect("backend create");

    let imem = [0x66u8; RSP_MEMORY_BANK_SIZE];
    backend.admit_hle_imem_text(&imem, KnownGraphicsUcode::F3dEx2);
    let mut rsp_mem = make_rsp_memory(&imem);
    let mut rdram = vec![0u8; 0x20_000];

    let fb_addr = 0x10000u32;
    let bg16: u16 = 0x07c1;
    let fg16: u16 = 0xf801;

    // Task 1: sets SetZImage, SetColorImage, SetScissor, SetOtherMode(Fill), fills green.
    write_dl_words(
        &mut rdram,
        0x2000,
        &[
            (0xfe00_0000, 0x0001_8000), // G_SETZIMG
            cmd_setcimg_rgba16(16, fb_addr),
            cmd_setscissor(0, 0, 16, 8),
            fill_mode_setothermode_h(true),
            cmd_setfillcolor((u32::from(bg16) << 16) | u32::from(bg16)),
            cmd_fillrect(0, 0, 15, 7),
            cmd_fullsync(),
            cmd_enddl(true),
        ],
    );
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(0x0000, 0x2000), 0)
            .expect("task 1 ok"),
        FrameStatus::Complete
    );
    assert_eq!(
        backend.rdp_state().z_image().map(|z| z.address().get()),
        Some(0x18000)
    );

    // Task 2: relies on durable carry-in SetColorImage/SetScissor/SetOtherMode from Task 1!
    write_dl_words(
        &mut rdram,
        0x3000,
        &[
            cmd_setfillcolor((u32::from(fg16) << 16) | u32::from(fg16)),
            cmd_fillrect(4, 2, 11, 5),
            cmd_fullsync(),
            cmd_enddl(true),
        ],
    );
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(0x0000, 0x3000), 0)
            .expect("task 2 ok"),
        FrameStatus::Complete
    );

    let view = RdramView::from_storage(&rdram);
    for y in 0..8u32 {
        for x in 0..16u32 {
            let expected = if (4..=11).contains(&x) && (2..=5).contains(&y) {
                fg16
            } else {
                bg16
            };
            assert_eq!(
                view.read_u16(RdramAddr::from_offset(fb_addr + (y * 16 + x) * 2)),
                expected,
                "carry-in HLE mismatch at ({x}, {y})"
            );
        }
    }

    // Wrong task type must reset last_dp_full_sync and last_hle_outcome before returning Err.
    let mut bad_task = make_task(0x0000, 0x3000);
    bad_task.task_type = 2; // M_AUDTASK
    assert!(backend
        .process_task(&mut rdram, &mut rsp_mem, &bad_task, 0)
        .is_err());
    assert_eq!(backend.last_dp_full_sync(), DpFullSyncStatus::NotReached);
    assert_eq!(backend.last_hle_outcome(), None);
}

#[test]
fn wgpu_backend_hle_uses_installed_layout_carries_into_raw_dpc_and_updates_hidden_coverage() {
    use fn64_render::{OwnedRawDpcCapture, OwnedRawDpcSubmission, RawDpcBackend};
    use fn64_render_ir::{
        CapturedGuestRead, DeferredGuestReadCapture, DpInterruptState, PhysicalMemoryLayout,
        TemporalBoundary,
    };

    // 8 MiB Expansion Pak RDRAM layout (strictly smaller than 16 MiB default).
    let rdram_size = 0x80_0000usize;
    let layout = PhysicalMemoryLayout::try_new(rdram_size as u32).unwrap();
    let (mut backend, mut session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    backend
        .create(&RenderConfig {
            width: 16,
            height: 8,
            tv_type: TvType::Ntsc,
        })
        .expect("backend create");

    let imem = [0x67u8; RSP_MEMORY_BANK_SIZE];
    backend.admit_hle_imem_text(&imem, KnownGraphicsUcode::F3dEx2);
    let mut rsp_mem = make_rsp_memory(&imem);
    let mut rdram = vec![0u8; rdram_size];

    let fb_addr = 0x10000u32;
    let make_capture = |words: Vec<u32>| {
        let end = 0x100u32 + (words.len() * 4) as u32;
        let submission = OwnedRawDpcSubmission::from_rdram_words(0x100, end, words).unwrap();
        OwnedRawDpcCapture::new(
            submission,
            layout,
            7,
            TemporalBoundary::new(1, DpInterruptState::Clear),
        )
    };

    let admitted_fabric = || {
        let mut fabric = fn64_runtime::DeviceFabric::new(
            fn64_runtime::rom::PiDma::new(fn64_runtime::rom::InMemoryRom::new(Vec::new())),
            fn64_runtime::FixedPiTiming(fn64_runtime::Cycles::new(0)),
        );
        fabric
            .request_dpc_submission(fn64_runtime::DpcSubmissionSource::Rdram, 0x100, 0x108)
            .unwrap()
            .expect("fresh fabric is never frozen");
        fabric
    };

    // Helper to execute + publish a raw-DPC packet on the live backend.
    let run_raw_dpc = |backend: &mut WgpuBackend,
                       session: &mut fn64_render::RawDpcAbiSession,
                       rdram: &mut [u8],
                       words: Vec<u32>| {
        let planned = backend
            .plan_raw_dpc(session.plan_request(make_capture(words)))
            .expect("plan_raw_dpc");
        let guest_capture = DeferredGuestReadCapture::new(
            planned
                .guest_read_plan()
                .reads()
                .iter()
                .map(|read| {
                    let mut buf = vec![0u8; read.range().len() as usize];
                    RdramView::from_storage(rdram).copy_logical_bytes(
                        RdramAddr::from_offset(read.range().start().get()),
                        &mut buf,
                    );
                    CapturedGuestRead::try_new(*read, buf).unwrap()
                })
                .collect(),
        );
        let bound = session
            .finalize_and_submit(planned, guest_capture)
            .expect("finalize_and_submit");
        let submission = bound.submission();
        let prepared = backend.execute_raw_dpc(bound).expect("execute_raw_dpc");
        let staged = backend.staged_guest_render_target_writes(submission);
        let committed = session
            .commit_guest_render_target_writes(prepared, staged)
            .expect("commit_guest_render_target_writes");
        let mut fabric = admitted_fabric();
        let token = fabric.pending_dpc_submission().unwrap().token;
        let ready = fabric.prepare_dpc_commit(token).unwrap();
        let capsule = session
            .seal_publication(committed, ready)
            .expect("seal_publication");
        backend.publish_raw_dpc(capsule);
    };

    // 1. Seed a live ColorTargetRegistry + resident target via raw-DPC with a 0-alpha
    //    fill (RGBA16 0x07c0 -> coverage = 0 in hidden_coverage) at 0x10000.
    run_raw_dpc(
        &mut backend,
        &mut session,
        &mut rdram,
        vec![
            (0x3fu32 << 24) | (2 << 19) | 15,
            fb_addr,
            (0x2du32 << 24),
            ((16 * 4) << 12) | (8 * 4),
            (0x2fu32 << 24) | (3 << 20),
            0,
            (0x37u32 << 24),
            0x07c0_07c0,
            (0x36u32 << 24) | ((15 * 4) << 12) | (7 * 4),
            0,
            (0x27u32 << 24),
            0,
        ],
    );
    assert_eq!(
        backend.color_targets_ref().expect("registry built").residents().len(),
        1
    );

    // 2. Inject a second-run failure during HLE touching 0x10000 + 0x12000:
    //    preexisting resident target and RDRAM must survive 100% intact.
    write_dl_words(
        &mut rdram,
        0x2000,
        &[
            cmd_setcimg_rgba16(16, fb_addr),
            cmd_setscissor(0, 0, 16, 8),
            fill_mode_setothermode_h(true),
            cmd_setfillcolor(0xf801_f801),
            cmd_fillrect(0, 0, 15, 7),
            cmd_setcimg_rgba16(16, 0x12000),
            cmd_fillrect(0, 0, 15, 7),
            cmd_fullsync(),
            cmd_enddl(true),
        ],
    );
    let fb_snapshot = {
        let mut buf = vec![0u8; 16 * 8 * 2];
        RdramView::from_storage(&rdram).copy_logical_bytes(RdramAddr::from_offset(fb_addr), &mut buf);
        buf
    };
    let status = backend
        .process_task_with_injected_run_failure(
            &mut rdram,
            &mut rsp_mem,
            &make_task(0x0000, 0x2000),
            Some(1),
        )
        .expect("injected failure ok");
    assert!(matches!(status, FrameStatus::NeedsLle { .. }));
    assert_eq!(
        backend.color_targets_ref().unwrap().residents().len(),
        1,
        "failed HLE must preserve preexisting resident target"
    );
    let fb_after_fail = {
        let mut buf = vec![0u8; 16 * 8 * 2];
        RdramView::from_storage(&rdram).copy_logical_bytes(RdramAddr::from_offset(fb_addr), &mut buf);
        buf
    };
    assert_eq!(fb_after_fail, fb_snapshot);

    // 3. Seed intermediate RGBA16 coverage (count=5, stored=4=0b100, MSB=1 ->
    //    visible alpha bit = 1, neither 0 nor FULL=8) on the target in
    //    hidden_coverage, then run a PARTIAL HLE fill on (0..=7, 0..=3)
    //    with the SAME visible color 0x07c1 (Fill sets FULL=8) while leaving
    //    (15, 7) untouched. Untouched (15, 7) MUST keep intermediate
    //    coverage=5, while touched (0, 0) MUST overwrite stale 5 with FULL=8!
    {
        let reg = backend.color_targets_mut().unwrap();
        let target_key = reg.residents()[0].key();
        let mut init_bytes = vec![0u8; 16 * 8 * 2];
        for chunk in init_bytes.chunks_exact_mut(2) {
            // Visible RGBA16 with LSB=1 matches Coverage::new(5) (stored=4, MSB=1).
            chunk.copy_from_slice(&0x07c1u16.to_be_bytes());
        }
        RdramViewMut::from_storage(&mut rdram)
            .write_logical_bytes(RdramAddr::from_offset(fb_addr), &init_bytes);
        let mut init_cov = crate::targets::ColorCoverageState::unknown(target_key.extent());
        for px in 0..(16 * 8) {
            init_cov.set_exact(px, crate::Coverage::new(5));
        }
        let pub_cov =
            crate::targets::HiddenCoveragePublication::try_new(target_key, &init_bytes, &init_cov)
                .unwrap();
        reg.commit_hle_target_write(target_key.range(), &pub_cov);
    }

    // Same visible color 0x07c1 on touched pixels (0..=7, 0..=3): if HLE failed
    // to publish touched coverage, the stale 0x07c1 marker would still match and
    // wrongly report Coverage::new(5) instead of Coverage::FULL (8).
    write_dl_words(
        &mut rdram,
        0x3000,
        &[
            cmd_setcimg_rgba16(16, fb_addr),
            cmd_setscissor(0, 0, 16, 8),
            fill_mode_setothermode_h(true),
            cmd_setfillcolor(0x07c1_07c1), // same visible 0x07c1, Fill sets FULL (8)
            cmd_fillrect(0, 0, 7, 3),      // partial fill: (15, 7) stays untouched!
            cmd_fullsync(),
            cmd_enddl(true),
        ],
    );
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(0x0000, 0x3000), 0)
            .expect("hle ok"),
        FrameStatus::Complete
    );
    assert_eq!(
        backend
            .rdp_state()
            .color_image()
            .expect("color_image set")
            .address()
            .layout(),
        layout,
        "HLE SetColorImage must carry the installed 8 MiB RDRAM layout"
    );
    {
        let reg = backend.color_targets_ref().unwrap();
        let untouched_off = (7 * 16 + 15) * 2;
        assert_eq!(
            reg.hidden_coverage_ref()
                .rgba16_coverage(fb_addr + untouched_off as u32, 0x07c1),
            crate::Coverage::new(5),
            "partial HLE fill must preserve intermediate RGBA16 hidden coverage on untouched pixels"
        );
        assert_eq!(
            reg.hidden_coverage_ref().rgba16_coverage(fb_addr, 0x07c1),
            crate::Coverage::FULL,
            "same-color HLE fill must overwrite stale intermediate coverage with FULL"
        );
    }

    // 4. Follow-up raw-DPC packet WITHOUT another SetColorImage inherits HLE's
    //    ColorImage and succeeds with zero MemoryLayoutMismatch!
    run_raw_dpc(
        &mut backend,
        &mut session,
        &mut rdram,
        vec![
            (0x37u32 << 24),
            0xf801_f801,
            (0x36u32 << 24) | ((3 * 4) << 12) | (1 * 4),
            0,
            (0x27u32 << 24),
            0,
        ],
    );

    // Verify the resident published by step 4 has red (0xf801) at (0,0) from raw-DPC,
    // 0x07c1 with FULL coverage at (7,3) from HLE's partial fill, and 0x07c1 with
    // preserved intermediate coverage=5 at untouched (15,7).
    let reg = backend.color_targets_ref().unwrap();
    let resident = reg.residents().first().expect("resident published by raw-DPC");
    let res_bytes = resident.device_bytes().device_bytes();
    assert_eq!(u16::from_be_bytes([res_bytes[0], res_bytes[1]]), 0xf801);
    let hle_px = (3 * 16 + 7) * 2;
    assert_eq!(
        u16::from_be_bytes([res_bytes[hle_px], res_bytes[hle_px + 1]]),
        0x07c1
    );
    assert_eq!(
        reg.hidden_coverage_ref()
            .rgba16_coverage(fb_addr + hle_px as u32, 0x07c1),
        crate::Coverage::FULL
    );
    let last_px = (7 * 16 + 15) * 2;
    assert_eq!(
        u16::from_be_bytes([res_bytes[last_px], res_bytes[last_px + 1]]),
        0x07c1
    );
    assert_eq!(
        reg.hidden_coverage_ref()
            .rgba16_coverage(fb_addr + last_px as u32, 0x07c1),
        crate::Coverage::new(5)
    );
}

#[test]
fn wgpu_backend_hle_rejects_misaligned_cimg_overhang_and_staging_budget() {
    let (mut backend, _session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    backend
        .create(&RenderConfig {
            width: 16,
            height: 8,
            tv_type: TvType::Ntsc,
        })
        .expect("backend create");

    let imem = [0x68u8; RSP_MEMORY_BANK_SIZE];
    let digest = backend.admit_hle_imem_text(&imem, KnownGraphicsUcode::F3dEx2);
    let mut rsp_mem = make_rsp_memory(&imem);
    let mut rdram = vec![0x22u8; 0x20_000];

    // 1. Misaligned SetColorImage address (0x10004, not 8-byte aligned) declines.
    write_dl_words(
        &mut rdram,
        0x2000,
        &[
            cmd_setcimg_rgba16(16, 0x10004),
            cmd_setscissor(0, 0, 16, 8),
            fill_mode_setothermode_h(true),
            cmd_setfillcolor(0xf801_f801),
            cmd_fillrect(0, 0, 15, 7),
            cmd_fullsync(),
            cmd_enddl(true),
        ],
    );
    let snap1 = rdram.clone();
    let s1 = backend
        .process_task(&mut rdram, &mut rsp_mem, &make_task(0x0000, 0x2000), 0)
        .expect("misaligned ok");
    assert_eq!(
        s1,
        FrameStatus::NeedsLle {
            ucode_sha256: digest.as_bytes(),
        }
    );
    assert_eq!(rdram, snap1);

    // 2. Only four 1024-pixel rows fit in the final 8 KiB.
    let w0_1024 = (0xffu32 << 24) | (2 << 19) | 1023;
    write_dl_words(
        &mut rdram,
        0x3000,
        &[
            (w0_1024, 0x1e000),
            cmd_setscissor(0, 0, 16, 8),
            fill_mode_setothermode_h(true),
            cmd_setfillcolor(0xf801_f801),
            cmd_fillrect(0, 0, 0, 0),
            cmd_fullsync(),
            cmd_enddl(true),
        ],
    );
    let snap2 = rdram.clone();
    let s2 = backend
        .process_task(&mut rdram, &mut rsp_mem, &make_task(0x0000, 0x3000), 0)
        .expect("maximum width ok");
    assert_eq!(
        s2,
        FrameStatus::NeedsLle {
            ucode_sha256: digest.as_bytes(),
        }
    );
    assert_eq!(
        backend.last_hle_outcome(),
        Some(&GraphicsHleOutcome::FallbackToLle {
            digest,
            reason: HleFallbackReason::ColorTargetPastInstalledRdram { address: 0x1e000 },
        })
    );
    assert_eq!(rdram, snap2);

    // 3. Staging budget exhaustion: 16x8 RGBA16 = 256 bytes > 64-byte test budget.
    write_dl_words(
        &mut rdram,
        0x4000,
        &[
            cmd_setcimg_rgba16(16, 0x10000),
            cmd_setscissor(0, 0, 16, 8),
            fill_mode_setothermode_h(true),
            cmd_setfillcolor(0xf801_f801),
            cmd_fillrect(0, 0, 15, 7),
            cmd_fullsync(),
            cmd_enddl(true),
        ],
    );
    let snap3 = rdram.clone();
    let s3 = backend
        .process_task_with_staging_budget(
            &mut rdram,
            &mut rsp_mem,
            &make_task(0x0000, 0x4000),
            64,
        )
        .expect("staging budget ok");
    assert_eq!(
        s3,
        FrameStatus::NeedsLle {
            ucode_sha256: digest.as_bytes(),
        }
    );
    assert_eq!(
        backend.last_hle_outcome(),
        Some(&GraphicsHleOutcome::FallbackToLle {
            digest,
            reason: HleFallbackReason::StagingBudgetExceeded,
        })
    );
    assert_eq!(rdram, snap3);
}

#[test]
#[ignore = "manual Metal release benchmark for exact-digest Graphics HLE process_task"]
fn bench_graphics_hle_process_task_320x240() {
    let (mut backend, _session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    backend
        .create(&RenderConfig {
            width: 320,
            height: 240,
            tv_type: TvType::Ntsc,
        })
        .expect("backend create");

    let imem = [0x33u8; RSP_MEMORY_BANK_SIZE];
    backend.admit_hle_imem_text(&imem, KnownGraphicsUcode::F3dEx2);

    let mut rdram = vec![0u8; 0x80_000];
    let mut rsp_mem = make_rsp_memory(&imem);

    let fb_addr = 0x10000u32;
    write_dl_words(
        &mut rdram,
        0x2000,
        &[
            cmd_setcimg_rgba16(320, fb_addr),
            cmd_setscissor(0, 0, 320, 240),
            fill_mode_setothermode_h(true),
            cmd_setfillcolor(0x07c1_07c1),
            cmd_fillrect(0, 0, 319, 239),
            cmd_setfillcolor(0xf801_f801),
            cmd_fillrect(40, 30, 279, 209),
            cmd_fullsync(),
            cmd_enddl(true),
        ],
    );
    let task = make_task(0x0000, 0x2000);

    // Warmup
    for _ in 0..10 {
        assert_eq!(
            backend
                .process_task(&mut rdram, &mut rsp_mem, &task, 0)
                .expect("process_task ok"),
            FrameStatus::Complete
        );
    }

    let frames = 180usize;
    let start = std::time::Instant::now();
    for _ in 0..frames {
        assert_eq!(
            backend
                .process_task(&mut rdram, &mut rsp_mem, &task, 0)
                .expect("process_task ok"),
            FrameStatus::Complete
        );
    }
    let elapsed = start.elapsed();
    eprintln!(
        "Graphics HLE 320x240 RGBA16 ({frames} tasks): total={:.3} ms, avg={:.3} ms/task",
        elapsed.as_secs_f64() * 1000.0,
        elapsed.as_secs_f64() * 1000.0 / frames as f64,
    );
}

#[test]
fn wgpu_backend_hle_texrect_tmem_load_and_combiner_bit_exact() {
    let mut rdram = vec![0u8; 256 * 1024];
    let imem_bytes = [0x61u8; RSP_MEMORY_BANK_SIZE];
    let mut rsp_mem = make_rsp_memory(&imem_bytes);

    let (mut backend, _session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    let _ = backend.create(&RenderConfig {
        width: 16,
        height: 8,
        tv_type: TvType::Ntsc,
    });
    backend.admit_hle_imem_text(&imem_bytes, KnownGraphicsUcode::F3dEx2);

    // Author a 4x4 RGBA16 texture in RDRAM at 0x20000 with distinct colors per pixel:
    // row 0: red, green, blue, white; rows 1..3: distinct patterns.
    let tex_addr = 0x20000u32;
    let texels: [u16; 16] = [
        0xf801, 0x07c1, 0x003f, 0xffff, // y=0
        0xffc1, 0x07ff, 0xf83f, 0x8421, // y=1
        0x8001, 0x0401, 0x0021, 0xc631, // y=2
        0xf801, 0xffc1, 0x07c1, 0x003f, // y=3
    ];
    {
        let mut view = RdramViewMut::from_storage(&mut rdram);
        for (i, &px) in texels.iter().enumerate() {
            view.write_logical_bytes(
                RdramAddr::from_offset(tex_addr + (i as u32) * 2),
                &px.to_be_bytes(),
            );
        }
    }

    let fb_addr = 0x10000u32;
    // G_SETCOMBINE: 1-cycle (0 - 0) * 0 + TEXEL0 (RGB & Alpha)
    let combine_w0: u32 = (0xfcu32 << 24) | (15u32 << 5) | 31u32;
    let combine_w1: u32 =
        (15u32 << 24) | (7u32 << 21) | (7u32 << 18) | (7u32 << 12) | (1u32 << 6) | 1u32;
    // OtherMode: 1-cycle opaque (rgb_dither=Disable, alpha_dither=Disable, cvg_dst=Full, point filter)
    let other_mode_1cyc_w0: u32 = (0xefu32 << 24) | (3u32 << 6) | (3u32 << 4);
    let other_mode_1cyc_w1: u32 = 2u32 << 8;

    write_dl_words(
        &mut rdram,
        0x2000,
        &[
            cmd_setcimg_rgba16(16, fb_addr),
            cmd_setscissor(0, 0, 16, 8),
            // Clear FB to black (0x0001)
            fill_mode_setothermode_h(true),
            cmd_setfillcolor(0x0001_0001),
            cmd_fillrect(0, 0, 15, 7),
            // Load 4x4 RGBA16 texture into TMEM word 0 via SetTImg + SetTile(7) + LoadSync + LoadBlock
            ((0xfdu32 << 24) | (2u32 << 19), tex_addr), // G_SETTIMG RGBA16, width=1
            ((0xf5u32 << 24) | (2u32 << 19), 7u32 << 24), // G_SETTILE tile=7 RGBA16 tmem=0
            (0xe600_0000, 0), // G_RDPLOADSYNC
            (0xf300_0000, (7u32 << 24) | (15u32 << 12) | 0x0800), // G_LOADBLOCK 16 texels, dxt=2048 (1 word/row)
            // Render tile 0: RGBA16, line=1 (8 bytes/row = 4 RGBA16 texels), tmem=0, clamp S/T
            ((0xf5u32 << 24) | (2u32 << 19) | (1u32 << 9), (2u32 << 18) | (2u32 << 8)),
            (0xf200_0000, (12u32 << 12) | 12u32), // G_SETTILESIZE 0..3 x 0..3
            (combine_w0, combine_w1),
            (other_mode_1cyc_w0, other_mode_1cyc_w1),
            // G_TEXRECT at (2, 1)..(6, 5) sampling (0,0)..(4,4)
            ((0xe4u32 << 24) | ((24u32) << 12) | 20u32, (8u32 << 12) | 4u32),
            (0xe100_0000, 0x0000_0000), // G_RDPHALF_1: S=0, T=0
            (0xf100_0000, (1024u32 << 16) | 1024u32), // G_RDPHALF_2: dsdx=1.0, dtdy=1.0
            // G_TEXRECTFLIP at (10, 1)..(14, 5) sampling transposed (0,0)..(4,4)
            ((0xe5u32 << 24) | ((56u32) << 12) | 20u32, (40u32 << 12) | 4u32),
            (0xe100_0000, 0x0000_0000),
            (0xf100_0000, (1024u32 << 16) | 1024u32),
            cmd_fullsync(),
            cmd_enddl(true),
        ],
    );

    let status = backend
        .process_task(&mut rdram, &mut rsp_mem, &make_task(0x0000, 0x2000), 0)
        .expect("process_task ok");
    assert_eq!(status, FrameStatus::Complete);
    assert_eq!(backend.last_dp_full_sync(), DpFullSyncStatus::Reached);
    assert!(
        backend.physical_tmem().generation() > 0,
        "HLE TMEM load must atomically advance durable PhysicalTmemState"
    );

    let mut fb_logical = vec![0u8; 16 * 8 * 2];
    RdramView::from_storage(&rdram)
        .copy_logical_bytes(RdramAddr::from_offset(fb_addr), &mut fb_logical);

    // Check normal TexRect at (2..6, 1..5): pixel (2+x, 1+y) == texels[y*4 + x]
    for y in 0..4usize {
        for x in 0..4usize {
            let idx = ((1 + y) * 16 + (2 + x)) * 2;
            let got = u16::from_be_bytes([fb_logical[idx], fb_logical[idx + 1]]);
            assert_eq!(
                got,
                texels[y * 4 + x],
                "TexRect pixel mismatch at ({}, {})",
                2 + x,
                1 + y
            );
        }
    }
    // Check flipped TexRectFlip at (10..14, 1..5): pixel (10+x, 1+y) == texels[x*4 + y]
    for y in 0..4usize {
        for x in 0..4usize {
            let idx = ((1 + y) * 16 + (10 + x)) * 2;
            let got = u16::from_be_bytes([fb_logical[idx], fb_logical[idx + 1]]);
            assert_eq!(
                got,
                texels[x * 4 + y],
                "TexRectFlip pixel mismatch at ({}, {})",
                10 + x,
                1 + y
            );
        }
    }
}

fn write_n64_identity_mtx(rdram: &mut [u8], addr: u32) {
    let mut bytes = [0u8; 64];
    // Integer part (first 32 bytes): diagonal = 1
    for i in 0..4usize {
        let off = (i * 4 + i) * 2;
        bytes[off..off + 2].copy_from_slice(&1i16.to_be_bytes());
    }
    RdramViewMut::from_storage(rdram).write_logical_bytes(RdramAddr::from_offset(addr), &bytes);
}

fn write_n64_vtx(rdram: &mut [u8], addr: u32, verts: &[(i16, i16, i16, [u8; 4])]) {
    let mut view = RdramViewMut::from_storage(rdram);
    for (i, &(x, y, z, rgba)) in verts.iter().enumerate() {
        let mut buf = [0u8; 16];
        buf[0..2].copy_from_slice(&x.to_be_bytes());
        buf[2..4].copy_from_slice(&y.to_be_bytes());
        buf[4..6].copy_from_slice(&z.to_be_bytes());
        buf[12..16].copy_from_slice(&rgba);
        view.write_logical_bytes(RdramAddr::from_offset(addr + (i as u32) * 16), &buf);
    }
}

#[test]
fn wgpu_backend_hle_gbi_3d_geometry_shaded_and_zbuffer_bit_exact() {
    let mut rdram = vec![0u8; 256 * 1024];
    let imem_bytes = [0x62u8; RSP_MEMORY_BANK_SIZE];
    let mut rsp_mem = make_rsp_memory(&imem_bytes);

    let (mut backend, _session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    let _ = backend.create(&RenderConfig {
        width: 16,
        height: 16,
        tv_type: TvType::Ntsc,
    });
    backend.admit_hle_imem_text(&imem_bytes, KnownGraphicsUcode::F3dEx2);

    let fb_addr = 0x10000u32;
    let z_addr = 0x18000u32;
    let mtx_addr = 0x20000u32;
    let vp_addr = 0x20080u32;
    let vtx_addr = 0x20100u32;

    write_n64_identity_mtx(&mut rdram, mtx_addr);
    // Standard N64 Vp_t for 16x16 framebuffer: X/Y in 14.2 quarter-pixels
    // (scale=[8*4, 8*4], trans=[8*4, 8*4]), Z in G_MAXZ/2 integer units (511).
    {
        let vals: [i16; 8] = [32, 32, 511, 0, 32, 32, 511, 0];
        let mut bytes = [0u8; 16];
        for (i, v) in vals.iter().enumerate() {
            bytes[i * 2..i * 2 + 2].copy_from_slice(&v.to_be_bytes());
        }
        RdramViewMut::from_storage(&mut rdram)
            .write_logical_bytes(RdramAddr::from_offset(vp_addr), &bytes);
    }

    // Two overlapping triangles:
    // - Near GREEN triangle (v0,v1,v2) at z = 0 (screen_z = 511*32 = 16352)
    // - Far RED triangle (v3,v4,v5) at z = 1 (screen_z = 1022*32 = 32704)
    // Drawn NEAR first, then FAR — Z-compare MUST keep GREEN at the overlap!
    // (Use identity MVP: vertices in clip space [-1, 1] directly via integer coords 0, ±1.)
    write_n64_vtx(
        &mut rdram,
        vtx_addr,
        &[
            // Near GREEN triangle (covers center (8,8))
            (0, 1, 0, [0, 255, 0, 255]),
            (-1, -1, 0, [0, 255, 0, 255]),
            (1, -1, 0, [0, 255, 0, 255]),
            // Far RED triangle (same footprint, farther z = 1)
            (0, 1, 1, [255, 0, 0, 255]),
            (-1, -1, 1, [255, 0, 0, 255]),
            (1, -1, 1, [255, 0, 0, 255]),
        ],
    );

    // G_SETCOMBINE: 1-cycle (0 - 0) * 0 + SHADE (RGB & Alpha)
    let combine_shade_w0: u32 = (0xfcu32 << 24) | (15u32 << 5) | 31u32;
    let combine_shade_w1: u32 =
        (15u32 << 24) | (7u32 << 21) | (7u32 << 18) | (7u32 << 12) | (4u32 << 6) | 4u32;
    // OtherMode: 1-cycle, Z_CMP (0x10) | Z_UPD (0x20) | CVG_DST_FULL (2 << 8)
    let om_z_w0: u32 = (0xefu32 << 24) | (3u32 << 4);
    let om_z_w1: u32 = 0x0010 | 0x0020 | (2u32 << 8);

    write_dl_words(
        &mut rdram,
        0x2000,
        &[
            // 1. Clear Z-buffer via FillRectangle to max far depth (0xfffc_fffc)
            cmd_setcimg_rgba16(16, z_addr),
            cmd_setscissor(0, 0, 16, 16),
            fill_mode_setothermode_h(true),
            cmd_setfillcolor(0xfffc_fffc),
            cmd_fillrect(0, 0, 15, 15),
            // 2. Clear color buffer to black (0x0001)
            cmd_setcimg_rgba16(16, fb_addr),
            cmd_setfillcolor(0x0001_0001),
            cmd_fillrect(0, 0, 15, 15),
            // 3. Bind Z-image, load identity projection & modelview, viewport, geometry mode
            ((0xfe << 24), z_addr), // G_SETZIMG
            ((0xda << 24) | (0x06 ^ 0x01), mtx_addr), // G_MTX PROJ | LOAD | NOPUSH
            ((0xda << 24) | (0x02 ^ 0x01), mtx_addr), // G_MTX MV | LOAD | NOPUSH
            ((0xdc << 24) | (1 << 19) | 0x08, vp_addr), // G_MOVEMEM G_MV_VIEWPORT
            // G_GEOMETRYMODE: clear all, set ZBUFFER (0x1) | SHADE (0x4) | SHADING_SMOOTH (0x20_0000)
            (0xd900_0000, 0x0020_0005),
            (combine_shade_w0, combine_shade_w1),
            (om_z_w0, om_z_w1),
            // G_VTX: load 6 vertices into slots 0..6 (n=6, v_end*2 = 12)
            ((0x01 << 24) | (6 << 12) | 12, vtx_addr),
            // G_TRI2: near GREEN (0,1,2) first, then far RED (3,4,5) second!
            (
                (0x06 << 24) | (0 << 16) | (2 << 8) | 4,
                (6 << 16) | (8 << 8) | 10,
            ),
            cmd_fullsync(),
            cmd_enddl(true),
        ],
    );

    let status = backend
        .process_task(&mut rdram, &mut rsp_mem, &make_task(0x0000, 0x2000), 0)
        .expect("process_task ok");
    assert_eq!(
        status,
        FrameStatus::Complete,
        "outcome={:?}",
        backend.last_hle_outcome()
    );
    assert_eq!(backend.last_dp_full_sync(), DpFullSyncStatus::Reached);

    let mut fb_logical = vec![0u8; 16 * 16 * 2];
    let mut z_logical = vec![0u8; 16 * 16 * 2];
    RdramView::from_storage(&rdram)
        .copy_logical_bytes(RdramAddr::from_offset(fb_addr), &mut fb_logical);
    RdramView::from_storage(&rdram)
        .copy_logical_bytes(RdramAddr::from_offset(z_addr), &mut z_logical);

    // Center pixel (8, 8) must be GREEN (0x07c1), NOT overwritten by the later far RED triangle!
    let center_idx = (8 * 16 + 8) * 2;
    let center_px = u16::from_be_bytes([fb_logical[center_idx], fb_logical[center_idx + 1]]);
    assert_eq!(
        center_px, 0x07c1,
        "Z-buffered near GREEN triangle must survive later far RED triangle at (8,8)"
    );
    let center_z = u16::from_be_bytes([z_logical[center_idx], z_logical[center_idx + 1]]);
    // Near triangle has ndc_z = 0 -> screen_z = 511 * 32 = 16352 -> 15.3 working_z = 16352 * 8 = 130816.
    let expected_z_visible = crate::depth_mode::encode_z(16352 * 8) << 2;
    assert_eq!(
        center_z, expected_z_visible,
        "Z-buffer at (8,8) must match exact encoded 18-bit depth for ndc_z=0"
    );
    // Corner pixel (0, 0) outside triangle must remain black (0x0001) and far Z (0xfffc).
    let corner_px = u16::from_be_bytes([fb_logical[0], fb_logical[1]]);
    let corner_z = u16::from_be_bytes([z_logical[0], z_logical[1]]);
    assert_eq!(corner_px, 0x0001);
    assert_eq!(corner_z, 0xfffc);
}

#[test]
fn wgpu_backend_hle_s2dex_and_s2dex2_bg_copy_and_obj_rectangle_bit_exact() {
    let mut rdram = vec![0u8; 256 * 1024];
    let imem_s2dex = [0x63u8; RSP_MEMORY_BANK_SIZE];
    let mut rsp_s2dex = make_rsp_memory(&imem_s2dex);

    let imem_s2dex2 = [0x64u8; RSP_MEMORY_BANK_SIZE];
    let mut rsp_s2dex2 = make_rsp_memory(&imem_s2dex2);

    let (mut backend, _session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    let _ = backend.create(&RenderConfig {
        width: 16,
        height: 8,
        tv_type: TvType::Ntsc,
    });
    backend.admit_hle_imem_text(&imem_s2dex, KnownGraphicsUcode::S2dEx);
    backend.admit_hle_imem_text(&imem_s2dex2, KnownGraphicsUcode::S2dEx2);

    // Author a 4x4 RGBA16 sprite texture at 0x20000
    let tex_addr = 0x20000u32;
    let texels: [u16; 16] = [
        0xf801, 0x07c1, 0x003f, 0xffff,
        0xffc1, 0x07ff, 0xf83f, 0x8421,
        0x8001, 0x0401, 0x0021, 0xc631,
        0x1111, 0x2223, 0x3335, 0x4447,
    ];
    {
        let mut view = RdramViewMut::from_storage(&mut rdram);
        for (i, &px) in texels.iter().enumerate() {
            view.write_logical_bytes(
                RdramAddr::from_offset(tex_addr + (i as u32) * 2),
                &px.to_be_bytes(),
            );
        }
    }

    // 1. Legacy S2DEX G_BG_COPY (0x02): uObjBg_t at 0x21000 drawing 4x4 at frame (2, 2)
    let bg_addr = 0x21000u32;
    {
        let mut bg = [0u8; 40];
        bg[0..2].copy_from_slice(&0u16.to_be_bytes()); // imageX = 0
        bg[2..4].copy_from_slice(&(4u16 * 4).to_be_bytes()); // imageW = 4<<2
        bg[4..6].copy_from_slice(&(2i16 * 4).to_be_bytes()); // frameX = 2<<2
        bg[6..8].copy_from_slice(&(4u16 * 4).to_be_bytes()); // frameW = 4<<2
        bg[8..10].copy_from_slice(&0u16.to_be_bytes()); // imageY = 0
        bg[10..12].copy_from_slice(&(4u16 * 4).to_be_bytes()); // imageH = 4<<2
        bg[12..14].copy_from_slice(&(2i16 * 4).to_be_bytes()); // frameY = 2<<2
        bg[14..16].copy_from_slice(&(4u16 * 4).to_be_bytes()); // frameH = 4<<2
        bg[16..20].copy_from_slice(&tex_addr.to_be_bytes()); // imagePtr
        bg[20..22].copy_from_slice(&0xfff4u16.to_be_bytes()); // G_BGLT_LOADTILE
        bg[22] = 0; // RGBA
        bg[23] = 2; // 16b
        RdramViewMut::from_storage(&mut rdram)
            .write_logical_bytes(RdramAddr::from_offset(bg_addr), &bg);
    }

    let fb_addr = 0x10000u32;
    // Copy-mode OtherMode (cycle_type = 2 << 20 = 0x0020_0000)
    let om_copy = (0xef20_0000u32, 0x0000_0000u32);
    write_dl_words(
        &mut rdram,
        0x2000,
        &[
            cmd_setcimg_rgba16(16, fb_addr),
            cmd_setscissor(0, 0, 16, 8),
            fill_mode_setothermode_h(false),
            cmd_setfillcolor(0x0001_0001),
            cmd_fillrect(0, 0, 15, 7),
            om_copy,
            (0x0200_0000, bg_addr), // Legacy S2DEX G_BG_COPY
            cmd_fullsync(),
            cmd_enddl(false), // Legacy S2DEX G_ENDDL = 0xb8
        ],
    );

    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_s2dex, &make_task(0x0000, 0x2000), 0)
            .expect("S2DEX process_task ok"),
        FrameStatus::Complete
    );

    let mut fb_logical = vec![0u8; 16 * 8 * 2];
    RdramView::from_storage(&rdram)
        .copy_logical_bytes(RdramAddr::from_offset(fb_addr), &mut fb_logical);
    for y in 0..4usize {
        for x in 0..4usize {
            let idx = ((2 + y) * 16 + (2 + x)) * 2;
            let got = u16::from_be_bytes([fb_logical[idx], fb_logical[idx + 1]]);
            assert_eq!(
                got,
                texels[y * 4 + x],
                "S2DEX G_BG_COPY mismatch at ({}, {})",
                2 + x,
                2 + y
            );
        }
    }

    // 2. Modern S2DEX2 G_OBJ_LDTX_RECT (0x07): uObjTxtrBlock (24B) + uObjSprite (24B) at 0x22000
    // Draw at (10, 2) with G_OBJ_FLAG_FLIPS (horizontal flip)!
    let ldtx_addr = 0x22000u32;
    {
        let mut buf = [0u8; 48];
        // uObjTxtrBlock (0..24): 4x4 RGBA16 = 32 bytes = 4 64-bit words -> tsize = 4 - 1 = 3.
        // flag = 1, mask = 0 -> unconditional load (`(status & 0) != 1`).
        buf[0..4].copy_from_slice(&0x0000_1033u32.to_be_bytes()); // G_OBJLT_TXTRBLOCK
        buf[4..8].copy_from_slice(&tex_addr.to_be_bytes());
        buf[8..10].copy_from_slice(&0u16.to_be_bytes()); // tmem = 0
        buf[10..12].copy_from_slice(&3u16.to_be_bytes()); // tsize = 64-bit words - 1 = 3
        buf[12..14].copy_from_slice(&0x0800u16.to_be_bytes()); // tline = dxt (1 word/row)
        buf[14..16].copy_from_slice(&0u16.to_be_bytes()); // sid = 0
        buf[16..20].copy_from_slice(&1u32.to_be_bytes()); // flag = 1 (always load when mask == 0)
        buf[20..24].copy_from_slice(&0u32.to_be_bytes()); // mask = 0
        // uObjSprite (24..48)
        buf[24..26].copy_from_slice(&(10i16 * 4).to_be_bytes()); // objX = 10<<2
        buf[26..28].copy_from_slice(&1024u16.to_be_bytes()); // scaleW = 1.0
        buf[28..30].copy_from_slice(&(4u16 * 32).to_be_bytes()); // imageW = 4<<5
        buf[32..34].copy_from_slice(&(2i16 * 4).to_be_bytes()); // objY = 2<<2
        buf[34..36].copy_from_slice(&1024u16.to_be_bytes()); // scaleH = 1.0
        buf[36..38].copy_from_slice(&(4u16 * 32).to_be_bytes()); // imageH = 4<<5
        buf[40..42].copy_from_slice(&1u16.to_be_bytes()); // imageStride = 1 (8 bytes)
        buf[42..44].copy_from_slice(&0u16.to_be_bytes()); // imageAdrs = 0
        buf[44] = 0; // RGBA
        buf[45] = 2; // 16b
        buf[46] = 0; // pal
        buf[47] = 1; // G_OBJ_FLAG_FLIPS
        RdramViewMut::from_storage(&mut rdram)
            .write_logical_bytes(RdramAddr::from_offset(ldtx_addr), &buf);
    }

    let combine_decal_w0: u32 = (0xfcu32 << 24) | (15u32 << 5) | 31u32;
    let combine_decal_w1: u32 =
        (15u32 << 24) | (7u32 << 21) | (7u32 << 18) | (7u32 << 12) | (1u32 << 6) | 1u32;
    write_dl_words(
        &mut rdram,
        0x3000,
        &[
            cmd_setcimg_rgba16(16, fb_addr),
            cmd_setscissor(0, 0, 16, 8),
            (combine_decal_w0, combine_decal_w1),
            ((0xefu32 << 24) | (3u32 << 6) | (3u32 << 4), 2u32 << 8), // 1-cycle opaque point, RGB/alpha dither off
            (0x0700_002f, ldtx_addr), // S2DEX2 G_OBJ_LDTX_RECT (exact 24-bit payload = 47)
            cmd_fullsync(),
            cmd_enddl(true), // S2DEX2 G_ENDDL = 0xdf
        ],
    );

    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_s2dex2, &make_task(0x0000, 0x3000), 0)
            .expect("S2DEX2 process_task ok"),
        FrameStatus::Complete
    );

    RdramView::from_storage(&rdram)
        .copy_logical_bytes(RdramAddr::from_offset(fb_addr), &mut fb_logical);
    for y in 0..4usize {
        for x in 0..4usize {
            let idx = ((2 + y) * 16 + (10 + x)) * 2;
            let got = u16::from_be_bytes([fb_logical[idx], fb_logical[idx + 1]]);
            let expected = texels[y * 4 + (3 - x)]; // horizontally flipped!
            assert_eq!(
                got,
                expected,
                "S2DEX2 G_OBJ_LDTX_RECT FLIPS mismatch at ({}, {})",
                10 + x,
                2 + y
            );
        }
    }

    // 3. Verify S2DEX2 strictness: wrong DMA payload (0 instead of 47) declines cleanly,
    //    and non-zero `mask` declines cleanly to LLE.
    write_dl_words(
        &mut rdram,
        0x3200,
        &[
            (0x0700_0000, ldtx_addr), // invalid w0 payload 0 (oracle requires 47)
            cmd_enddl(true),
        ],
    );
    assert!(matches!(
        backend
            .process_task(&mut rdram, &mut rsp_s2dex2, &make_task(0x0000, 0x3200), 0)
            .unwrap(),
        FrameStatus::NeedsLle { .. }
    ));
    // Non-zero mask on uObjTxtrBlock -> declines cleanly (status-cache dependent).
    RdramViewMut::from_storage(&mut rdram)
        .write_logical_bytes(RdramAddr::from_offset(ldtx_addr + 20), &1u32.to_be_bytes());
    write_dl_words(
        &mut rdram,
        0x3400,
        &[(0x0700_002f, ldtx_addr), cmd_enddl(true)],
    );
    assert!(matches!(
        backend
            .process_task(&mut rdram, &mut rsp_s2dex2, &make_task(0x0000, 0x3400), 0)
            .unwrap(),
        FrameStatus::NeedsLle { .. }
    ));
}

#[test]
fn wgpu_backend_hle_atomic_fallback_after_tmem_and_geometry_leaves_zero_mutation() {
    let mut rdram = vec![0u8; 256 * 1024];
    let imem_bytes = [0x65u8; RSP_MEMORY_BANK_SIZE];
    let mut rsp_mem = make_rsp_memory(&imem_bytes);

    let (mut backend, _session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    let _ = backend.create(&RenderConfig {
        width: 16,
        height: 8,
        tv_type: TvType::Ntsc,
    });
    let digest = backend.admit_hle_imem_text(&imem_bytes, KnownGraphicsUcode::F3dEx2);

    let tex_addr = 0x20000u32;
    RdramViewMut::from_storage(&mut rdram)
        .write_logical_bytes(RdramAddr::from_offset(tex_addr), &[0xffu8; 32]);

    // Valid TMEM LoadBlock + FillRect followed by unsupported G_SETCONVERT (0xec -> 0x2c)
    write_dl_words(
        &mut rdram,
        0x2000,
        &[
            cmd_setcimg_rgba16(16, 0x10000),
            cmd_setscissor(0, 0, 16, 8),
            fill_mode_setothermode_h(true),
            cmd_setfillcolor(0xf801_f801),
            cmd_fillrect(0, 0, 15, 7),
            ((0xfdu32 << 24) | (2u32 << 19), tex_addr),
            ((0xf5u32 << 24) | (2u32 << 19), 7u32 << 24),
            (0xe600_0000, 0),
            (0xf300_0000, (7u32 << 24) | (15u32 << 12) | 0x0800),
            (0xff40_000f, 0x0001_0000), // unsupported CI4 SetColorImage -> must abort atomically
            cmd_fullsync(),
            cmd_enddl(true),
        ],
    );

    let rdram_before = rdram.clone();
    let tmem_gen_before = backend.physical_tmem().generation();
    let rdp_state_before = backend.rdp_state().fork_for_decode();

    let status = backend
        .process_task(&mut rdram, &mut rsp_mem, &make_task(0x0000, 0x2000), 0)
        .expect("process_task ok");
    assert_eq!(
        status,
        FrameStatus::NeedsLle {
            ucode_sha256: digest.as_bytes(),
        }
    );
    assert_eq!(rdram, rdram_before, "declined HLE must not mutate RDRAM");
    assert_eq!(
        backend.physical_tmem().generation(),
        tmem_gen_before,
        "declined HLE must not mutate durable PhysicalTmemState"
    );
    assert_eq!(
        backend.rdp_state(),
        &rdp_state_before,
        "declined HLE must not mutate durable RdpState"
    );
}

#[test]
fn wgpu_backend_hle_z_buffer_coherent_across_hle_and_raw_dpc_both_directions() {
    let mut rdram = vec![0u8; 256 * 1024];
    let imem_bytes = [0x66u8; RSP_MEMORY_BANK_SIZE];
    let mut rsp_mem = make_rsp_memory(&imem_bytes);

    let (mut backend, _session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    let _ = backend.create(&RenderConfig {
        width: 16,
        height: 16,
        tv_type: TvType::Ntsc,
    });
    backend.admit_hle_imem_text(&imem_bytes, KnownGraphicsUcode::F3dEx2);

    let fb_addr = 0x10000u32;
    let z_addr = 0x18000u32;
    let mtx_addr = 0x20000u32;
    let vp_addr = 0x20080u32;
    let vtx_near = 0x20100u32;
    let vtx_far = 0x20200u32;

    write_n64_identity_mtx(&mut rdram, mtx_addr);
    {
        let vals: [i16; 8] = [32, 32, 511, 0, 32, 32, 511, 0];
        let mut bytes = [0u8; 16];
        for (i, v) in vals.iter().enumerate() {
            bytes[i * 2..i * 2 + 2].copy_from_slice(&v.to_be_bytes());
        }
        RdramViewMut::from_storage(&mut rdram)
            .write_logical_bytes(RdramAddr::from_offset(vp_addr), &bytes);
    }

    // Near GREEN triangle at z = 0 (working_z = 130816)
    write_n64_vtx(
        &mut rdram,
        vtx_near,
        &[
            (0, 1, 0, [0, 255, 0, 255]),
            (-1, -1, 0, [0, 255, 0, 255]),
            (1, -1, 0, [0, 255, 0, 255]),
        ],
    );
    // Far RED triangle at z = 1 (working_z = 261632)
    write_n64_vtx(
        &mut rdram,
        vtx_far,
        &[
            (0, 1, 1, [255, 0, 0, 255]),
            (-1, -1, 1, [255, 0, 0, 255]),
            (1, -1, 1, [255, 0, 0, 255]),
        ],
    );

    let combine_shade_w0: u32 = (0xfcu32 << 24) | (15u32 << 5) | 31u32;
    let combine_shade_w1: u32 =
        (15u32 << 24) | (7u32 << 21) | (7u32 << 18) | (7u32 << 12) | (4u32 << 6) | 4u32;
    let om_z_w0: u32 = (0xefu32 << 24) | (3u32 << 4);
    let om_z_w1: u32 = 0x0010 | 0x0020 | (2u32 << 8);

    // Task 1 (HLE -> raw): clear Z, draw near GREEN triangle.
    write_dl_words(
        &mut rdram,
        0x2000,
        &[
            cmd_setcimg_rgba16(16, z_addr),
            cmd_setscissor(0, 0, 16, 16),
            fill_mode_setothermode_h(true),
            cmd_setfillcolor(0xfffc_fffc),
            cmd_fillrect(0, 0, 15, 15),
            cmd_setcimg_rgba16(16, fb_addr),
            cmd_setfillcolor(0x0001_0001),
            cmd_fillrect(0, 0, 15, 15),
            (0xfe00_0000, z_addr),
            ((0xda << 24) | (0x06 ^ 0x01), mtx_addr),
            ((0xda << 24) | (0x02 ^ 0x01), mtx_addr),
            ((0xdc << 24) | (1 << 19) | 0x08, vp_addr),
            (0xd900_0000, 0x0020_0005),
            (combine_shade_w0, combine_shade_w1),
            (om_z_w0, om_z_w1),
            ((0x01 << 24) | (3 << 12) | 6, vtx_near),
            ((0x05 << 24) | (0 << 16) | (2 << 8) | 4, 0),
            cmd_fullsync(),
            cmd_enddl(true),
        ],
    );
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(0x0000, 0x2000), 0)
            .expect("task 1 ok"),
        FrameStatus::Complete
    );

    // Direction 1 (HLE -> raw): ColorTargetRegistry.depth_surface MUST hold the
    // authoritative depth cells that HLE wrote so raw-DPC sees them immediately.
    let extent = crate::targets::ColorTargetExtent::try_new(16, 16).unwrap();
    let reg_depth = backend
        .color_targets()
        .expect("HLE Z write must populate ColorTargetRegistry")
        .depth_surface(z_addr, extent)
        .expect("HLE Z write must publish DepthSurface into ColorTargetRegistry");
    assert_eq!(
        reg_depth[8 * 16 + 8].z,
        16352 * 8,
        "ColorTargetRegistry must hold exact 18-bit Z written by HLE"
    );

    // Direction 2 (raw -> HLE): Overwrite RDRAM Z bytes with stale 0xfffc (as if
    // raw-DPC never wrote Z back to RDRAM, while authoritative Z lives in
    // ColorTargetRegistry.depth_surface!). Now run an HLE task drawing the FAR
    // RED triangle without clearing Z. HLE MUST seed from ColorTargetRegistry
    // and reject the far RED triangle at (8, 8)!
    RdramViewMut::from_storage(&mut rdram).write_logical_bytes(
        RdramAddr::from_offset(z_addr),
        &vec![0xffu8, 0xfcu8].repeat(16 * 16),
    );
    write_dl_words(
        &mut rdram,
        0x3000,
        &[
            cmd_setcimg_rgba16(16, fb_addr),
            cmd_setscissor(0, 0, 16, 16),
            (0xfe00_0000, z_addr),
            ((0xda << 24) | (0x06 ^ 0x01), mtx_addr),
            ((0xda << 24) | (0x02 ^ 0x01), mtx_addr),
            ((0xdc << 24) | (1 << 19) | 0x08, vp_addr),
            (0xd900_0000, 0x0020_0005),
            (combine_shade_w0, combine_shade_w1),
            (om_z_w0, om_z_w1),
            ((0x01 << 24) | (3 << 12) | 6, vtx_far),
            ((0x05 << 24) | (0 << 16) | (2 << 8) | 4, 0),
            cmd_fullsync(),
            cmd_enddl(true),
        ],
    );
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(0x0000, 0x3000), 0)
            .expect("task 2 ok"),
        FrameStatus::Complete
    );

    let mut fb_logical = vec![0u8; 16 * 16 * 2];
    RdramView::from_storage(&rdram)
        .copy_logical_bytes(RdramAddr::from_offset(fb_addr), &mut fb_logical);
    let center_idx = (8 * 16 + 8) * 2;
    let center_px = u16::from_be_bytes([fb_logical[center_idx], fb_logical[center_idx + 1]]);
    assert_eq!(
        center_px, 0x07c1,
        "HLE must seed Z from ColorTargetRegistry (not stale RDRAM) and keep GREEN at (8,8)"
    );
}

#[test]
fn wgpu_backend_hle_gbi_declines_lighting_at_vtx_missing_viewport_rtt_and_bad_tlut() {
    let mut rdram = vec![0u8; 256 * 1024];
    let imem_bytes = [0x67u8; RSP_MEMORY_BANK_SIZE];
    let mut rsp_mem = make_rsp_memory(&imem_bytes);

    let (mut backend, _session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    let _ = backend.create(&RenderConfig {
        width: 16,
        height: 16,
        tv_type: TvType::Ntsc,
    });
    let digest = backend.admit_hle_imem_text(&imem_bytes, KnownGraphicsUcode::F3dEx2);

    let mtx_addr = 0x20000u32;
    let vp_addr = 0x20080u32;
    let vtx_addr = 0x20100u32;
    write_n64_identity_mtx(&mut rdram, mtx_addr);
    {
        let vals: [i16; 8] = [32, 32, 511, 0, 32, 32, 511, 0];
        let mut bytes = [0u8; 16];
        for (i, v) in vals.iter().enumerate() {
            bytes[i * 2..i * 2 + 2].copy_from_slice(&v.to_be_bytes());
        }
        RdramViewMut::from_storage(&mut rdram)
            .write_logical_bytes(RdramAddr::from_offset(vp_addr), &bytes);
    }
    write_n64_vtx(
        &mut rdram,
        vtx_addr,
        &[
            (0, 1, 0, [0, 255, 0, 255]),
            (-1, -1, 0, [0, 255, 0, 255]),
            (1, -1, 0, [0, 255, 0, 255]),
        ],
    );

    // Case 1: G_VTX without prior G_MOVEMEM viewport -> UnconfiguredViewport
    write_dl_words(
        &mut rdram,
        0x2000,
        &[
            ((0x01 << 24) | (3 << 12) | 6, vtx_addr),
            cmd_enddl(true),
        ],
    );
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(0x0000, 0x2000), 0)
            .unwrap(),
        FrameStatus::NeedsLle {
            ucode_sha256: digest.as_bytes()
        }
    );
    assert_eq!(
        backend.last_hle_outcome(),
        Some(&GraphicsHleOutcome::FallbackToLle {
            digest,
            reason: HleFallbackReason::UnconfiguredViewport,
        })
    );

    // Case 2: G_TEXTURE_GEN set during G_VTX, then cleared before G_TRI1 -> must decline at G_VTX!
    write_dl_words(
        &mut rdram,
        0x2200,
        &[
            ((0xdc << 24) | (1 << 19) | 0x08, vp_addr),
            (0xd900_0000, 0x0004_0004), // G_TEXTURE_GEN | G_SHADE
            ((0x01 << 24) | (3 << 12) | 6, vtx_addr),
            (0xd900_0000, 0x0000_0004), // clear G_TEXTURE_GEN before draw
            ((0x05 << 24) | (0 << 16) | (2 << 8) | 4, 0),
            cmd_enddl(true),
        ],
    );
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(0x0000, 0x2200), 0)
            .unwrap(),
        FrameStatus::NeedsLle {
            ucode_sha256: digest.as_bytes()
        }
    );

    // Case 3: Intra-task RTT overlap (FillRect to 0x10000 then LoadBlock from 0x10000) -> declines!
    write_dl_words(
        &mut rdram,
        0x2400,
        &[
            cmd_setcimg_rgba16(16, 0x10000),
            cmd_setscissor(0, 0, 16, 16),
            fill_mode_setothermode_h(true),
            cmd_setfillcolor(0xf801_f801),
            cmd_fillrect(0, 0, 15, 15),
            ((0xfdu32 << 24) | (2u32 << 19), 0x10000),
            ((0xf5u32 << 24) | (2u32 << 19), 7u32 << 24),
            (0xe600_0000, 0),
            (0xf300_0000, (7u32 << 24) | (15u32 << 12) | 0x0800),
            cmd_enddl(true),
        ],
    );
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(0x0000, 0x2400), 0)
            .unwrap(),
        FrameStatus::NeedsLle {
            ucode_sha256: digest.as_bytes()
        }
    );

    // Case 4: LoadTlut with unsupported 4-bit SetTextureImage -> declines cleanly matching raw-DPC!
    write_dl_words(
        &mut rdram,
        0x2600,
        &[
            (0xfdu32 << 24, 0x20000), // siz = 0 (Bits4)
            (0xf5u32 << 24, 7u32 << 24),
            (0xe600_0000, 0),
            (0xf000_0000, (7u32 << 24) | (15u32 << 14)),
            cmd_enddl(true),
        ],
    );
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(0x0000, 0x2600), 0)
            .unwrap(),
        FrameStatus::NeedsLle {
            ucode_sha256: digest.as_bytes()
        }
    );
}

fn write_n64_mtx_f32(rdram: &mut [u8], addr: u32, m: [[f32; 4]; 4]) {
    let mut bytes = [0u8; 64];
    for r in 0..4 {
        for c in 0..4 {
            let elem = r * 4 + c;
            let fixed = (m[r][c] * 65536.0).round() as i32;
            let int_part = (fixed >> 16) as i16;
            let frac_part = (fixed & 0xffff) as u16;
            bytes[elem * 2..elem * 2 + 2].copy_from_slice(&int_part.to_be_bytes());
            bytes[32 + elem * 2..32 + elem * 2 + 2].copy_from_slice(&frac_part.to_be_bytes());
        }
    }
    RdramViewMut::from_storage(rdram).write_logical_bytes(RdramAddr::from_offset(addr), &bytes);
}

fn write_n64_light(rdram: &mut [u8], addr: u32, rgb: [u8; 3], dir: [i8; 3]) {
    let mut bytes = [0u8; 16];
    bytes[0] = rgb[0];
    bytes[1] = rgb[1];
    bytes[2] = rgb[2];
    bytes[4] = rgb[0];
    bytes[5] = rgb[1];
    bytes[6] = rgb[2];
    bytes[8] = dir[0] as u8;
    bytes[9] = dir[1] as u8;
    bytes[10] = dir[2] as u8;
    RdramViewMut::from_storage(rdram).write_logical_bytes(RdramAddr::from_offset(addr), &bytes);
}

fn write_n64_vp_16x16(rdram: &mut [u8], vp_addr: u32) {
    let vals: [i16; 8] = [32, 32, 511, 0, 32, 32, 511, 0];
    let mut bytes = [0u8; 16];
    for (i, v) in vals.iter().enumerate() {
        bytes[i * 2..i * 2 + 2].copy_from_slice(&v.to_be_bytes());
    }
    RdramViewMut::from_storage(rdram).write_logical_bytes(RdramAddr::from_offset(vp_addr), &bytes);
}

#[test]
fn wgpu_backend_hle_gbi_directional_and_ambient_lighting_bit_exact_f3dex2_and_f3dex() {
    let mut rdram = vec![0u8; 256 * 1024];
    let imem_f3dex2 = [0x71u8; RSP_MEMORY_BANK_SIZE];
    let imem_f3dex = [0x72u8; RSP_MEMORY_BANK_SIZE];
    let mut rsp_f3dex2 = make_rsp_memory(&imem_f3dex2);
    let mut rsp_f3dex = make_rsp_memory(&imem_f3dex);

    let (mut backend, _session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    let _ = backend.create(&RenderConfig {
        width: 16,
        height: 16,
        tv_type: TvType::Ntsc,
    });
    backend.admit_hle_imem_text(&imem_f3dex2, KnownGraphicsUcode::F3dEx2);
    backend.admit_hle_imem_text(&imem_f3dex, KnownGraphicsUcode::F3dEx);

    let fb_f3dex2 = 0x10000u32;
    let fb_f3dex = 0x11000u32;
    let fb_oracle = 0x12000u32;
    let proj_addr = 0x20000u32;
    let mv_addr = 0x20040u32;
    let vp_addr = 0x20080u32;
    let light_dir0_addr = 0x20100u32;
    let light_dir1_addr = 0x20110u32;
    let light_amb_addr = 0x20120u32;
    let lookat_x_addr = 0x20130u32;
    let lookat_y_addr = 0x20140u32;
    let vtx_lit_addr = 0x20200u32;
    let vtx_oracle_addr = 0x20280u32;

    write_n64_identity_mtx(&mut rdram, proj_addr);
    // 90-degree rotation around Z: maps world +X light into model +Y, world +Y into model -X.
    // Specifically row-major M = [[0, 1, 0, 0], [-1, 0, 0, 0], [0, 0, 1, 0], [0, 0, 0, 1]].
    // rotate_dir(M, d) = [d.y, -d.x, d.z].
    let rot_z = [
        [0.0, 1.0, 0.0, 0.0],
        [-1.0, 0.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ];
    write_n64_mtx_f32(&mut rdram, mv_addr, rot_z);
    write_n64_vp_16x16(&mut rdram, vp_addr);

    // Dir light 0: red, initial color overridden via G_MW_LIGHTCOL to (200, 40, 0), world dir (0, 127, 0) -> model (+1, 0, 0)
    write_n64_light(&mut rdram, light_dir0_addr, [10, 10, 10], [0, 127, 0]);
    // Dir light 1: blue (0, 60, 220), world dir (0, 0, 127) -> model (0, 0, +1)
    write_n64_light(&mut rdram, light_dir1_addr, [0, 60, 220], [0, 0, 127]);
    // Ambient (slot 2): (30, 50, 20)
    write_n64_light(&mut rdram, light_amb_addr, [30, 50, 20], [0, 0, 0]);
    write_n64_light(&mut rdram, lookat_x_addr, [0, 0, 0], [127, 0, 0]);
    write_n64_light(&mut rdram, lookat_y_addr, [0, 0, 0], [0, 127, 0]);

    // Three vertices with distinct normals:
    // v0 normal = (+127, 0, 0) -> hits light0 (dot=1.0) + ambient = (230, 90, 20)
    // v1 normal = (0, 0, +127) -> hits light1 (dot=1.0) + ambient = (30, 110, 240)
    // v2 normal = (-127, 0, 0) -> back-facing both directionals -> ambient only = (30, 50, 20)
    write_n64_vtx(
        &mut rdram,
        vtx_lit_addr,
        &[
            (1, 0, 0, [127, 0, 0, 255]),
            (-1, 1, 0, [0, 0, 127, 255]),
            (-1, -1, 0, [(-127i8) as u8, 0, 0, 255]),
        ],
    );
    // Exact analytical reference vertex colors (matching fn64-render-reference::gbi::matrix::light_vertex)
    write_n64_vtx(
        &mut rdram,
        vtx_oracle_addr,
        &[
            (1, 0, 0, [230, 90, 20, 255]),
            (-1, 1, 0, [30, 110, 240, 255]),
            (-1, -1, 0, [30, 50, 20, 255]),
        ],
    );

    let combine_shade_w0: u32 = (0xfcu32 << 24) | (15u32 << 5) | 31u32;
    let combine_shade_w1: u32 =
        (15u32 << 24) | (7u32 << 21) | (7u32 << 18) | (7u32 << 12) | (4u32 << 6) | 4u32;
    let om_1cyc_w0: u32 = 0xef00_0000;
    let om_1cyc_w1: u32 = 0x0000_0000;

    // 1. F3DEX2 lit triangle (with G_MV_LIGHT LookAt + 2 directionals + ambient + G_MW_LIGHTCOL override)
    write_dl_words(
        &mut rdram,
        0x2000,
        &[
            cmd_setcimg_rgba16(16, fb_f3dex2),
            cmd_setscissor(0, 0, 16, 16),
            fill_mode_setothermode_h(true),
            cmd_setfillcolor(0x0001_0001),
            cmd_fillrect(0, 0, 15, 15),
            ((0xda << 24) | (0x06 ^ 0x01), proj_addr),
            ((0xda << 24) | (0x02 ^ 0x01), mv_addr),
            ((0xdc << 24) | (1 << 19) | 0x08, vp_addr),
            // G_MOVEMEM G_MV_LIGHT (0x0a), length_div8_minus_one=1 (1<<19):
            ((0xdc << 24) | (1 << 19) | (0 << 8) | 0x0a, lookat_x_addr), // LookAtX
            ((0xdc << 24) | (1 << 19) | (3 << 8) | 0x0a, lookat_y_addr), // LookAtY
            ((0xdc << 24) | (1 << 19) | (6 << 8) | 0x0a, light_dir0_addr), // slot 0
            ((0xdc << 24) | (1 << 19) | (9 << 8) | 0x0a, light_dir1_addr), // slot 1
            ((0xdc << 24) | (1 << 19) | (12 << 8) | 0x0a, light_amb_addr), // slot 2 (ambient)
            // G_MOVEWORD G_MW_NUMLIGHT (0x02): 2 * 24 = 48
            ((0xdb << 24) | (0x02 << 16), 48),
            // G_MOVEWORD G_MW_LIGHTCOL (0x0a): slot 0 primary color -> (200, 40, 0, 0)
            ((0xdb << 24) | (0x0a << 16) | 0x0000, 0xc828_0000),
            // G_LIGHTING (0x20000) | G_SHADE (0x4) | G_SHADING_SMOOTH_F3DEX2 (0x200000)
            (0xd900_0000, 0x0022_0004),
            (combine_shade_w0, combine_shade_w1),
            (om_1cyc_w0, om_1cyc_w1),
            ((0x01 << 24) | (3 << 12) | 6, vtx_lit_addr),
            ((0x05 << 24) | (0 << 16) | (2 << 8) | 4, 0),
            cmd_fullsync(),
            cmd_enddl(true),
        ],
    );
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_f3dex2, &make_task(0x0000, 0x2000), 0)
            .expect("F3DEX2 lit task ok"),
        FrameStatus::Complete
    );

    // 2. F3DEX legacy lit triangle (identical geometry & lights via 0x03 / 0xbc)
    write_dl_words(
        &mut rdram,
        0x3000,
        &[
            cmd_setcimg_rgba16(16, fb_f3dex),
            cmd_setscissor(0, 0, 16, 16),
            fill_mode_setothermode_h(false),
            cmd_setfillcolor(0x0001_0001),
            cmd_fillrect(0, 0, 15, 15),
            ((0x01 << 24) | (0x03 << 16) | 64, proj_addr),
            ((0x01 << 24) | (0x02 << 16) | 64, mv_addr),
            ((0x03 << 24) | (0x80 << 16) | 16, vp_addr),
            ((0x03 << 24) | (0x84 << 16) | 16, lookat_x_addr),
            ((0x03 << 24) | (0x82 << 16) | 16, lookat_y_addr),
            ((0x03 << 24) | (0x86 << 16) | 16, light_dir0_addr), // slot 0
            ((0x03 << 24) | (0x88 << 16) | 16, light_dir1_addr), // slot 1
            ((0x03 << 24) | (0x8a << 16) | 16, light_amb_addr),  // slot 2 (ambient)
            // Legacy G_MW_NUMLIGHT: ((2 + 1) * 32) | 0x80000000 = 0x80000060
            ((0xbc << 24) | 0x02, 0x8000_0060),
            // Legacy G_MW_LIGHTCOL: slot 0 offset 0 -> (200, 40, 0, 0)
            ((0xbc << 24) | 0x0a, 0xc828_0000),
            (0xb600_0000, 0xffff_ffff),
            // Legacy G_LIGHTING (0x20000) | G_SHADE (0x4) | G_SHADING_SMOOTH_LEGACY (0x200)
            (0xb700_0000, 0x0002_0204),
            (combine_shade_w0, combine_shade_w1),
            (om_1cyc_w0, om_1cyc_w1),
            // F3DEX G_VTX: count=3 (3<<10), len-1=47 -> 0x0c2f, v0=0
            ((0x04 << 24) | (3 << 10) | 47, vtx_lit_addr),
            (0xbf00_0000, (0 << 16) | (2 << 8) | 4),
            cmd_fullsync(),
            cmd_enddl(false),
        ],
    );
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_f3dex, &make_task(0x1000, 0x3000), 0)
            .expect("F3DEX lit task ok"),
        FrameStatus::Complete
    );

    // 3. Unlit oracle triangle carrying exact reference-computed RGBs
    write_dl_words(
        &mut rdram,
        0x4000,
        &[
            cmd_setcimg_rgba16(16, fb_oracle),
            cmd_setscissor(0, 0, 16, 16),
            fill_mode_setothermode_h(true),
            cmd_setfillcolor(0x0001_0001),
            cmd_fillrect(0, 0, 15, 15),
            ((0xda << 24) | (0x06 ^ 0x01), proj_addr),
            ((0xda << 24) | (0x02 ^ 0x01), mv_addr),
            ((0xdc << 24) | (1 << 19) | 0x08, vp_addr),
            (0xd900_0000, 0x0020_0004), // unlit smooth shaded
            (combine_shade_w0, combine_shade_w1),
            (om_1cyc_w0, om_1cyc_w1),
            ((0x01 << 24) | (3 << 12) | 6, vtx_oracle_addr),
            ((0x05 << 24) | (0 << 16) | (2 << 8) | 4, 0),
            cmd_fullsync(),
            cmd_enddl(true),
        ],
    );
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_f3dex2, &make_task(0x0000, 0x4000), 0)
            .expect("oracle task ok"),
        FrameStatus::Complete
    );

    let view = RdramView::from_storage(&rdram);
    let mut px_f3dex2 = vec![0u8; 16 * 16 * 2];
    let mut px_f3dex = vec![0u8; 16 * 16 * 2];
    let mut px_oracle = vec![0u8; 16 * 16 * 2];
    view.copy_logical_bytes(RdramAddr::from_offset(fb_f3dex2), &mut px_f3dex2);
    view.copy_logical_bytes(RdramAddr::from_offset(fb_f3dex), &mut px_f3dex);
    view.copy_logical_bytes(RdramAddr::from_offset(fb_oracle), &mut px_oracle);

    assert_ne!(
        px_oracle,
        vec![0x00u8, 0x01u8].repeat(16 * 16),
        "lit triangle must draw non-background pixels"
    );
    assert_eq!(
        px_f3dex2, px_oracle,
        "F3DEX2 directional+ambient lighting must match reference oracle bit-exact"
    );
    assert_eq!(
        px_f3dex, px_oracle,
        "F3DEX legacy directional+ambient lighting must match reference oracle bit-exact"
    );
}

#[test]
fn wgpu_backend_hle_gbi_fog_alpha_bit_exact() {
    let mut rdram = vec![0u8; 256 * 1024];
    let imem = [0x73u8; RSP_MEMORY_BANK_SIZE];
    let mut rsp_mem = make_rsp_memory(&imem);

    let (mut backend, _session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    let _ = backend.create(&RenderConfig {
        width: 16,
        height: 16,
        tv_type: TvType::Ntsc,
    });
    backend.admit_hle_imem_text(&imem, KnownGraphicsUcode::F3dEx2);

    let fb_fog = 0x10000u32;
    let fb_oracle = 0x11000u32;
    let mtx_addr = 0x20000u32;
    let vp_addr = 0x20080u32;
    let vtx_fog_addr = 0x20100u32;
    let vtx_oracle_addr = 0x20180u32;

    write_n64_identity_mtx(&mut rdram, mtx_addr);
    write_n64_vp_16x16(&mut rdram, vp_addr);

    // G_MW_FOG: fm = 100, fo = 128 -> fog_alpha(ndc_z) = clamp(ndc_z * 100 + 128, 0, 255)
    // z = 0 -> 128; z = 1 -> 228; z = -1 -> 28. Source vertex alpha (77) must be ignored!
    write_n64_vtx(
        &mut rdram,
        vtx_fog_addr,
        &[
            (0, 1, 0, [0, 0, 0, 77]),
            (-1, -1, 1, [0, 0, 0, 77]),
            (1, -1, -1, [0, 0, 0, 77]),
        ],
    );
    write_n64_vtx(
        &mut rdram,
        vtx_oracle_addr,
        &[
            (0, 1, 0, [0, 0, 0, 128]),
            (-1, -1, 1, [0, 0, 0, 228]),
            (1, -1, -1, [0, 0, 0, 28]),
        ],
    );

    // One-cycle uses the second mux. White PRIM times SHADE_ALPHA
    // (color C = 11) must change RGB independently of coverage bits.
    let combine_fog_w0: u32 = (0xfc << 24) | (3 << 5) | 11;
    let combine_fog_w1: u32 = (15 << 24) | (7 << 6) | 3;
    let fog_w1: u32 = ((100i16 as u16 as u32) << 16) | u32::from(128i16 as u16);

    write_dl_words(
        &mut rdram,
        0x2000,
        &[
            cmd_setcimg_rgba16(16, fb_fog),
            cmd_setscissor(0, 0, 16, 16),
            fill_mode_setothermode_h(true),
            cmd_setfillcolor(0x0001_0001),
            cmd_fillrect(0, 0, 15, 15),
            ((0xda << 24) | (0x06 ^ 0x01), mtx_addr),
            ((0xda << 24) | (0x02 ^ 0x01), mtx_addr),
            ((0xdc << 24) | (1 << 19) | 0x08, vp_addr),
            ((0xdb << 24) | (0x08 << 16), fog_w1), // G_MW_FOG
            (0xd900_0000, 0x0021_0004),            // G_FOG | G_SHADE | G_SHADING_SMOOTH_F3DEX2
            (0xfa00_0000, 0xffff_ffff),            // SetPrimColor = white
            (combine_fog_w0, combine_fog_w1),
            (0xef00_0000, 0x0000_0000),
            ((0x01 << 24) | (3 << 12) | 6, vtx_fog_addr),
            ((0x05 << 24) | (0 << 16) | (2 << 8) | 4, 0),
            cmd_fullsync(),
            cmd_enddl(true),
        ],
    );
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(0x0000, 0x2000), 0)
            .expect("fog task ok"),
        FrameStatus::Complete
    );

    write_dl_words(
        &mut rdram,
        0x3000,
        &[
            cmd_setcimg_rgba16(16, fb_oracle),
            cmd_setscissor(0, 0, 16, 16),
            fill_mode_setothermode_h(true),
            cmd_setfillcolor(0x0001_0001),
            cmd_fillrect(0, 0, 15, 15),
            ((0xda << 24) | (0x06 ^ 0x01), mtx_addr),
            ((0xda << 24) | (0x02 ^ 0x01), mtx_addr),
            ((0xdc << 24) | (1 << 19) | 0x08, vp_addr),
            (0xd900_0000, 0x0020_0004), // G_FOG off -> uses explicit vertex alpha
            (0xfa00_0000, 0xffff_ffff),
            (combine_fog_w0, combine_fog_w1),
            (0xef00_0000, 0x0000_0000),
            ((0x01 << 24) | (3 << 12) | 6, vtx_oracle_addr),
            ((0x05 << 24) | (0 << 16) | (2 << 8) | 4, 0),
            cmd_fullsync(),
            cmd_enddl(true),
        ],
    );
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(0x0000, 0x3000), 0)
            .expect("oracle fog task ok"),
        FrameStatus::Complete
    );

    let view = RdramView::from_storage(&rdram);
    let mut px_fog = vec![0u8; 16 * 16 * 2];
    let mut px_oracle = vec![0u8; 16 * 16 * 2];
    view.copy_logical_bytes(RdramAddr::from_offset(fb_fog), &mut px_fog);
    view.copy_logical_bytes(RdramAddr::from_offset(fb_oracle), &mut px_oracle);
    assert!(px_fog.chunks_exact(2).any(|pixel| pixel[0] != 0));
    assert_eq!(
        px_fog, px_oracle,
        "G_FOG shade alpha must match reference oracle bit-exact"
    );
}

#[test]
fn wgpu_backend_hle_gbi_frustum_and_near_plane_clipping_bit_exact() {
    let mut rdram = vec![0u8; 256 * 1024];
    let imem = [0x74u8; RSP_MEMORY_BANK_SIZE];
    let mut rsp_mem = make_rsp_memory(&imem);

    let (mut backend, _session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    let _ = backend.create(&RenderConfig {
        width: 16,
        height: 16,
        tv_type: TvType::Ntsc,
    });
    backend.admit_hle_imem_text(&imem, KnownGraphicsUcode::F3dEx2);

    let fb_clipped = 0x10000u32;
    let fb_near = 0x11000u32;
    let fb_offscreen = 0x12000u32;
    let proj_addr = 0x20000u32;
    let mv_addr = 0x20040u32;
    let vp_addr = 0x20080u32;
    let vtx_side = 0x20100u32;
    let vtx_near = 0x20180u32;
    let vtx_offscreen = 0x20200u32;

    write_n64_identity_mtx(&mut rdram, mv_addr);
    write_n64_identity_mtx(&mut rdram, proj_addr);
    write_n64_vp_16x16(&mut rdram, vp_addr);

    // Side-straddling flat-shaded RED triangle (x = +3 is outside [+w] = +1!)
    // Provoking vertex v0 is RED (255,0,0), v1/v2 are GREEN/BLUE; flat shading MUST keep RED after clipping!
    write_n64_vtx(
        &mut rdram,
        vtx_side,
        &[
            (0, 1, 0, [255, 0, 0, 255]),
            (0, -1, 0, [0, 255, 0, 255]),
            (3, 0, 0, [0, 0, 255, 255]),
        ],
    );

    // Near-plane straddling triangle under perspective projection:
    // clip = [x, y, z, -z] with simple perspective matrix so z = +2 has w = -2 (behind camera!)
    // and z = -2 has w = +2 (in front of camera!).
    let persp = [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, -1.0, -1.0],
        [0.0, 0.0, -1.0, 0.0],
    ];
    let persp_addr = 0x200c0u32;
    write_n64_mtx_f32(&mut rdram, persp_addr, persp);
    // v0: (0, 2, 1) -> clip=(0, 2, -2, -1) (BEHIND near plane, w < 0!)
    // v1: (-2, -2, -3) -> clip=(-2, -2, 2, 3) (in frustum!)
    // v2: (2, -2, -3) -> clip=(2, -2, 2, 3) (in frustum!)
    write_n64_vtx(
        &mut rdram,
        vtx_near,
        &[
            (0, 2, 1, [0, 255, 0, 255]),
            (-2, -2, -3, [0, 255, 0, 255]),
            (2, -2, -3, [0, 255, 0, 255]),
        ],
    );

    // Completely off-screen triangle (all x > w) -> trivially rejected with 0 drawn pixels!
    write_n64_vtx(
        &mut rdram,
        vtx_offscreen,
        &[
            (5, 1, 0, [255, 0, 0, 255]),
            (5, -1, 0, [255, 0, 0, 255]),
            (8, 0, 0, [255, 0, 0, 255]),
        ],
    );

    let combine_shade_w0: u32 = (0xfcu32 << 24) | (15u32 << 5) | 31u32;
    let combine_shade_w1: u32 =
        (15u32 << 24) | (7u32 << 21) | (7u32 << 18) | (7u32 << 12) | (4u32 << 6) | 4u32;

    // Case 1: Side-plane clipped flat-shaded triangle
    write_dl_words(
        &mut rdram,
        0x2000,
        &[
            cmd_setcimg_rgba16(16, fb_clipped),
            cmd_setscissor(0, 0, 16, 16),
            fill_mode_setothermode_h(true),
            cmd_setfillcolor(0x0001_0001),
            cmd_fillrect(0, 0, 15, 15),
            ((0xda << 24) | (0x06 ^ 0x01), proj_addr),
            ((0xda << 24) | (0x02 ^ 0x01), mv_addr),
            ((0xdc << 24) | (1 << 19) | 0x08, vp_addr),
            (0xd900_0000, 0x0000_0004), // flat-shaded (G_SHADE without smooth)
            (combine_shade_w0, combine_shade_w1),
            // OneCycle with RGB dither = Disabled (3 << 6) and Alpha dither = Disabled (3 << 4).
            (0xef00_00f0, 0x0000_0000),
            ((0x01 << 24) | (3 << 12) | 6, vtx_side),
            ((0x05 << 24) | (0 << 16) | (2 << 8) | 4, 0),
            cmd_fullsync(),
            cmd_enddl(true),
        ],
    );
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(0x0000, 0x2000), 0)
            .expect("side-clipped task ok"),
        FrameStatus::Complete
    );

    let view = RdramView::from_storage(&rdram);
    let mut px_side = vec![0u8; 16 * 16 * 2];
    view.copy_logical_bytes(RdramAddr::from_offset(fb_clipped), &mut px_side);
    // Pixel (11, 8) is inside the right-clipped half of the triangle and MUST be flat RED (0xf801)
    let p_in = u16::from_be_bytes([px_side[(8 * 16 + 11) * 2], px_side[(8 * 16 + 11) * 2 + 1]]);
    let p_out = u16::from_be_bytes([px_side[(8 * 16 + 4) * 2], px_side[(8 * 16 + 4) * 2 + 1]]);
    assert_eq!(p_in, 0xf801, "side-clipped flat triangle must preserve provoking RED");
    assert_eq!(p_out, 0x0001, "left half outside triangle must remain clear");

    // Case 2: Near-plane clipped triangle (vertex with w < 0)
    write_dl_words(
        &mut rdram,
        0x3000,
        &[
            cmd_setcimg_rgba16(16, fb_near),
            cmd_setscissor(0, 0, 16, 16),
            fill_mode_setothermode_h(true),
            cmd_setfillcolor(0x0001_0001),
            cmd_fillrect(0, 0, 15, 15),
            ((0xda << 24) | (0x06 ^ 0x01), persp_addr),
            ((0xda << 24) | (0x02 ^ 0x01), mv_addr),
            ((0xdc << 24) | (1 << 19) | 0x08, vp_addr),
            (0xd900_0000, 0x0020_0004),
            (combine_shade_w0, combine_shade_w1),
            // OneCycle with RGB dither = Disabled (3 << 6) and Alpha dither = Disabled (3 << 4).
            (0xef00_00f0, 0x0000_0000),
            ((0x01 << 24) | (3 << 12) | 6, vtx_near),
            ((0x05 << 24) | (0 << 16) | (2 << 8) | 4, 0),
            cmd_fullsync(),
            cmd_enddl(true),
        ],
    );
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(0x0000, 0x3000), 0)
            .expect("near-clipped task ok"),
        FrameStatus::Complete
    );
    let mut px_near = vec![0u8; 16 * 16 * 2];
    RdramView::from_storage(&rdram)
        .copy_logical_bytes(RdramAddr::from_offset(fb_near), &mut px_near);
    let green_count = px_near
        .chunks_exact(2)
        .filter(|c| u16::from_be_bytes([c[0], c[1]]) == 0x07c1)
        .count();
    assert!(
        green_count >= 16,
        "near-plane clipped triangle must draw visible green pixels (got {green_count})"
    );

    // Case 3: Trivial-rejected off-screen triangle draws 0 pixels
    write_dl_words(
        &mut rdram,
        0x4000,
        &[
            cmd_setcimg_rgba16(16, fb_offscreen),
            cmd_setscissor(0, 0, 16, 16),
            fill_mode_setothermode_h(true),
            cmd_setfillcolor(0x0001_0001),
            cmd_fillrect(0, 0, 15, 15),
            ((0xda << 24) | (0x06 ^ 0x01), proj_addr),
            ((0xda << 24) | (0x02 ^ 0x01), mv_addr),
            ((0xdc << 24) | (1 << 19) | 0x08, vp_addr),
            (0xd900_0000, 0x0020_0004),
            (combine_shade_w0, combine_shade_w1),
            // OneCycle with RGB dither = Disabled (3 << 6) and Alpha dither = Disabled (3 << 4).
            (0xef00_00f0, 0x0000_0000),
            ((0x01 << 24) | (3 << 12) | 6, vtx_offscreen),
            ((0x05 << 24) | (0 << 16) | (2 << 8) | 4, 0),
            cmd_fullsync(),
            cmd_enddl(true),
        ],
    );
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(0x0000, 0x4000), 0)
            .expect("offscreen task ok"),
        FrameStatus::Complete
    );
    let mut px_off = vec![0u8; 16 * 16 * 2];
    RdramView::from_storage(&rdram)
        .copy_logical_bytes(RdramAddr::from_offset(fb_offscreen), &mut px_off);
    assert_eq!(
        px_off,
        vec![0x00u8, 0x01u8].repeat(16 * 16),
        "trivially-rejected offscreen triangle must leave framebuffer unchanged"
    );
}

#[test]
fn wgpu_backend_hle_gbi_quad_culldl_clip_ratio_perspnorm_and_setconvert() {
    let mut rdram = vec![0u8; 256 * 1024];
    let imem = [0x75u8; RSP_MEMORY_BANK_SIZE];
    let mut rsp_mem = make_rsp_memory(&imem);

    let (mut backend, _session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    let _ = backend.create(&RenderConfig {
        width: 16,
        height: 16,
        tv_type: TvType::Ntsc,
    });
    let digest = backend.admit_hle_imem_text(&imem, KnownGraphicsUcode::F3dEx2);

    let fb_addr = 0x10000u32;
    let mtx_addr = 0x20000u32;
    let vp_addr = 0x20080u32;
    let vtx_quad = 0x20100u32;
    let vtx_culled = 0x20200u32;

    write_n64_identity_mtx(&mut rdram, mtx_addr);
    write_n64_vp_16x16(&mut rdram, vp_addr);

    // 4 vertices forming full-screen GREEN quad
    write_n64_vtx(
        &mut rdram,
        vtx_quad,
        &[
            (-1, 1, 0, [0, 255, 0, 255]),
            (-1, -1, 0, [0, 255, 0, 255]),
            (1, -1, 0, [0, 255, 0, 255]),
            (1, 1, 0, [0, 255, 0, 255]),
        ],
    );
    // 2 vertices both outside +X -> G_CULLDL must terminate the child DL before it draws RED!
    write_n64_vtx(
        &mut rdram,
        vtx_culled,
        &[
            (3, 1, 0, [255, 0, 0, 255]),
            (4, -1, 0, [255, 0, 0, 255]),
        ],
    );

    let combine_shade_w0: u32 = (0xfcu32 << 24) | (15u32 << 5) | 31u32;
    let combine_shade_w1: u32 =
        (15u32 << 24) | (7u32 << 21) | (7u32 << 18) | (7u32 << 12) | (4u32 << 6) | 4u32;

    // Child DL at 0x2800: loads off-screen bounds, executes G_CULLDL(0..=1), then would fill RED if NOT culled!
    write_dl_words(
        &mut rdram,
        0x2800,
        &[
            ((0x01 << 24) | (2 << 12) | 4, vtx_culled),
            ((0x03 << 24) | 0, 2), // G_CULLDL v0=0..=v1=1 (v*2 encoding)
            fill_mode_setothermode_h(true),
            cmd_setfillcolor(0xf801_f801),
            cmd_fillrect(0, 0, 15, 15),
            cmd_enddl(true),
        ],
    );

    // Main DL at 0x2000: G_MW_CLIP (all 4 edges) + G_MW_PERSPNORM + SetConvert/SetKeyR/SetKeyGB +
    // calls culled child DL + draws full-screen GREEN G_QUAD (0x07)!
    write_dl_words(
        &mut rdram,
        0x2000,
        &[
            cmd_setcimg_rgba16(16, fb_addr),
            cmd_setscissor(0, 0, 16, 16),
            // SetConvert (0xec -> 0x2c), SetKeyR (0xeb -> 0x2b), SetKeyGB (0xea -> 0x2a)
            (0xec00_0001, 0x0002_0003),
            (0xeb00_0000, 0x0010_2030),
            (0xea00_0000, 0x0040_5060),
            // G_MW_CLIP (0x04) all 4 edges with FRUSTRATIO_2
            ((0xdb << 24) | (0x04 << 16) | 0x0004, 2),
            ((0xdb << 24) | (0x04 << 16) | 0x000c, 2),
            ((0xdb << 24) | (0x04 << 16) | 0x0014, u32::from((-2i16) as u16)),
            ((0xdb << 24) | (0x04 << 16) | 0x001c, u32::from((-2i16) as u16)),
            // G_MW_PERSPNORM (0x0e) = 0x0010
            ((0xdb << 24) | (0x0e << 16), 0x0010),
            fill_mode_setothermode_h(true),
            cmd_setfillcolor(0x0001_0001),
            cmd_fillrect(0, 0, 15, 15),
            ((0xda << 24) | (0x06 ^ 0x01), mtx_addr),
            ((0xda << 24) | (0x02 ^ 0x01), mtx_addr),
            ((0xdc << 24) | (1 << 19) | 0x08, vp_addr),
            // Call child DL that MUST be culled by G_CULLDL and return to caller
            cmd_dl(true, true, 0x2800),
            (0xd900_0000, 0x0020_0004),
            (combine_shade_w0, combine_shade_w1),
            // OneCycle with RGB dither = Disabled (3 << 6) and Alpha dither = Disabled (3 << 4).
            (0xef00_00f0, 0x0000_0000),
            ((0x01 << 24) | (4 << 12) | 8, vtx_quad),
            // G_QUAD (0x07): (0,1,2) + (0,2,3) in v*2 encoding
            ((0x07 << 24) | (0 << 16) | (2 << 8) | 4, (0 << 16) | (4 << 8) | 6),
            cmd_fullsync(),
            cmd_enddl(true),
        ],
    );
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(0x0000, 0x2000), 0)
            .expect("quad+culldl task ok"),
        FrameStatus::Complete
    );
    assert!(
        backend.rdp_state().convert().is_some(),
        "SetConvert must latch into durable RdpState"
    );
    let mut px = vec![0u8; 16 * 16 * 2];
    RdramView::from_storage(&rdram).copy_logical_bytes(RdramAddr::from_offset(fb_addr), &mut px);
    let center = u16::from_be_bytes([px[(8 * 16 + 8) * 2], px[(8 * 16 + 8) * 2 + 1]]);
    assert_eq!(
        center, 0x07c1,
        "G_QUAD must render GREEN after G_CULLDL skipped the off-screen RED child DL"
    );

    // G_MW_PERSPNORM(0) must decline cleanly and atomically to LLE
    write_dl_words(
        &mut rdram,
        0x3000,
        &[
            ((0xdb << 24) | (0x0e << 16), 0),
            cmd_enddl(true),
        ],
    );
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(0x0000, 0x3000), 0)
            .expect("zero perspnorm declines cleanly"),
        FrameStatus::NeedsLle {
            ucode_sha256: digest.as_bytes()
        }
    );
}

#[test]
fn wgpu_backend_hle_gpu_unsupported_texrect_falls_back_to_cpu_and_unused_tile1_stays_on_gpu() {
    let mut rdram = vec![0u8; 256 * 1024];
    let imem = [0x76u8; RSP_MEMORY_BANK_SIZE];
    let mut rsp_mem = make_rsp_memory(&imem);

    let (mut backend, _session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    let _ = backend.create(&RenderConfig {
        width: 16,
        height: 16,
        tv_type: TvType::Ntsc,
    });
    backend.admit_hle_imem_text(&imem, KnownGraphicsUcode::F3dEx2);

    let fb_i8 = 0x10000u32;
    let fb_tile1 = 0x11000u32;
    let tex_i8_addr = 0x20000u32;
    let tex_rgba16_addr = 0x21000u32;

    // 8x4 I8 texture (intensity = 0x80 = 128) -> unsupported by GpuRdpRasterBackend, supported by CpuRdpRasterBackend!
    RdramViewMut::from_storage(&mut rdram)
        .write_logical_bytes(RdramAddr::from_offset(tex_i8_addr), &[0x80u8; 32]);
    // 8x4 RGBA16 green texture (0x07c1)
    let mut rgba16_tex = Vec::with_capacity(64);
    for _ in 0..32 {
        rgba16_tex.extend_from_slice(&0x07c1u16.to_be_bytes());
    }
    RdramViewMut::from_storage(&mut rdram)
        .write_logical_bytes(RdramAddr::from_offset(tex_rgba16_addr), &rgba16_tex);

    // Combiner: TEXEL0 only (a=0, b=0, c=0, d=TEXEL0=1)
    let combine_tex0_w0: u32 = (0xfcu32 << 24) | (15u32 << 5) | 31u32;
    let combine_tex0_w1: u32 =
        (15u32 << 24) | (7u32 << 21) | (7u32 << 18) | (1u32 << 15) | (7u32 << 12) | (1u32 << 6) | 7u32;

    // Case 1: I8 TextureRectangle (GPU-unsupported tile format) must succeed in HLE via CPU raster fallback!
    write_dl_words(
        &mut rdram,
        0x2000,
        &[
            cmd_setcimg_rgba16(16, fb_i8),
            cmd_setscissor(0, 0, 16, 16),
            fill_mode_setothermode_h(true),
            cmd_setfillcolor(0x0001_0001),
            cmd_fillrect(0, 0, 15, 15),
            // SetTextureImage: fmt=4 (I), siz=1 (8b), width=8 (7)
            ((0xfdu32 << 24) | (4 << 21) | (1 << 19) | 7, tex_i8_addr),
            // SetTile tile 7: fmt=4 (I), siz=1 (8b), line=0 (gDPLoadBlock's
            // load tile), tmem=0. A nonzero line would step each word one
            // row further, leaving words the render tile reads unwritten.
            ((0xf5u32 << 24) | (4 << 21) | (1 << 19), 7u32 << 24),
            (0xe600_0000, 0),
            // LoadBlock tile 7: 32 bytes = 4 64-bit words -> lrs = 31 (I8 texels), dxt = 2048
            (0xf300_0000, (7u32 << 24) | (31u32 << 12) | 0x0800),
            // SetTile tile 0: fmt=4 (I), siz=1 (8b), line=1, tmem=0
            ((0xf5u32 << 24) | (4 << 21) | (1 << 19) | (1 << 9), 0),
            (0xf200_0000, (0u32 << 24) | ((7 * 4) << 12) | (3 * 4)),
            (combine_tex0_w0, combine_tex0_w1),
            (0xef00_0000, 0x0000_0000),
            // TexRect (0..8, 0..4) tile 0
            ((0xe4u32 << 24) | ((8 * 4) << 12) | (4 * 4), 0),
            (0xe100_0000, 0),
            (0xf100_0000, (0x0400 << 16) | 0x0400),
            cmd_fullsync(),
            cmd_enddl(true),
        ],
    );
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(0x0000, 0x2000), 0)
            .expect("I8 texrect HLE via CPU raster fallback ok"),
        FrameStatus::Complete
    );
    let mut px_i8 = vec![0u8; 16 * 16 * 2];
    RdramView::from_storage(&rdram).copy_logical_bytes(RdramAddr::from_offset(fb_i8), &mut px_i8);
    // I8 0x80 -> R=G=B=0x80 -> 5-bit 16 -> RGBA5551 = (16<<11)|(16<<6)|(16<<1)|1 = 0x8421
    let p00 = u16::from_be_bytes([px_i8[0], px_i8[1]]);
    assert_eq!(p00, 0x8421, "I8 texrect pixel (0,0) must match exact grey 0x8421");

    // Case 2: Tile 1 is configured in TMEM, but combiner only samples TEXEL0 on tile 0.
    // RdpTexRectOp must NOT retain unused tile1, keeping the op GPU-eligible!
    write_dl_words(
        &mut rdram,
        0x3000,
        &[
            cmd_setcimg_rgba16(16, fb_tile1),
            cmd_setscissor(0, 0, 16, 16),
            fill_mode_setothermode_h(true),
            cmd_setfillcolor(0x0001_0001),
            cmd_fillrect(0, 0, 15, 15),
            ((0xfdu32 << 24) | (2 << 19) | 7, tex_rgba16_addr),
            // Load tile line 0, as in case 1.
            ((0xf5u32 << 24) | (2 << 19), 7u32 << 24),
            (0xe600_0000, 0),
            (0xf300_0000, (7u32 << 24) | (31u32 << 12) | 0x0400),
            // Configure BOTH tile 0 and tile 1 in TMEM
            ((0xf5u32 << 24) | (2 << 19) | (2 << 9), 0),
            (0xf200_0000, (0u32 << 24) | ((7 * 4) << 12) | (3 * 4)),
            ((0xf5u32 << 24) | (2 << 19) | (2 << 9), 1u32 << 24),
            (0xf200_0000, (1u32 << 24) | ((7 * 4) << 12) | (3 * 4)),
            (combine_tex0_w0, combine_tex0_w1),
            (0xef00_0000, 0x0000_0000),
            ((0xe4u32 << 24) | ((8 * 4) << 12) | (4 * 4), 0),
            (0xe100_0000, 0),
            (0xf100_0000, (0x0400 << 16) | 0x0400),
            cmd_fullsync(),
            cmd_enddl(true),
        ],
    );
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(0x0000, 0x3000), 0)
            .expect("RGBA16 texrect with unused tile 1 ok"),
        FrameStatus::Complete
    );
    let mut px_t1 = vec![0u8; 16 * 16 * 2];
    RdramView::from_storage(&rdram)
        .copy_logical_bytes(RdramAddr::from_offset(fb_tile1), &mut px_t1);
    assert_eq!(
        u16::from_be_bytes([px_t1[0], px_t1[1]]),
        0x07c1,
        "RGBA16 texrect with unused tile 1 must render exact green 0x07c1"
    );
}

#[test]
fn wgpu_backend_hle_atomic_fallback_on_invalid_moveword_and_movemem() {
    let mut rdram = vec![0u8; 256 * 1024];
    let imem = [0x77u8; RSP_MEMORY_BANK_SIZE];
    let mut rsp_mem = make_rsp_memory(&imem);

    let (mut backend, _session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    let _ = backend.create(&RenderConfig {
        width: 16,
        height: 16,
        tv_type: TvType::Ntsc,
    });
    let digest = backend.admit_hle_imem_text(&imem, KnownGraphicsUcode::F3dEx2);

    let bad_dls: &[(u32, (u32, u32))] = &[
        // Invalid G_MW_CLIP ratio 7 (outside FRUSTRATIO_1..=6)
        (0x2000, ((0xdb << 24) | (0x04 << 16) | 0x0004, 7)),
        // Invalid G_MW_NUMLIGHT count 8 (8*24 = 192 > 7*24)
        (0x2100, ((0xdb << 24) | (0x02 << 16), 8 * 24)),
        // Invalid G_MW_LIGHTCOL offset 8 (not 0 or 4 mod 24)
        (0x2200, ((0xdb << 24) | (0x0a << 16) | 8, 0xffff_ff00)),
        // Invalid G_MOVEMEM G_MV_LIGHT slot 8 (ofs_div8 = 30 -> (30/3)-2 = 8 >= MAX_LIGHTS)
        (0x2300, ((0xdc << 24) | (1 << 19) | (30 << 8) | 0x0a, 0x20000)),
        // Invalid G_MOVEMEM G_MV_LIGHT length != 16 bytes
        (0x2400, ((0xdc << 24) | (2 << 19) | (6 << 8) | 0x0a, 0x20000)),
        // Invalid G_MOVEMEM G_MV_VIEWPORT length != 16 bytes (N2)
        (0x2500, ((0xdc << 24) | 0x08, 0x20000)),
    ];

    for &(dl_addr, bad_cmd) in bad_dls {
        write_dl_words(
            &mut rdram,
            dl_addr,
            &[
                cmd_setcimg_rgba16(16, 0x10000),
                cmd_setscissor(0, 0, 16, 16),
                fill_mode_setothermode_h(true),
                cmd_setfillcolor(0xf801_f801),
                cmd_fillrect(0, 0, 15, 15),
                bad_cmd,
                cmd_enddl(true),
            ],
        );
        let before = rdram.clone();
        let status = backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(0x0000, dl_addr), 0)
            .expect("invalid GBI declines cleanly");
        assert_eq!(
            status,
            FrameStatus::NeedsLle {
                ucode_sha256: digest.as_bytes()
            },
            "DL at {dl_addr:#x} must fall back to LLE"
        );
        assert_eq!(
            rdram, before,
            "DL at {dl_addr:#x} must not mutate RDRAM on fallback"
        );
    }

    // Legacy G_MOVEMEM (0x03) with length != 16 must decline cleanly to LLE (N2)
    let imem_legacy = [0x78u8; RSP_MEMORY_BANK_SIZE];
    let mut rsp_legacy = make_rsp_memory(&imem_legacy);
    let legacy_digest = backend.admit_hle_imem_text(&imem_legacy, KnownGraphicsUcode::F3dEx);
    write_dl_words(
        &mut rdram,
        0x2600,
        &[
            ((0x03 << 24) | (0x80 << 16) | 8, 0x20000), // wrong length 8 != 16
            cmd_enddl(false),
        ],
    );
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_legacy, &make_task(0x1000, 0x2600), 0)
            .expect("legacy malformed movemem declines cleanly"),
        FrameStatus::NeedsLle {
            ucode_sha256: legacy_digest.as_bytes()
        }
    );

    // Draw with OtherMode::combine_key() (G_CK_KEY, bit 8 of other_mode_h) enabled
    // must decline atomically to LLE even after SetKeyGB/SetKeyR/SetConvert latch (N3)
    write_dl_words(
        &mut rdram,
        0x2700,
        &[
            cmd_setcimg_rgba16(16, 0x10000),
            cmd_setscissor(0, 0, 16, 16),
            (0xea00_0000, 0x0010_2030),
            (0xeb00_0000, 0x0040_5060),
            (0xec00_0001, 0x0002_0003),
            // SetOtherMode with G_CK_KEY = 1 << 8 in other_mode_h
            (0xef00_0100, 0x0000_0000),
            ((0xe4u32 << 24) | ((8 * 4) << 12) | (4 * 4), 0),
            (0xe100_0000, 0),
            (0xf100_0000, (0x0400 << 16) | 0x0400),
            cmd_enddl(true),
        ],
    );
    let before_key = rdram.clone();
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(0x0000, 0x2700), 0)
            .expect("combine_key draw declines cleanly"),
        FrameStatus::NeedsLle {
            ucode_sha256: digest.as_bytes()
        }
    );
    assert_eq!(rdram, before_key, "declined combine_key draw must not mutate RDRAM");
}

#[test]
fn wgpu_backend_hle_gbi_matches_reference_backend_on_lighting_fog_and_clip_ratio_in_box() {
    let mut rdram_hle = vec![0u8; 256 * 1024];
    let imem = [0x79u8; RSP_MEMORY_BANK_SIZE];
    let mut rsp_hle = make_rsp_memory(&imem);
    let mut rsp_ref = make_rsp_memory(&imem);

    let (mut wgpu_backend, _session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    let _ = wgpu_backend.create(&RenderConfig {
        width: 16,
        height: 16,
        tv_type: TvType::Ntsc,
    });
    wgpu_backend.admit_hle_imem_text(&imem, KnownGraphicsUcode::F3dEx2);

    let mut ref_backend = fn64_render_reference::ReferenceBackend::new()
        .with_f3dex2()
        .with_f3dex2_ucode_text(&imem);
    ref_backend
        .create(&RenderConfig {
            width: 16,
            height: 16,
            tv_type: TvType::Ntsc,
        })
        .expect("ReferenceBackend::create");
    // ReferenceBackend hashes the task's ucode text from RDRAM at `task.ucode` (0x0000).
    RdramViewMut::from_storage(&mut rdram_hle)
        .write_logical_bytes(RdramAddr::from_offset(0x0000), &imem);

    let fb_addr = 0x10000u32;
    let proj_addr = 0x20000u32;
    let mv_addr = 0x20040u32;
    let vp_addr = 0x20080u32;
    let light_dir_addr = 0x20100u32;
    let light_amb_addr = 0x20110u32;
    let vtx_addr = 0x20200u32;

    write_n64_identity_mtx(&mut rdram_hle, proj_addr);
    write_n64_identity_mtx(&mut rdram_hle, mv_addr);
    write_n64_vp_16x16(&mut rdram_hle, vp_addr);
    write_n64_light(&mut rdram_hle, light_dir_addr, [200, 100, 40], [0, 0, 127]);
    write_n64_light(&mut rdram_hle, light_amb_addr, [26, 34, 50], [0, 0, 0]);

    // Triangle extends to x = +1.5 (outside [-w, +w], INSIDE FRUSTRATIO_2 [-2w, +2w]):
    // under FRUSTRATIO_2, HLE emits ONE unclipped triangle trimmed by scissor, matching ReferenceBackend!
    // Uses G_LIGHTING (normal = (0,0,+127) -> lit RGB = (224, 132, 88)) + G_FOG (z = 0 -> alpha = 128).
    // Half-size viewport (4..12) with scissor (0..16) ensures x=+1.5 lands on-screen at px=14!
    let half_vp: [i16; 8] = [16, 16, 511, 0, 32, 32, 511, 0];
    let mut vp_bytes = [0u8; 16];
    for (i, v) in half_vp.iter().enumerate() {
        vp_bytes[i * 2..i * 2 + 2].copy_from_slice(&v.to_be_bytes());
    }
    RdramViewMut::from_storage(&mut rdram_hle)
        .write_logical_bytes(RdramAddr::from_offset(vp_addr), &vp_bytes);

    // Scale X by 1.5 in projection so integer x=1 maps to clip_x = +1.5 (outside [-w, w], inside FRUSTRATIO_2)!
    let scale_x_1_5 = [
        [1.5, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ];
    write_n64_mtx_f32(&mut rdram_hle, proj_addr, scale_x_1_5);

    write_n64_vtx(
        &mut rdram_hle,
        vtx_addr,
        &[
            (0, 1, 0, [0, 0, 127, 0]),
            (0, -1, 0, [0, 0, 127, 0]),
            (1, 0, 0, [0, 0, 127, 0]),
        ],
    );

    // Canonical G_CC_SHADE (both cycle 0 and cycle 1 = (0 - 0) * 0 + SHADE, alpha = (0 - 0) * 0 + SHADE).
    let combine_shade_w0: u32 = (0xfcu32 << 24)
        | (15u32 << 20)
        | (31u32 << 15)
        | (7u32 << 12)
        | (7u32 << 9)
        | (15u32 << 5)
        | 31u32;
    let combine_shade_w1: u32 = (15u32 << 28)
        | (15u32 << 24)
        | (7u32 << 21)
        | (7u32 << 18)
        | (4u32 << 15)
        | (4u32 << 12)
        | (7u32 << 9)
        | (4u32 << 6)
        | (7u32 << 3)
        | 4u32;
    let fog_w1: u32 = ((100i16 as u16 as u32) << 16) | u32::from(128i16 as u16);

    write_dl_words(
        &mut rdram_hle,
        0x2000,
        &[
            cmd_setcimg_rgba16(16, fb_addr),
            cmd_setscissor(0, 0, 16, 16),
            fill_mode_setothermode_h(true),
            cmd_setfillcolor(0x0001_0001),
            cmd_fillrect(0, 0, 15, 15),
            // G_MW_CLIP: FRUSTRATIO_2 so clip_x = +1.5 is NOT clipped at +w (matches hardware & ReferenceBackend)
            ((0xdb << 24) | (0x04 << 16) | 0x0004, 2),
            ((0xdb << 24) | (0x04 << 16) | 0x000c, 2),
            ((0xdb << 24) | (0x04 << 16) | 0x0014, u32::from((-2i16) as u16)),
            ((0xdb << 24) | (0x04 << 16) | 0x001c, u32::from((-2i16) as u16)),
            ((0xda << 24) | (7 << 19) | (0x06 ^ 0x01), proj_addr),
            ((0xda << 24) | (7 << 19) | (0x02 ^ 0x01), mv_addr),
            ((0xdc << 24) | (1 << 19) | 0x08, vp_addr),
            // Standard gSPSetLights1 order: G_MW_NUMLIGHT before G_MV_LIGHT loads.
            ((0xdb << 24) | (0x02 << 16), 24), // 1 directional light
            ((0xdc << 24) | (1 << 19) | (6 << 8) | 0x0a, light_dir_addr),
            ((0xdc << 24) | (1 << 19) | (9 << 8) | 0x0a, light_amb_addr),
            ((0xdb << 24) | (0x08 << 16), fog_w1),
            (0xd900_0000, 0x0023_0004), // G_LIGHTING | G_FOG | G_SHADE | G_SHADING_SMOOTH_F3DEX2
            (combine_shade_w0, combine_shade_w1),
            // OneCycle with RGB dither = Disabled (3 << 6) and Alpha dither = Disabled (3 << 4).
            (0xef00_00f0, 0x0000_0000),
            ((0x01 << 24) | (3 << 12) | 6, vtx_addr),
            ((0x05 << 24) | (0 << 16) | (2 << 8) | 4, 0),
            cmd_fullsync(),
            cmd_enddl(true),
        ],
    );

    let mut rdram_ref = rdram_hle.clone();
    let task = make_task(0x0000, 0x2000);

    // Verify FRUSTRATIO_2 emits exactly ONE unclipped RDP triangle (not split into a fan!)
    let lowered = lower_display_list(KnownGraphicsUcode::F3dEx2, &rdram_hle, &task)
        .expect("lower FRUSTRATIO_2 DL ok");
    let tri_word_count = lowered
        .rdp_words()
        .iter()
        .filter(|&&w| ((w >> 24) & 0x3f) == 0x0c)
        .count();
    assert_eq!(
        tri_word_count, 1,
        "FRUSTRATIO_2 must keep x=+1.5 triangle unclipped as 1 RDP triangle"
    );

    assert_eq!(
        wgpu_backend
            .process_task(&mut rdram_hle, &mut rsp_hle, &task, fb_addr)
            .expect("WgpuBackend HLE ok"),
        FrameStatus::Complete
    );
    assert_eq!(
        ref_backend
            .process_task(&mut rdram_ref, &mut rsp_ref, &task, fb_addr)
            .expect("ReferenceBackend ok"),
        FrameStatus::Complete
    );

    let mut px_hle = vec![0u8; 16 * 16 * 2];
    let mut px_ref = vec![0u8; 16 * 16 * 2];
    RdramView::from_storage(&rdram_hle)
        .copy_logical_bytes(RdramAddr::from_offset(fb_addr), &mut px_hle);
    RdramView::from_storage(&rdram_ref)
        .copy_logical_bytes(RdramAddr::from_offset(fb_addr), &mut px_ref);

    // Verify pixels past the half-viewport right edge (x = 12, y = 8 -> inside clip_x = +1.5!)
    // were drawn by BOTH HLE and ReferenceBackend (proving FRUSTRATIO_2 was honored, not clipped at +w).
    let edge_px_hle = u16::from_be_bytes([px_hle[(8 * 16 + 12) * 2], px_hle[(8 * 16 + 12) * 2 + 1]]);
    let edge_px_ref = u16::from_be_bytes([px_ref[(8 * 16 + 12) * 2], px_ref[(8 * 16 + 12) * 2 + 1]]);
    assert_ne!(
        edge_px_hle, 0x0001,
        "FRUSTRATIO_2 must draw visible pixel past viewport right edge when scissor allows it"
    );
    assert_eq!(
        edge_px_hle, edge_px_ref,
        "HLE lit+fog+FRUSTRATIO_2 pixel at (12,8) must match ReferenceBackend bit-exact"
    );
    // Check interior pixel (10, 8) matches ReferenceBackend bit-exact too
    let mid_px_hle = u16::from_be_bytes([px_hle[(8 * 16 + 10) * 2], px_hle[(8 * 16 + 10) * 2 + 1]]);
    let mid_px_ref = u16::from_be_bytes([px_ref[(8 * 16 + 10) * 2], px_ref[(8 * 16 + 10) * 2 + 1]]);
    assert_eq!(
        mid_px_hle, mid_px_ref,
        "HLE lit+fog interior pixel at (10,8) must match ReferenceBackend bit-exact"
    );
}

#[test]
fn wgpu_backend_hle_legacy_tri1_flag_rotates_provoking_vertex_and_rejects_invalid_flag() {
    let mut rdram = vec![0u8; 256 * 1024];
    let imem = [0x7au8; RSP_MEMORY_BANK_SIZE];
    let mut rsp_mem = make_rsp_memory(&imem);

    let (mut backend, _session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    let _ = backend.create(&RenderConfig {
        width: 16,
        height: 16,
        tv_type: TvType::Ntsc,
    });
    let digest = backend.admit_hle_imem_text(&imem, KnownGraphicsUcode::F3dEx);

    let fb_addr = 0x10000u32;
    let mtx_addr = 0x20000u32;
    let vp_addr = 0x20080u32;
    let vtx_addr = 0x20100u32;

    write_n64_identity_mtx(&mut rdram, mtx_addr);
    write_n64_vp_16x16(&mut rdram, vp_addr);
    // v0 = RED, v1 = GREEN, v2 = BLUE
    write_n64_vtx(
        &mut rdram,
        vtx_addr,
        &[
            (0, 1, 0, [255, 0, 0, 255]),
            (-1, -1, 0, [0, 255, 0, 255]),
            (1, -1, 0, [0, 0, 255, 255]),
        ],
    );

    let combine_shade_w0: u32 = (0xfcu32 << 24) | (15u32 << 5) | 31u32;
    let combine_shade_w1: u32 =
        (15u32 << 24) | (7u32 << 21) | (7u32 << 18) | (7u32 << 12) | (4u32 << 6) | 4u32;

    // Flat-shaded legacy G_TRI1 with flag = 1 -> v1 (GREEN) must be provoking color!
    write_dl_words(
        &mut rdram,
        0x2000,
        &[
            cmd_setcimg_rgba16(16, fb_addr),
            cmd_setscissor(0, 0, 16, 16),
            fill_mode_setothermode_h(false),
            cmd_setfillcolor(0x0001_0001),
            cmd_fillrect(0, 0, 15, 15),
            ((0x01 << 24) | (0x03 << 16) | 64, mtx_addr),
            ((0x01 << 24) | (0x02 << 16) | 64, mtx_addr),
            ((0x03 << 24) | (0x80 << 16) | 16, vp_addr),
            (0xb600_0000, 0xffff_ffff),
            (0xb700_0000, 0x0000_0004), // G_SHADE only (flat shading)
            (combine_shade_w0, combine_shade_w1),
            // OneCycle with RGB dither = Disabled (3 << 6) and Alpha dither = Disabled (3 << 4).
            (0xef00_00f0, 0x0000_0000),
            ((0x04 << 24) | (3 << 10) | 47, vtx_addr),
            // flag = 1 in w1[31:24]
            (0xbf00_0000, (1 << 24) | (0 << 16) | (2 << 8) | 4),
            cmd_fullsync(),
            cmd_enddl(false),
        ],
    );
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(0x0000, 0x2000), 0)
            .expect("legacy tri1 flag=1 ok"),
        FrameStatus::Complete
    );
    let mut px = vec![0u8; 16 * 16 * 2];
    RdramView::from_storage(&rdram).copy_logical_bytes(RdramAddr::from_offset(fb_addr), &mut px);
    let center = u16::from_be_bytes([px[(8 * 16 + 8) * 2], px[(8 * 16 + 8) * 2 + 1]]);
    assert_eq!(
        center, 0x07c1,
        "legacy G_TRI1 with flag=1 must rotate v1 (GREEN) into provoking slot"
    );

    // Invalid flag = 3 must decline atomically to LLE
    write_dl_words(
        &mut rdram,
        0x3000,
        &[
            ((0x01 << 24) | (0x03 << 16) | 64, mtx_addr),
            ((0x01 << 24) | (0x02 << 16) | 64, mtx_addr),
            ((0x03 << 24) | (0x80 << 16) | 16, vp_addr),
            ((0x04 << 24) | (3 << 10) | 47, vtx_addr),
            (0xbf00_0000, (3 << 24) | (0 << 16) | (2 << 8) | 4),
            cmd_enddl(false),
        ],
    );
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(0x0000, 0x3000), 0)
            .expect("legacy tri1 flag=3 declines cleanly"),
        FrameStatus::NeedsLle {
            ucode_sha256: digest.as_bytes()
        }
    );
}

#[test]
fn synthetic_f3dex2_perspective_motion_scenes_match_independent_f64_oracle() {
    use crate::interpolation::tests::oracle::OracleFramebuffer;
    use crate::interpolation::tests::scenes::{
        rgba8_to_rgba5551, scene_discriminating_rotation_arm,
        scene_discriminating_translation_midpoint, write_synthetic_f3dex2_scene_to_rdram,
        SyntheticF3dex2Layout,
    };

    let decode_rgba5551_to_rgba8 = |fb_logical: &[u8]| -> Vec<[u8; 4]> {
        fb_logical
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| {
                let px = u16::from_be_bytes([c[0], c[1]]);
                let r5 = ((px >> 11) & 0x1f) as u8;
                let g5 = ((px >> 6) & 0x1f) as u8;
                let b5 = ((px >> 1) & 0x1f) as u8;
                let a = if (px & 1) != 0 { 255u8 } else { 0u8 };
                // Match N64 5->8 expansion used in exact RGBA16 scenes (full 0/31 ends -> 0/255).
                let exp5 = |v: u8| (v << 3) | (v >> 2);
                [exp5(r5), exp5(g5), exp5(b5), a]
            })
            .collect()
    };

    let imem_bytes = [0x7au8; RSP_MEMORY_BANK_SIZE];
    let mut rsp_mem = make_rsp_memory(&imem_bytes);
    let (mut backend, _session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    let _ = backend.create(&RenderConfig {
        width: 320,
        height: 240,
        tv_type: TvType::Ntsc,
    });
    backend.admit_hle_imem_text(&imem_bytes, KnownGraphicsUcode::F3dEx2);

    let layout = SyntheticF3dex2Layout::default();
    let trans_script = scene_discriminating_translation_midpoint(0);
    let expected_cx = [(0.0, 120.0), (0.5, 160.0), (1.0, 180.0)];

    for (alpha, exp_x) in expected_cx {
        let mut rdram = vec![0u8; 1024 * 1024];
        write_synthetic_f3dex2_scene_to_rdram(&mut rdram, &trans_script, alpha, true, layout);
        let status = backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(0x0000, layout.dl_addr), 0)
            .expect("process_task ok");
        assert_eq!(
            status,
            FrameStatus::Complete,
            "alpha={alpha} outcome={:?}",
            backend.last_hle_outcome()
        );
        assert_eq!(backend.last_dp_full_sync(), DpFullSyncStatus::Reached);

        let mut fb_logical = vec![0u8; 320 * 240 * 2];
        RdramView::from_storage(&rdram)
            .copy_logical_bytes(RdramAddr::from_offset(layout.fb_addr), &mut fb_logical);
        let rgba = decode_rgba5551_to_rgba8(&fb_logical);

        // Verify marker centroid against discriminating midpoint truth (120, 160, 180 px).
        let truth_fb = trans_script.oracle_render_framebuffer(alpha, true);
        truth_fb
            .verify_candidate_against_truth(&rgba, trans_script.clear_rgba)
            .unwrap_or_else(|e| panic!("translation alpha={alpha}: {e}"));

        // Find green marker pixels in actual HLE output and verify centroid <= 0.5 px.
        let mut cand_fb = OracleFramebuffer::cleared(320, 240, trans_script.clear_rgba);
        cand_fb.rgba = rgba;
        let (cx, cy, count) = cand_fb
            .centroid_of_color([0, 255, 0, 255])
            .expect("green marker must be rendered");
        assert!(count >= 16, "marker pixel count={count}");
        assert!(
            (cx - exp_x).abs() <= 0.5,
            "HLE rendered centroid x={cx} expected {exp_x} at alpha={alpha}"
        );
        assert!(
            (cy - 120.0).abs() <= 0.5,
            "HLE rendered centroid y={cy} expected 120.0 at alpha={alpha}"
        );

        // Verify protected HUD suffix (8..40, 8..24) carries exact current yellow RGBA5551.
        let expected_hud16 = rgba8_to_rgba5551([255, 255, 0, 255]);
        for py in 8..24usize {
            for px in 8..40usize {
                let off = (py * 320 + px) * 2;
                let got16 = u16::from_be_bytes([fb_logical[off], fb_logical[off + 1]]);
                assert_eq!(got16, expected_hud16, "HUD pixel ({px},{py}) mismatch");
            }
        }
    }

    // Verify discriminating rotation arm scene renders cleanly through HLE at alpha = 0.5.
    let rot_script = scene_discriminating_rotation_arm(0);
    let mut rdram = vec![0u8; 1024 * 1024];
    write_synthetic_f3dex2_scene_to_rdram(&mut rdram, &rot_script, 0.5, true, layout);
    let status = backend
        .process_task(&mut rdram, &mut rsp_mem, &make_task(0x0000, layout.dl_addr), 0)
        .expect("rotation arm process_task ok");
    assert_eq!(status, FrameStatus::Complete);
    let mut fb_logical = vec![0u8; 320 * 240 * 2];
    RdramView::from_storage(&rdram)
        .copy_logical_bytes(RdramAddr::from_offset(layout.fb_addr), &mut fb_logical);
    let rgba = decode_rgba5551_to_rgba8(&fb_logical);
    let truth_rot = rot_script.oracle_render_framebuffer(0.5, true);
    let (exp_cx, exp_cy, _) = truth_rot.centroid_of_object(2).unwrap();
    let expected_color = decode_rgba5551_to_rgba8(&rgba8_to_rgba5551([0, 200, 255, 255]).to_be_bytes())[0];
    let mut cand_rot = OracleFramebuffer::cleared(320, 240, rot_script.clear_rgba);
    cand_rot.rgba = rgba;
    let (got_cx, got_cy, count) = cand_rot
        .centroid_of_color(expected_color)
        .expect("rotation arm marker must be rendered");
    assert!(count >= 8);
    assert!(
        (got_cx - exp_cx).abs() <= 0.5 && (got_cy - exp_cy).abs() <= 0.5,
        "rotation arm HLE centroid ({got_cx}, {got_cy}) vs oracle ({exp_cx}, {exp_cy})"
    );
}

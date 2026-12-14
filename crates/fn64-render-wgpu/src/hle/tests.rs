use fn64_render::{
    DpFullSyncStatus, FrameStatus, OsTask, RenderBackend, RenderConfig, UcodeDigest, M_GFXTASK,
};
use fn64_runtime::{
    rsp::RspMemorySnapshot, RdramAddr, RdramView, RdramViewMut, RspMemory, TvType,
    RSP_MEMORY_BANK_SIZE,
};

use crate::production::WgpuBackend;

use super::{
    lower_display_list, GraphicsHleCatalog, GraphicsHleOutcome, HleFallbackReason,
    KnownGraphicsUcode,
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

    // Valid FillRectangle followed by unsupported RDP opcode SetCombine (0xfc -> 0x3c).
    write_dl_words(
        &mut rdram,
        0x2000,
        &[
            cmd_setcimg_rgba16(16, 0x10000),
            cmd_setscissor(0, 0, 16, 8),
            fill_mode_setothermode_h(true),
            cmd_setfillcolor(0xf801_f801),
            cmd_fillrect(0, 0, 15, 7),
            (0xfc00_0000, 0x0000_0000), // G_SETCOMBINE -> unsupported in HLE Slice 1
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
            reason: HleFallbackReason::UnsupportedRdpOpcode { opcode: 0x3c },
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
fn wgpu_backend_hle_rejects_misaligned_cimg_12bit_width_and_staging_budget() {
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

    // 1. Misaligned SetColorImage address (0x10004, not 64-byte aligned) declines.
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

    // 2. 12-bit SetColorImage width = 1025 (w0 & 0xfff == 1024) must NOT silently
    //    truncate to width=1; at 1025x8x2 = 16400 bytes starting at 0x1e000 it
    //    exceeds 0x20000 RDRAM and declines with DisplayListOutOfBounds.
    let w0_1025 = (0xffu32 << 24) | (2 << 19) | 1024;
    write_dl_words(
        &mut rdram,
        0x3000,
        &[
            (w0_1025, 0x1e000),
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
        .expect("12-bit width ok");
    assert_eq!(
        s2,
        FrameStatus::NeedsLle {
            ucode_sha256: digest.as_bytes(),
        }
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

//! Slice 1A production-level motion verification tests.
//!
//! 1. Proves that the old staged-frame redraw (re-presenting the unmodified
//!    previous or current endpoint framebuffer at `alpha = 0.5`) FAILS the
//!    independent `f64` interior motion oracle on the discriminating
//!    perspective translation fixture.
//! 2. Proves bit-identical guest RDRAM and raw framebuffer bytes between
//!    `MotionPlanner` Off vs Guarded3d execution (zero guest-state mutation).

use std::sync::Arc;

use fn64_render::{DpFullSyncStatus, FrameStatus, OsTask, RenderBackend, RenderConfig, M_GFXTASK};
use fn64_runtime::{
    rsp::RspMemorySnapshot, RdramAddr, RdramView, RspMemory, TvType, RSP_MEMORY_BANK_SIZE,
};
use sha2::{Digest, Sha256};

use crate::hle::KnownGraphicsUcode;
use crate::interpolation::cadence::RationalAlpha;
use crate::interpolation::matching::{MotionPlanner, PlannerIngestOutcome};
use crate::interpolation::scene::{MotionGuardPolicy, OverlayRevision, RetraceOrdinal, TaskSeq};
use crate::interpolation::tests::oracle::OracleFramebuffer;
use crate::interpolation::tests::scenes::{
    scene_discriminating_translation_midpoint, write_synthetic_f3dex2_scene_to_rdram,
    SyntheticF3dex2Layout,
};
use crate::interpolation::ViSwapCount;
use crate::production::WgpuBackend;

fn make_task(dl_addr: u32) -> OsTask {
    OsTask {
        task_type: M_GFXTASK,
        flags: 0,
        ucode_boot: 0,
        ucode_boot_size: 0,
        ucode: 0,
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

fn decode_rgba16_fb(fb_logical: &[u8]) -> Vec<[u8; 4]> {
    fb_logical
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| {
            let px = u16::from_be_bytes([c[0], c[1]]);
            let exp5 = |v: u8| (v << 3) | (v >> 2);
            [
                exp5(((px >> 11) & 0x1f) as u8),
                exp5(((px >> 6) & 0x1f) as u8),
                exp5(((px >> 1) & 0x1f) as u8),
                if (px & 1) != 0 { 255 } else { 0 },
            ]
        })
        .collect()
}

fn run_synthetic_f3dex2_frame(
    backend: &mut WgpuBackend,
    rsp_mem: &mut RspMemory,
    rdram: &mut [u8],
    alpha: f64,
    layout: SyntheticF3dex2Layout,
) -> Vec<[u8; 4]> {
    let script = scene_discriminating_translation_midpoint(0);
    write_synthetic_f3dex2_scene_to_rdram(rdram, &script, alpha, true, layout);
    let status = backend
        .process_task(rdram, rsp_mem, &make_task(layout.dl_addr), 0)
        .expect("process_task ok");
    assert_eq!(status, FrameStatus::Complete);
    assert_eq!(backend.last_dp_full_sync(), DpFullSyncStatus::Reached);

    let mut fb_logical = vec![0u8; 320 * 240 * 2];
    RdramView::from_storage(rdram)
        .copy_logical_bytes(RdramAddr::from_offset(layout.fb_addr), &mut fb_logical);
    decode_rgba16_fb(&fb_logical)
}

#[test]
fn ordinary_staged_frame_redraw_fails_interior_motion_oracle() {
    let imem_bytes = [0x7bu8; RSP_MEMORY_BANK_SIZE];
    let mut rsp_mem = RspMemory::from_snapshot(RspMemorySnapshot::from_complete_banks(
        [0u8; RSP_MEMORY_BANK_SIZE],
        imem_bytes,
        1,
    ));
    let (mut backend, _session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    let _ = backend.create(&RenderConfig {
        width: 320,
        height: 240,
        tv_type: TvType::Ntsc,
    });
    backend.admit_hle_imem_text(&imem_bytes, KnownGraphicsUcode::F3dEx2);

    let layout = SyntheticF3dex2Layout::default();
    let script = scene_discriminating_translation_midpoint(0);

    let mut rdram_prev = vec![0u8; 1024 * 1024];
    let mut rdram_mid = vec![0u8; 1024 * 1024];
    let mut rdram_curr = vec![0u8; 1024 * 1024];

    let staged_prev_rgba =
        run_synthetic_f3dex2_frame(&mut backend, &mut rsp_mem, &mut rdram_prev, 0.0, layout);
    let true_mid_rgba =
        run_synthetic_f3dex2_frame(&mut backend, &mut rsp_mem, &mut rdram_mid, 0.5, layout);
    let staged_curr_rgba =
        run_synthetic_f3dex2_frame(&mut backend, &mut rsp_mem, &mut rdram_curr, 1.0, layout);

    let oracle_mid = script.oracle_render_framebuffer(0.5, true);

    // 1. Old staged-frame redraw (re-presenting prev at alpha = 0.5) MUST FAIL!
    let err_prev = oracle_mid
        .verify_candidate_against_truth(&staged_prev_rgba, script.clear_rgba)
        .expect_err("re-presenting staged prev framebuffer at alpha=0.5 MUST fail interior oracle");
    assert!(err_prev.contains("interior mismatch") || err_prev.contains("unexpected coverage"));

    // 2. Old staged-frame redraw (re-presenting curr at alpha = 0.5) MUST FAIL!
    let err_curr = oracle_mid
        .verify_candidate_against_truth(&staged_curr_rgba, script.clear_rgba)
        .expect_err("re-presenting staged curr framebuffer at alpha=0.5 MUST fail interior oracle");
    assert!(err_curr.contains("interior mismatch") || err_curr.contains("unexpected coverage"));

    // Confirm centroid separation: prev is 40 px off, curr is 20 px off, true mid is <= 0.5 px!
    let mut fb_prev = OracleFramebuffer::cleared(320, 240, script.clear_rgba);
    fb_prev.rgba = staged_prev_rgba;
    let mut fb_curr = OracleFramebuffer::cleared(320, 240, script.clear_rgba);
    fb_curr.rgba = staged_curr_rgba;
    let mut fb_mid = OracleFramebuffer::cleared(320, 240, script.clear_rgba);
    fb_mid.rgba = true_mid_rgba.clone();

    let (prev_cx, _, _) = fb_prev.centroid_of_color([0, 255, 0, 255]).unwrap();
    let (curr_cx, _, _) = fb_curr.centroid_of_color([0, 255, 0, 255]).unwrap();
    let (mid_cx, _, _) = fb_mid.centroid_of_color([0, 255, 0, 255]).unwrap();
    assert!((prev_cx - 160.0).abs() >= 39.0);
    assert!((curr_cx - 160.0).abs() >= 19.0);
    assert!((mid_cx - 160.0).abs() <= 0.5);

    // 3. True 3D midpoint rendering PASSES the independent f64 interior oracle.
    oracle_mid
        .verify_candidate_against_truth(&true_mid_rgba, script.clear_rgba)
        .expect("true 3D midpoint frame must pass independent f64 interior oracle");
}

#[test]
fn motion_planner_off_vs_guarded3d_is_bit_identical_in_guest_rdram() {
    let imem_bytes = [0x7cu8; RSP_MEMORY_BANK_SIZE];
    let layout = SyntheticF3dex2Layout::default();
    let script = scene_discriminating_translation_midpoint(17);
    let field_ns = 16_666_667u64;

    let run_lane = |enable_motion: bool| -> ([u8; 32], usize) {
        let mut rsp_mem = RspMemory::from_snapshot(RspMemorySnapshot::from_complete_banks(
            [0u8; RSP_MEMORY_BANK_SIZE],
            imem_bytes,
            1,
        ));
        let (mut backend, _session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
        let _ = backend.create(&RenderConfig {
            width: 320,
            height: 240,
            tv_type: TvType::Ntsc,
        });
        backend.admit_hle_imem_text(&imem_bytes, KnownGraphicsUcode::F3dEx2);

        let mut planner = MotionPlanner::new(enable_motion, MotionGuardPolicy::v1());
        let mut rdram = vec![0u8; 1024 * 1024];
        let mut interior_planned = 0usize;

        // Run 6 alternating 60 Hz synthetic guest ticks (enough to lock & plan pairs).
        for tick in 1..=6u64 {
            let is_curr = tick % 2 == 0;
            let endpoint_alpha = if is_curr { 1.0 } else { 0.0 };
            let _ = run_synthetic_f3dex2_frame(
                &mut backend,
                &mut rsp_mem,
                &mut rdram,
                endpoint_alpha,
                layout,
            );

            let snap = Arc::new(script.build_snapshot_at_endpoint(
                is_curr,
                TaskSeq::new(tick),
                RetraceOrdinal::new(tick),
                tick * field_ns,
                ViSwapCount::new(tick),
                OverlayRevision::new(tick),
                layout.fb_addr,
                true,
            ));
            let outcome = planner.ingest_snapshot(snap);
            if matches!(outcome, PlannerIngestOutcome::PairAccepted { .. }) {
                let mid = planner
                    .evaluate_active(RationalAlpha::try_new(1, 2).unwrap())
                    .expect("accepted pair must evaluate cleanly at alpha=1/2");
                assert_eq!(mid.draws.len(), 1);
                interior_planned += 1;
            }
        }

        let digest: [u8; 32] = Sha256::digest(&rdram).into();
        (digest, interior_planned)
    };

    let (off_rdram_sha256, off_planned) = run_lane(false);
    let (on_rdram_sha256, on_planned) = run_lane(true);

    assert_eq!(off_planned, 0, "Off lane must plan zero interior subframes");
    assert!(
        on_planned >= 2,
        "Guarded3d lane must plan active interior subframes (got {on_planned})"
    );
    assert_eq!(
        off_rdram_sha256, on_rdram_sha256,
        "guest RDRAM bytes MUST be bit-identical between Off and Guarded3d lanes"
    );
}

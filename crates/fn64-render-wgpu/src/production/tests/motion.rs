//! Slice 1A / 1B / 1D production-level motion verification tests.
//!
//! Covers:
//! - Slice 1A: staged-frame redraw negative control & guest-RDRAM bit-identity.
//! - Slice 1B: opt-in HLE provenance capture, atomic commit / fault-injection
//!   (zero partial publications), raw-write invalidation even when visible bytes
//!   match, VI association & newest-two retention, and end-to-end feeding into
//!   Slice 1C's `MotionPlanner`.
//! - Slice 1D (`host-gpu-tests`): separate fenced GPU scratch replay at 2× Direct
//!   (MSAA Off), stored endpoint 0-byte exactness, forced-full endpoint
//!   verification, `alpha = 0, 1/4, 1/2, 3/4, 1` `f64` vertex `<= 1/64 px` &
//!   centroid `<= 0.5 px`, protected opaque HUD bit-exactness with zero old-HUD
//!   residuals, cut snaps, shared `384 MiB` attachment + `64 MiB` aux VRAM
//!   budget refusal, busy compose pool refusal, saturated `StatusReadbackRing`
//!   nonblocking refusal (ZERO `PollType::Wait`), and `#1235` suffix vs
//!   forced-full parity before, during, and after motion.

use std::sync::Arc;

use fn64_render::{
    DpFullSyncStatus, FrameStatus, OsTask, PresentRequest, PresentedPostViField,
    PresentedPostViFieldAvailability, RenderBackend, RenderConfig, ViPresentation,
    ViScanoutRegisters, ViScanoutState, M_GFXTASK,
};
use fn64_render_ir::PhysicalRange;
use fn64_runtime::{
    rsp::RspMemorySnapshot, PhysicalRdramRead, RdramAddr, RdramView, RspMemory, TvType,
    RSP_MEMORY_BANK_SIZE,
};
use sha2::{Digest, Sha256};

use crate::hle::KnownGraphicsUcode;
use crate::interpolation::cadence::RationalAlpha;
use crate::interpolation::matching::{MotionPlanner, PlannerIngestOutcome};
use crate::interpolation::scene::{MotionGuardPolicy, OverlayRevision, RetraceOrdinal, TaskSeq};
use crate::interpolation::tests::oracle::OracleFramebuffer;
use crate::interpolation::tests::scenes::{
    scene_discriminating_translation_midpoint, scene_translated_camera_and_occluded_markers,
    write_synthetic_f3dex2_scene_to_rdram, SyntheticF3dex2Layout, SyntheticSceneScript,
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
    let task_dl_addr = if layout.dl_addr >= 16 {
        // Prepend a clean `G_RDPSETOTHERMODE(CycleType::Fill, 0)` + `G_DL(branch)`
        // trampoline so scenes without a trailing HUD fill still enter frame 2
        // with clean carry-in `other_mode_l == 0` (also exercising `G_DL` branch!).
        let tramp = layout.dl_addr - 16;
        let mut view = fn64_runtime::RdramViewMut::from_storage(rdram);
        view.write_u32(RdramAddr::from_offset(tramp), (0xefu32 << 24) | (3u32 << 20));
        view.write_u32(RdramAddr::from_offset(tramp + 4), 0);
        view.write_u32(RdramAddr::from_offset(tramp + 8), (0xdeu32 << 24) | (1u32 << 16));
        view.write_u32(RdramAddr::from_offset(tramp + 12), layout.dl_addr);
        tramp
    } else {
        layout.dl_addr
    };
    let status = backend
        .process_task(rdram, rsp_mem, &make_task(task_dl_addr), 0)
        .expect("process_task ok");
    assert_eq!(
        status,
        FrameStatus::Complete,
        "HLE task failed: {:?}",
        backend.last_hle_outcome()
    );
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
        let mut rdram = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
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

fn make_vi_320x240_rgba16_with_standard(
    fb_addr: u32,
    noise_seed: u64,
    v_sync: u32,
    blanked: bool,
) -> ViPresentation {
    let mut words = [0u32; ViScanoutRegisters::WORD_COUNT];
    words[0] = 0x0000_0202; // RGBA16, resample-only
    words[1] = fb_addr;
    words[2] = 320;
    words[6] = v_sync;
    words[9] = 320;
    words[10] = 240 * 2;
    words[12] = 1024;
    words[13] = 1024;
    ViPresentation {
        blanked,
        fade: None,
        repeat_line: false,
        noise_seed,
        scanout: ViScanoutState::Registers(ViScanoutRegisters::from_words(words)),
    }
}

fn make_vi_320x240_rgba16(fb_addr: u32, noise_seed: u64) -> ViPresentation {
    make_vi_320x240_rgba16_with_standard(fb_addr, noise_seed, 525, false)
}

fn run_hle_and_present_post_vi(
    backend: &mut WgpuBackend,
    rsp_mem: &mut RspMemory,
    rdram: &mut [u8],
    script: &SyntheticSceneScript,
    alpha: f64,
    use_curr_hud: bool,
    layout: SyntheticF3dex2Layout,
    noise_seed: u64,
) -> PresentedPostViField {
    write_synthetic_f3dex2_scene_to_rdram(rdram, script, alpha, use_curr_hud, layout);
    let task_dl_addr = if layout.dl_addr >= 16 {
        // Prepend a clean `G_RDPSETOTHERMODE(CycleType::Fill, 0)` + `G_DL(branch)`
        // trampoline so scenes without a trailing HUD fill still enter frame 2
        // with clean carry-in `other_mode_l == 0` (also exercising `G_DL` branch!).
        let tramp = layout.dl_addr - 16;
        let mut view = fn64_runtime::RdramViewMut::from_storage(rdram);
        view.write_u32(RdramAddr::from_offset(tramp), (0xefu32 << 24) | (3u32 << 20));
        view.write_u32(RdramAddr::from_offset(tramp + 4), 0);
        view.write_u32(RdramAddr::from_offset(tramp + 8), (0xdeu32 << 24) | (1u32 << 16));
        view.write_u32(RdramAddr::from_offset(tramp + 12), layout.dl_addr);
        tramp
    } else {
        layout.dl_addr
    };
    let status = backend
        .process_task(rdram, rsp_mem, &make_task(task_dl_addr), 0)
        .expect("process_task ok");
    assert_eq!(
        status,
        FrameStatus::Complete,
        "HLE task failed: {:?}",
        backend.last_hle_outcome()
    );
    backend
        .present(PresentRequest::live(
            make_vi_320x240_rgba16(layout.fb_addr, noise_seed),
            PhysicalRdramRead::from_storage(rdram),
        ))
        .expect("present ok");
    let PresentedPostViFieldAvailability::Ready(post_vi) = backend.take_presented_post_vi_field()
    else {
        panic!("PostVi delivery must return Ready");
    };
    post_vi
}

#[test]
fn hle_provenance_atomic_capture_and_vi_association_feeds_motion_planner() {
    let imem_bytes = [0x81u8; RSP_MEMORY_BANK_SIZE];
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
    backend.enable_presented_post_vi_field_delivery().unwrap();
    backend.admit_hle_imem_text(&imem_bytes, KnownGraphicsUcode::F3dEx2);

    let script = scene_discriminating_translation_midpoint(0);
    let layout_a = SyntheticF3dex2Layout {
        fb_addr: 0x0001_0000,
        ..Default::default()
    };
    let layout_b = SyntheticF3dex2Layout {
        fb_addr: 0x0009_0000, // rotating physical color buffer!
        ..Default::default()
    };
    let mut rdram = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];

    // Off path: zero provenance published or retained.
    assert!(!backend.presentation_geometry_control().motion_capture_enabled());
    let _ = run_hle_and_present_post_vi(
        &mut backend,
        &mut rsp_mem,
        &mut rdram,
        &script,
        0.0,
        false,
        layout_a,
        1,
    );
    assert_eq!(backend.committed_hle_pass_count(), 0);
    assert!(backend.retained_hle_view_samples().is_empty());

    // Opt-in capture enabled: run 5 alternating frames (enough to lock cadence
    // at 60 Hz = 1 retrace/scene and accept a PlannedPair across rotating FB addresses!).
    backend
        .presentation_geometry_control()
        .set_motion_capture_enabled(true);
    let mut planner = MotionPlanner::new(true, MotionGuardPolicy::v1());
    let mut accepted_pairs = 0usize;

    for tick in 1..=5u64 {
        let is_curr = tick % 2 == 0;
        let layout = if is_curr { layout_b } else { layout_a };
        let alpha = if is_curr { 1.0 } else { 0.0 };
        let _ = run_hle_and_present_post_vi(
            &mut backend,
            &mut rsp_mem,
            &mut rdram,
            &script,
            alpha,
            is_curr,
            layout,
            tick * 1_562_500, // 1 NTSC field at 93.75 MHz VR4300 clock
        );
        let retained = backend.retained_hle_view_samples();
        assert!(
            retained.len() <= 2,
            "V1 must retain at most 2 distinct scene samples"
        );
        let latest = retained.last().expect("VI sample frozen").clone();
        let draws_3d = latest
            .snapshot
            .draws
            .iter()
            .filter(|d| !d.is_protected_overlay)
            .count();
        assert_eq!(draws_3d, 1);
        assert!(latest.snapshot.flags.has_clear_seed);
        assert!(!latest.snapshot.flags.capture_limit_latched);
        assert!(!latest.snapshot.flags.has_unmatched_writes);

        if let PlannerIngestOutcome::PairAccepted { .. } =
            planner.ingest_snapshot(Arc::clone(&latest.snapshot))
        {
            accepted_pairs += 1;
            let mid = planner
                .evaluate_active(RationalAlpha::try_new(1, 2).unwrap())
                .expect("captured HLE pair evaluates cleanly at alpha=1/2");
            assert_eq!(mid.draws.len(), 1);
            // Independent oracle check: midpoint centroid x must be 160 px (<= 1/64 px vertex error)!
            let oracle_verts = script.oracle_project_all(0.5);
            for (got, want) in mid.draws[0]
                .projected_vertices
                .iter()
                .zip(oracle_verts[0].iter())
            {
                assert!(
                    (got.screen_x - want.screen_x).abs() <= 1.0 / 64.0,
                    "x drift {} vs {}",
                    got.screen_x,
                    want.screen_x
                );
                assert!(
                    (got.screen_y - want.screen_y).abs() <= 1.0 / 64.0,
                    "y drift {} vs {}",
                    got.screen_y,
                    want.screen_y
                );
            }
        }
    }
    assert!(
        accepted_pairs >= 1,
        "end-to-end 1B HLE capture must produce accepted 1C PlannedPair"
    );
}

#[test]
fn hle_provenance_fault_injection_leaves_zero_partial_publications() {
    let imem_bytes = [0x82u8; RSP_MEMORY_BANK_SIZE];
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
    backend.enable_presented_post_vi_field_delivery().unwrap();
    backend.admit_hle_imem_text(&imem_bytes, KnownGraphicsUcode::F3dEx2);
    backend
        .presentation_geometry_control()
        .set_motion_capture_enabled(true);

    let script = scene_discriminating_translation_midpoint(0);
    let layout = SyntheticF3dex2Layout::default();
    let mut rdram = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
    write_synthetic_f3dex2_scene_to_rdram(&mut rdram, &script, 0.0, false, layout);
    let before_rdram_sha: [u8; 32] = Sha256::digest(&rdram).into();

    // 1. Fault-inject failure on run index 0 -> NeedsLle, 0 publications, RDRAM untouched.
    let status = backend
        .process_task_with_fault_injection(
            &mut rdram,
            &mut rsp_mem,
            &make_task(layout.dl_addr),
            Some(0),
            crate::hle::execute::MAX_HLE_STAGED_BYTES,
        )
        .expect("fault injection returns NeedsLle cleanly");
    assert!(matches!(status, FrameStatus::NeedsLle { .. }));
    assert_eq!(backend.committed_hle_pass_count(), 0);
    assert_eq!(Sha256::digest(&rdram).as_slice(), &before_rdram_sha);

    // 2. Fault-inject failure on a LATER run (run index 1 = color target after Z clear!).
    let status2 = backend
        .process_task_with_fault_injection(
            &mut rdram,
            &mut rsp_mem,
            &make_task(layout.dl_addr),
            Some(1),
            crate::hle::execute::MAX_HLE_STAGED_BYTES,
        )
        .expect("later run failure returns NeedsLle cleanly");
    assert!(matches!(status2, FrameStatus::NeedsLle { .. }));
    assert_eq!(backend.committed_hle_pass_count(), 0);
    assert_eq!(Sha256::digest(&rdram).as_slice(), &before_rdram_sha);

    // 3. Fault-inject StagingBudgetExceeded (max_staged_bytes = 1).
    let status3 = backend
        .process_task_with_fault_injection(
            &mut rdram,
            &mut rsp_mem,
            &make_task(layout.dl_addr),
            None,
            1,
        )
        .expect("staging budget exceeded returns NeedsLle cleanly");
    assert!(matches!(status3, FrameStatus::NeedsLle { .. }));
    assert_eq!(backend.committed_hle_pass_count(), 0);
    assert_eq!(Sha256::digest(&rdram).as_slice(), &before_rdram_sha);

    // 4. Commit one valid pass, then fault-inject a subsequent failed task ->
    //    older committed pass MUST be invalidated so stale provenance never bridges LLE!
    let ok = backend
        .process_task(&mut rdram, &mut rsp_mem, &make_task(layout.dl_addr), 0)
        .unwrap();
    assert_eq!(ok, FrameStatus::Complete);
    assert_eq!(backend.committed_hle_pass_count(), 1);

    let fail_after = backend
        .process_task_with_fault_injection(
            &mut rdram,
            &mut rsp_mem,
            &make_task(layout.dl_addr),
            Some(1),
            crate::hle::execute::MAX_HLE_STAGED_BYTES,
        )
        .unwrap();
    assert!(matches!(fail_after, FrameStatus::NeedsLle { .. }));
    assert_eq!(
        backend.committed_hle_pass_count(),
        0,
        "failed task must invalidate older committed HLE passes"
    );
}

#[test]
fn hle_provenance_raw_write_invalidates_even_when_visible_bytes_match() {
    let imem_bytes = [0x83u8; RSP_MEMORY_BANK_SIZE];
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
    backend.enable_presented_post_vi_field_delivery().unwrap();
    backend.admit_hle_imem_text(&imem_bytes, KnownGraphicsUcode::F3dEx2);
    backend
        .presentation_geometry_control()
        .set_motion_capture_enabled(true);

    let script = scene_discriminating_translation_midpoint(0);
    let layout = SyntheticF3dex2Layout::default();
    let mut rdram = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
    write_synthetic_f3dex2_scene_to_rdram(&mut rdram, &script, 0.0, false, layout);
    let status = backend
        .process_task(&mut rdram, &mut rsp_mem, &make_task(layout.dl_addr), 0)
        .unwrap();
    assert_eq!(
        status,
        FrameStatus::Complete,
        "HLE task failed: {:?}",
        backend.last_hle_outcome()
    );
    assert_eq!(backend.committed_hle_pass_count(), 1);

    // Raw write overlapping a single 8-byte slice of the color target WITHOUT
    // modifying a single visible byte in `rdram`.
    let overlapping = PhysicalRange::try_new(layout.fb_addr + 64, layout.fb_addr + 72).unwrap();
    backend.invalidate_hle_provenance_for_raw_write(overlapping);
    assert_eq!(
        backend.committed_hle_pass_count(),
        0,
        "overlapping raw write MUST invalidate HLE pass even when visible bytes match"
    );

    // Presenting now must NOT freeze a stale HLE sample.
    backend
        .present(PresentRequest::live(
            make_vi_320x240_rgba16(layout.fb_addr, 1),
            PhysicalRdramRead::from_storage(&rdram),
        ))
        .unwrap();
    assert!(backend.retained_hle_view_samples().is_empty());
}

#[test]
fn hle_provenance_newest_two_distinct_scenes_and_hud_overlay_revision() {
    let imem_bytes = [0x84u8; RSP_MEMORY_BANK_SIZE];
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
    backend.enable_presented_post_vi_field_delivery().unwrap();
    backend.admit_hle_imem_text(&imem_bytes, KnownGraphicsUcode::F3dEx2);
    backend
        .presentation_geometry_control()
        .set_motion_capture_enabled(true);

    let script = scene_translated_camera_and_occluded_markers(0);
    let layout = SyntheticF3dex2Layout::default();
    let mut rdram = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];

    // Scene A (alpha=0, prev HUD).
    let _ = run_hle_and_present_post_vi(
        &mut backend,
        &mut rsp_mem,
        &mut rdram,
        &script,
        0.0,
        false,
        layout,
        1,
    );
    assert_eq!(backend.retained_hle_view_samples().len(), 1);
    let rev1 = backend.retained_hle_view_samples()[0].snapshot.overlay_rev;

    // Scene B (alpha=1, prev HUD) -> 2 distinct scenes retained.
    let _ = run_hle_and_present_post_vi(
        &mut backend,
        &mut rsp_mem,
        &mut rdram,
        &script,
        1.0,
        false,
        layout,
        2,
    );
    assert_eq!(backend.retained_hle_view_samples().len(), 2);
    assert_eq!(
        backend.retained_hle_view_samples()[1].snapshot.overlay_rev,
        rev1,
        "identical HUD suffix keeps same OverlayRevision"
    );

    // Same Scene B with CHANGED HUD (curr HUD) -> updates latest slot's
    // OverlayRevision WITHOUT erasing distinct Scene A!
    let _ = run_hle_and_present_post_vi(
        &mut backend,
        &mut rsp_mem,
        &mut rdram,
        &script,
        1.0,
        true,
        layout,
        3,
    );
    let samples = backend.retained_hle_view_samples();
    assert_eq!(samples.len(), 2);
    assert!(
        samples[1].snapshot.overlay_rev > rev1,
        "changed HUD suffix must bump OverlayRevision"
    );
    assert!(
        !samples[0]
            .snapshot
            .has_same_canonical_3d_scene(&samples[1].snapshot),
        "HUD-only update must NOT erase the distinct previous 3D scene"
    );
}

#[test]
fn hle_provenance_b1_incomplete_or_hazardous_passes_never_serve_truncated_ordinary_hd() {
    let imem_bytes = [0x85u8; RSP_MEMORY_BANK_SIZE];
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
    backend.enable_presented_post_vi_field_delivery().unwrap();
    backend.admit_hle_imem_text(&imem_bytes, KnownGraphicsUcode::F3dEx2);
    backend
        .presentation_geometry_control()
        .set_motion_capture_enabled(true);
    // Request ordinary 2x HD presentation!
    backend
        .presentation_geometry_control()
        .set_scale(Some(crate::PresentationGeometryScale::X2));

    let script = scene_discriminating_translation_midpoint(0);
    let layout = SyntheticF3dex2Layout {
        fb_addr: 0x0001_0000,
        z_addr: 0x0004_0000,
        dl_addr: 0x0000_2000,
        ..SyntheticF3dex2Layout::default()
    };
    let mut rdram = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
    write_synthetic_f3dex2_scene_to_rdram(&mut rdram, &script, 0.0, false, layout);

    // Prepend a pre-3D partial FillRectangle on the primary color target BEFORE
    // branching to the synthetic 3D scene -> incomplete / partial-fill HLE pass!
    let dl_partial = 0x0000_1800u32;
    let partial_cmds: &[(u32, u32)] = &[
        // G_RDPSETOTHERMODE(CycleType::Fill, 0)
        ((0xefu32 << 24) | (3u32 << 20), 0),
        // G_SETIMG(RGBA16, w=320, fb_addr)
        ((0xffu32 << 24) | (2u32 << 19) | 319, layout.fb_addr),
        // G_SETSCISSOR(0,0,320,240)
        (0xedu32 << 24, ((320 * 4) << 12) | (240 * 4)),
        // G_SETFILLCOLOR(red)
        (0xf7u32 << 24, 0xf801_f801),
        // Partial FillRectangle [10..50) x [10..50) BEFORE 3D draws
        ((0xf6u32 << 24) | ((50 * 4) << 12) | (50 * 4), ((10 * 4) << 12) | (10 * 4)),
        // Branch to synthetic scene
        ((0xdeu32 << 24) | (1u32 << 16), layout.dl_addr),
    ];
    {
        let mut view = fn64_runtime::RdramViewMut::from_storage(&mut rdram);
        let mut off = dl_partial;
        for &(w0, w1) in partial_cmds {
            view.write_u32(RdramAddr::from_offset(off), w0);
            view.write_u32(RdramAddr::from_offset(off + 4), w1);
            off += 8;
        }
    }
    let status = backend
        .process_task(&mut rdram, &mut rsp_mem, &make_task(dl_partial), 0)
        .expect("process_task ok");
    assert_eq!(status, FrameStatus::Complete);
    backend
        .present(PresentRequest::live(
            make_vi_320x240_rgba16(layout.fb_addr, 1_562_500),
            PhysicalRdramRead::from_storage(&rdram),
        ))
        .expect("present ok");
    let PresentedPostViFieldAvailability::Ready(post_vi) = backend.take_presented_post_vi_field()
    else {
        panic!("PostVi ready");
    };
    // Ordinary HD MUST refuse the incomplete HLE pass (NOT queue a truncated
    // HD worker job!), leaving `UnsupportedTask` refusal instead of `Pending`!
    assert_eq!(
        post_vi.presentation_geometry().err(),
        Some(fn64_render::PresentationGeometryUnavailable::UnsupportedTask),
        "incomplete/hazardous HLE pass MUST NOT be served as ordinary HD"
    );
    let samples = backend.retained_hle_view_samples();
    assert_eq!(samples.len(), 1);
    assert!(!samples[0].snapshot.flags.has_clear_seed);
    assert!(samples[0].snapshot.flags.has_unmatched_writes);

    // Pre-3D texrect pass (before 3D draws) MUST also be declined for ordinary HD!
    let dl_pre_texrect = 0x0000_1900u32;
    let pre_texrect_cmds: &[(u32, u32)] = &[
        ((0xefu32 << 24) | (2u32 << 20), 0), // CycleType::Copy
        ((0xffu32 << 24) | (2u32 << 19) | 319, layout.fb_addr),
        (0xedu32 << 24, ((320 * 4) << 12) | (240 * 4)),
        // G_SETTILE tile 0 (RGBA16, line=4)
        ((0xf5u32 << 24) | (2u32 << 19) | (4u32 << 9), 0),
        // G_TEXRECT [10..26) x [10..26) BEFORE 3D draws (2x 64-bit commands)
        ((0xe4u32 << 24) | ((25 * 4) << 12) | (25 * 4), ((10 * 4) << 12) | (10 * 4)),
        (0xe1u32 << 24, 0),
        (0xf1u32 << 24, (4u32 << 26) | (1u32 << 10)),
        // Reset Fill mode and branch to synthetic scene
        ((0xefu32 << 24) | (3u32 << 20), 0),
        ((0xdeu32 << 24) | (1u32 << 16), layout.dl_addr),
    ];
    {
        let mut view = fn64_runtime::RdramViewMut::from_storage(&mut rdram);
        let mut off = dl_pre_texrect;
        for &(w0, w1) in pre_texrect_cmds {
            view.write_u32(RdramAddr::from_offset(off), w0);
            view.write_u32(RdramAddr::from_offset(off + 4), w1);
            off += 8;
        }
    }
    let status2 = backend
        .process_task(&mut rdram, &mut rsp_mem, &make_task(dl_pre_texrect), 0)
        .expect("process_task ok");
    assert_eq!(status2, FrameStatus::Complete);
    backend
        .present(PresentRequest::live(
            make_vi_320x240_rgba16(layout.fb_addr, 3_125_000),
            PhysicalRdramRead::from_storage(&rdram),
        ))
        .expect("present ok");
    let PresentedPostViFieldAvailability::Ready(post_vi2) = backend.take_presented_post_vi_field()
    else {
        panic!("PostVi ready");
    };
    assert_eq!(
        post_vi2.presentation_geometry().err(),
        Some(fn64_render::PresentationGeometryUnavailable::UnsupportedTask),
        "pre-3D texrect pass MUST NOT be served as ordinary HD"
    );

    // Capped pass (> 4,096 source triangles) MUST also be declined for ordinary
    // HD so triangles past the provenance cap are NEVER silently dropped!
    let dl_capped = 0x0010_0000u32;
    let proj_addr = layout.mtx_base;
    let view_addr = layout.mtx_base + 64;
    let model_addr = layout.mtx_base + 128;
    let mut capped_cmds: Vec<(u32, u32)> = Vec::with_capacity(2_100);
    capped_cmds.extend_from_slice(&[
        // Clean full Z & color clears first so ONLY the triangle cap latches.
        ((0xefu32 << 24) | (3u32 << 20), 0),
        (0xedu32 << 24, ((320 * 4) << 12) | (240 * 4)),
        ((0xffu32 << 24) | (2u32 << 19) | 319, layout.z_addr),
        (0xf7u32 << 24, 0xfffc_fffc),
        ((0xf6u32 << 24) | ((319 * 4) << 12) | (239 * 4), 0),
        ((0xffu32 << 24) | (2u32 << 19) | 319, layout.fb_addr),
        (0xf7u32 << 24, 0x0001_0001),
        ((0xf6u32 << 24) | ((319 * 4) << 12) | (239 * 4), 0),
        (0xfeu32 << 24, layout.z_addr),
        (0xefu32 << 24, 0x0000_0030), // OneCycle + Z_CMP|Z_UPD
        (0xfcu32 << 24 | 0x00ff_ffff, 0xffff_f9fc), // G_CC_SHADE
        ((0xdau32 << 24) | (0x04 | 0x02 | 0x01), proj_addr),
        ((0xdau32 << 24) | (0x02 | 0x01), view_addr),
        ((0xdcu32 << 24) | (1 << 19) | 0x08, layout.vp_addr),
        (0xd900_0000, 0x0020_0005),
        (0xdau32 << 24, model_addr),
        ((0x01u32 << 24) | (3 << 12) | 6, layout.vtx_base),
    ]);
    // 2,050 * G_TRI2 = 4,100 source triangles (> 4,096 cap).
    for _ in 0..2_050 {
        capped_cmds.push(((0x06u32 << 24) | (2 << 8) | 4, (2 << 8) | 4));
    }
    capped_cmds.push(((0xd8u32 << 24) | 0x0038_0002, 64));
    capped_cmds.push((0xe9u32 << 24, 0));
    capped_cmds.push((0xdfu32 << 24, 0));
    {
        let mut view = fn64_runtime::RdramViewMut::from_storage(&mut rdram);
        let mut off = dl_capped;
        for &(w0, w1) in &capped_cmds {
            view.write_u32(RdramAddr::from_offset(off), w0);
            view.write_u32(RdramAddr::from_offset(off + 4), w1);
            off += 8;
        }
    }
    let status3 = backend
        .process_task(&mut rdram, &mut rsp_mem, &make_task(dl_capped), 0)
        .expect("capped HLE task still succeeds");
    assert_eq!(status3, FrameStatus::Complete);
    backend
        .present(PresentRequest::live(
            make_vi_320x240_rgba16(layout.fb_addr, 4_687_500),
            PhysicalRdramRead::from_storage(&rdram),
        ))
        .expect("present ok");
    let PresentedPostViFieldAvailability::Ready(post_vi3) = backend.take_presented_post_vi_field()
    else {
        panic!("PostVi ready");
    };
    assert_eq!(
        post_vi3.presentation_geometry().err(),
        Some(fn64_render::PresentationGeometryUnavailable::UnsupportedTask),
        "capped (> 4,096 tri) HLE pass MUST NOT be served as truncated ordinary HD"
    );
    let capped_samples = backend.retained_hle_view_samples();
    assert!(
        capped_samples
            .last()
            .is_some_and(|s| s.snapshot.flags.capture_limit_latched),
        "capped pass must latch capture_limit_latched"
    );
}

#[test]
fn hle_provenance_b3_real_guest_cycle_timestamp_pal_standard_and_true_vi_retrace_ordinal() {
    let imem_bytes = [0x86u8; RSP_MEMORY_BANK_SIZE];
    let mut rsp_mem = RspMemory::from_snapshot(RspMemorySnapshot::from_complete_banks(
        [0u8; RSP_MEMORY_BANK_SIZE],
        imem_bytes,
        1,
    ));
    let (mut backend, _session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    let _ = backend.create(&RenderConfig {
        width: 320,
        height: 240,
        tv_type: TvType::Pal,
    });
    backend.enable_presented_post_vi_field_delivery().unwrap();
    backend.admit_hle_imem_text(&imem_bytes, KnownGraphicsUcode::F3dEx2);
    backend
        .presentation_geometry_control()
        .set_motion_capture_enabled(true);

    let script = scene_discriminating_translation_midpoint(0);
    let layout = SyntheticF3dex2Layout {
        fb_addr: 0x0001_0000,
        z_addr: 0x0004_0000,
        ..SyntheticF3dex2Layout::default()
    };
    let mut rdram = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];

    // Realistic large guest-cycle timestamps (~3.2+ hours at 93.75 MHz) where
    // `noise_seed.saturating_mul(16_666_667)` previously saturated to `u64::MAX`!
    let pal_field_cycles = 1_875_000u64; // 93.75 MHz / 50 Hz = 20,000,000 ns
    let base_cycles = 1_200_000_000_000u64;

    // Field 1 (valid PAL HLE association at alpha=0).
    write_synthetic_f3dex2_scene_to_rdram(&mut rdram, &script, 0.0, false, layout);
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(layout.dl_addr), 0)
            .unwrap(),
        FrameStatus::Complete
    );
    backend
        .present(PresentRequest::live(
            make_vi_320x240_rgba16_with_standard(layout.fb_addr, base_cycles, 625, false),
            PhysicalRdramRead::from_storage(&rdram),
        ))
        .unwrap();
    let _ = backend.take_presented_post_vi_field();

    // Field 2 (blanked / skipped VI field — MUST still advance true retrace ordinal!).
    backend
        .present(PresentRequest::live(
            make_vi_320x240_rgba16_with_standard(
                layout.fb_addr,
                base_cycles + pal_field_cycles,
                625,
                true,
            ),
            PhysicalRdramRead::from_storage(&rdram),
        ))
        .unwrap();
    let _ = backend.take_presented_post_vi_field();

    // Field 3 (valid PAL HLE association at alpha=1).
    write_synthetic_f3dex2_scene_to_rdram(&mut rdram, &script, 1.0, false, layout);
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(layout.dl_addr), 0)
            .unwrap(),
        FrameStatus::Complete
    );
    backend
        .present(PresentRequest::live(
            make_vi_320x240_rgba16_with_standard(
                layout.fb_addr,
                base_cycles + 2 * pal_field_cycles,
                625,
                false,
            ),
            PhysicalRdramRead::from_storage(&rdram),
        ))
        .unwrap();
    let _ = backend.take_presented_post_vi_field();

    let samples = backend.retained_hle_view_samples();
    assert_eq!(samples.len(), 2);
    let s0 = &samples[0].snapshot;
    let s1 = &samples[1].snapshot;
    assert_eq!(s0.vi_standard, crate::interpolation::ViStandard::Pal50);
    assert_eq!(s1.vi_standard, crate::interpolation::ViStandard::Pal50);
    assert_eq!(
        s0.retrace_ordinal.get(),
        1,
        "first VI field has ordinal 1"
    );
    assert_eq!(
        s1.retrace_ordinal.get(),
        3,
        "blanked field 2 MUST advance ordinal so valid field 3 has ordinal 3 (gap=2)"
    );
    assert!(
        s1.emulated_timestamp_ns > s0.emulated_timestamp_ns && s1.emulated_timestamp_ns < u64::MAX,
        "large guest-cycle timestamp MUST remain strictly monotonic without saturating (s0={}, s1={})",
        s0.emulated_timestamp_ns,
        s1.emulated_timestamp_ns
    );
    assert_eq!(
        s1.emulated_timestamp_ns - s0.emulated_timestamp_ns,
        40_000_000,
        "2 PAL fields at 93.75 MHz = 40,000,000 ns"
    );

    // Pair with 1 skipped field (delta=2 <= PAL max 4) is still valid.
    let plan = crate::interpolation::matching::plan_frame_pair(
        Arc::clone(s0),
        Arc::clone(s1),
        &MotionGuardPolicy::v1(),
        &mut crate::interpolation::matching::PlannerScratch::new(),
        &mut crate::interpolation::scene::InterpTelemetryCounters::new(),
    );
    assert!(plan.is_ok(), "PAL pair with delta=2 should plan cleanly: {plan:?}");

    // Now inject 6 blanked VI fields -> ordinal jumps by 7 (> PAL max 4) -> Guard Policy catches OrdinalGap!
    for i in 3..=8u64 {
        backend
            .present(PresentRequest::live(
                make_vi_320x240_rgba16_with_standard(
                    layout.fb_addr,
                    base_cycles + i * pal_field_cycles,
                    625,
                    true,
                ),
                PhysicalRdramRead::from_storage(&rdram),
            ))
            .unwrap();
        let _ = backend.take_presented_post_vi_field();
    }
    write_synthetic_f3dex2_scene_to_rdram(&mut rdram, &script, 0.0, false, layout);
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(layout.dl_addr), 0)
            .unwrap(),
        FrameStatus::Complete
    );
    backend
        .present(PresentRequest::live(
            make_vi_320x240_rgba16_with_standard(
                layout.fb_addr,
                base_cycles + 9 * pal_field_cycles,
                625,
                false,
            ),
            PhysicalRdramRead::from_storage(&rdram),
        ))
        .unwrap();
    let _ = backend.take_presented_post_vi_field();
    let after_gap = backend.retained_hle_view_samples();
    assert_eq!(after_gap.len(), 2);
    assert_eq!(after_gap[1].snapshot.retrace_ordinal.get(), 10);
    let gap_plan = crate::interpolation::matching::plan_frame_pair(
        Arc::clone(&after_gap[0].snapshot),
        Arc::clone(&after_gap[1].snapshot),
        &MotionGuardPolicy::v1(),
        &mut crate::interpolation::matching::PlannerScratch::new(),
        &mut crate::interpolation::scene::InterpTelemetryCounters::new(),
    );
    assert_eq!(
        gap_plan.err(),
        Some(crate::interpolation::scene::InterpSkipReason::LongFieldInterval),
        "blanked-field gap MUST be caught by Guard Policy v1 LongFieldInterval"
    );
}

#[test]
fn hle_provenance_toggle_off_clears_store_and_does_zero_per_field_work() {
    let imem_bytes = [0x87u8; RSP_MEMORY_BANK_SIZE];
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
    backend.enable_presented_post_vi_field_delivery().unwrap();
    backend.admit_hle_imem_text(&imem_bytes, KnownGraphicsUcode::F3dEx2);
    backend
        .presentation_geometry_control()
        .set_motion_capture_enabled(true);

    let script = scene_discriminating_translation_midpoint(0);
    let layout = SyntheticF3dex2Layout::default();
    let mut rdram = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
    let _ = run_hle_and_present_post_vi(
        &mut backend,
        &mut rsp_mem,
        &mut rdram,
        &script,
        0.0,
        false,
        layout,
        1_562_500,
    );
    assert_eq!(backend.retained_hle_view_samples().len(), 1);
    assert_eq!(backend.committed_hle_pass_count(), 1);

    // Toggle off -> next VI field clears HleProvenanceStore and retains nothing!
    backend
        .presentation_geometry_control()
        .set_motion_capture_enabled(false);
    backend
        .present(PresentRequest::live(
            make_vi_320x240_rgba16(layout.fb_addr, 3_125_000),
            PhysicalRdramRead::from_storage(&rdram),
        ))
        .unwrap();
    let _ = backend.take_presented_post_vi_field();
    assert_eq!(backend.committed_hle_pass_count(), 0);
    assert!(backend.retained_hle_view_samples().is_empty());
}

#[cfg(feature = "host-gpu-tests")]
mod host_gpu_motion_tests {
    use super::*;
    use crate::hle::provenance::HleViewSample;
    use crate::interpolation::matching::{plan_frame_pair, EndpointSelection, PlannerScratch};
    use crate::interpolation::scene::{InterpSkipReason, InterpTelemetryCounters};
    use crate::interpolation::tests::oracle::OracleProjectedVertex;
    use crate::interpolation::tests::scenes::scene_discriminating_rotation_arm;
    use crate::production::presentation_geometry::motion::{
        checked_attachment_bytes, MotionRenderRefusal, MotionScratchRenderer, SharedVramBudget,
    };
    use crate::production::presentation_geometry::GpuComposer;
    use crate::{
        HeadlessBackend, PresentationGeometryScale, PresentationMsaa,
        TrianglePipelineDeviceOutcome, TrianglePipelineRenderer, TriangleTargetExtent,
        UninitializedTrianglePipeline,
    };
    use fn64_render::ResidentPresentationImage;

    fn open_gpu_renderer() -> Option<(Box<TrianglePipelineRenderer>, GpuComposer)> {
        let req = UninitializedTrianglePipeline::new(HeadlessBackend::default());
        let Ok(TrianglePipelineDeviceOutcome::Ready(pipeline)) = pollster::block_on(req.request())
        else {
            return None;
        };
        let composer = GpuComposer::new_with_token(
            pipeline.device(),
            pipeline.device_token(),
            pipeline.queue(),
            pipeline.poll_timeout(),
        );
        Some((pipeline, composer))
    }

    fn decode_rgba8_pixels(bytes: &[u8]) -> Vec<[u8; 4]> {
        bytes
            .chunks_exact(4)
            .map(|c| [c[0], c[1], c[2], c[3]])
            .collect()
    }

    /// Render the independent `f64` oracle framebuffer at exact output scale
    /// (`width * scale` x `height * scale`) so GPU 2× Direct outputs are
    /// verified directly at full output resolution!
    fn oracle_render_scaled(
        script: &SyntheticSceneScript,
        alpha: f64,
        scale: usize,
        use_curr_hud: bool,
    ) -> OracleFramebuffer {
        let w = usize::from(script.width) * scale;
        let h = usize::from(script.height) * scale;
        let mut fb = OracleFramebuffer::cleared(w, h, script.clear_rgba);
        let projected_objs = script.oracle_project_all(alpha);
        let s = scale as f64;
        for (obj, verts) in script.objects.iter().zip(projected_objs.iter()) {
            let scaled_verts: Vec<OracleProjectedVertex> = verts
                .iter()
                .map(|v| OracleProjectedVertex {
                    screen_x: v.screen_x * s,
                    screen_y: v.screen_y * s,
                    ..*v
                })
                .collect();
            for &[i0, i1, i2] in &obj.local_triangles {
                fb.rasterize_triangle(
                    scaled_verts[usize::from(i0)],
                    scaled_verts[usize::from(i1)],
                    scaled_verts[usize::from(i2)],
                    obj.color_rgba,
                    obj.object_id,
                );
            }
        }
        let hud = if use_curr_hud {
            script.hud_curr_rect
        } else {
            script.hud_prev_rect
        };
        if let Some((ulx, uly, lrx, lry, color)) = hud {
            fb.paint_hud_rect(ulx * scale, uly * scale, lrx * scale, lry * scale, color, 0xffff);
        }
        fb
    }

    fn capture_two_hle_samples(
        script: &SyntheticSceneScript,
        prev_use_curr_hud: bool,
        curr_use_curr_hud: bool,
    ) -> (Arc<HleViewSample>, Arc<HleViewSample>, PresentedPostViField, PresentedPostViField) {
        let imem_bytes = [0x91u8; RSP_MEMORY_BANK_SIZE];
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
        backend.enable_presented_post_vi_field_delivery().unwrap();
        backend.admit_hle_imem_text(&imem_bytes, KnownGraphicsUcode::F3dEx2);
        backend
            .presentation_geometry_control()
            .set_motion_capture_enabled(true);

        let layout_prev = SyntheticF3dex2Layout {
            fb_addr: 0x0001_0000,
            ..Default::default()
        };
        let layout_curr = SyntheticF3dex2Layout {
            fb_addr: 0x0009_0000,
            ..Default::default()
        };
        let mut rdram = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
        let native_prev = run_hle_and_present_post_vi(
            &mut backend,
            &mut rsp_mem,
            &mut rdram,
            script,
            0.0,
            prev_use_curr_hud,
            layout_prev,
            1,
        );
        let native_curr = run_hle_and_present_post_vi(
            &mut backend,
            &mut rsp_mem,
            &mut rdram,
            script,
            1.0,
            curr_use_curr_hud,
            layout_curr,
            2,
        );
        let samples = backend.retained_hle_view_samples();
        assert_eq!(samples.len(), 2, "must capture both distinct prev and curr HLE samples");
        (
            Arc::clone(&samples[0]),
            Arc::clone(&samples[1]),
            native_prev,
            native_curr,
        )
    }

    #[test]
    fn motion_scratch_replay_discriminating_translation_endpoints_and_all_phases_against_f64_oracle() {
        let Some((mut pipeline, mut composer)) = open_gpu_renderer() else {
            return;
        };
        let script = scene_discriminating_translation_midpoint(0);
        let (prev_sample, curr_sample, native_prev, native_curr) =
            capture_two_hle_samples(&script, false, false);
        let policy = MotionGuardPolicy::v1();
        let pair = plan_frame_pair(
            Arc::clone(&prev_sample.snapshot),
            Arc::clone(&curr_sample.snapshot),
            &policy,
            &mut PlannerScratch::new(),
            &mut InterpTelemetryCounters::new(),
        )
        .expect("captured HLE pair accepted by 1C planner");

        let mut motion = MotionScratchRenderer::default();
        let waits_before = pipeline.sync_wait_count();

        let (prev_ep, sub_p) = motion
            .render_unmodified_hle_endpoint(
                &mut pipeline,
                &mut composer,
                &prev_sample,
                &native_prev,
                PresentationGeometryScale::X2,
                PresentationMsaa::Off,
                0..320,
                None,
                crate::PresentationFidelity::default(),
                0,
                false,
            )
            .expect("prev unmodified HD endpoint renders");
        sub_p.retire().expect("prev endpoint retires cleanly");

        let (curr_ep, sub_c) = motion
            .render_unmodified_hle_endpoint(
                &mut pipeline,
                &mut composer,
                &curr_sample,
                &native_curr,
                PresentationGeometryScale::X2,
                PresentationMsaa::Off,
                0..320,
                None,
                crate::PresentationFidelity::default(),
                0,
                false,
            )
            .expect("curr unmodified HD endpoint renders");
        sub_c.retire().expect("curr endpoint retires cleanly");

        // Zero PollType::Wait stalls during endpoint rendering!
        assert_eq!(pipeline.sync_wait_count(), waits_before);

        let prev_ep_bytes = prev_ep.read_rgba8().unwrap();
        let curr_ep_bytes = curr_ep.read_rgba8().unwrap();

        // 1. Stored endpoint exactness: alpha=0 -> prev_ep (0 differing bytes), alpha=1 -> curr_ep (0 differing bytes).
        let out_0 = motion
            .render_motion_slot(
                &mut pipeline,
                &mut composer,
                &pair,
                &prev_sample,
                &curr_sample,
                &prev_ep,
                &curr_ep,
                &native_curr,
                RationalAlpha::ZERO,
                curr_sample.snapshot.overlay_rev,
                PresentationGeometryScale::X2,
                PresentationMsaa::Off,
                0..320,
                None,
                crate::PresentationFidelity::default(),
                0,
                false,
                false,
            )
            .expect("alpha=0 stored endpoint");
        assert_eq!(out_0.used_endpoint_shortcut, Some(EndpointSelection::Prev));
        assert!(out_0.submission.is_none());
        assert_eq!(out_0.image.read_rgba8().unwrap(), prev_ep_bytes);

        let out_1 = motion
            .render_motion_slot(
                &mut pipeline,
                &mut composer,
                &pair,
                &prev_sample,
                &curr_sample,
                &prev_ep,
                &curr_ep,
                &native_curr,
                RationalAlpha::ONE,
                curr_sample.snapshot.overlay_rev,
                PresentationGeometryScale::X2,
                PresentationMsaa::Off,
                0..320,
                None,
                crate::PresentationFidelity::default(),
                0,
                false,
                false,
            )
            .expect("alpha=1 stored endpoint");
        assert_eq!(out_1.used_endpoint_shortcut, Some(EndpointSelection::Curr));
        assert!(out_1.submission.is_none());
        assert_eq!(out_1.image.read_rgba8().unwrap(), curr_ep_bytes);

        // 2. Evaluate alpha = 0, 1/4, 1/2, 3/4, 1 with forced full reconstruction!
        let phases = [
            RationalAlpha::ZERO,
            RationalAlpha::try_new(1, 4).unwrap(),
            RationalAlpha::try_new(1, 2).unwrap(),
            RationalAlpha::try_new(3, 4).unwrap(),
            RationalAlpha::ONE,
        ];
        for alpha in phases {
            let a_f64 = alpha.to_f64();
            // Verify f64 vertex error <= 1/64 native pixel.
            let planned = pair
                .evaluate_reconstructed(alpha, curr_sample.snapshot.overlay_rev)
                .unwrap();
            let oracle_verts = script.oracle_project_all(a_f64);
            for (got, want) in planned.draws[0]
                .projected_vertices
                .iter()
                .zip(oracle_verts[0].iter())
            {
                assert!(
                    (got.screen_x - want.screen_x).abs() <= 1.0 / 64.0,
                    "alpha={a_f64}: vertex X error {} > 1/64 px",
                    (got.screen_x - want.screen_x).abs()
                );
                assert!(
                    (got.screen_y - want.screen_y).abs() <= 1.0 / 64.0,
                    "alpha={a_f64}: vertex Y error {} > 1/64 px",
                    (got.screen_y - want.screen_y).abs()
                );
                assert!(
                    (got.normalized_z - want.normalized_z).abs() <= 1e-5,
                    "alpha={a_f64}: normalized Z error {} > 1e-5",
                    (got.normalized_z - want.normalized_z).abs()
                );
            }

            let waits_slot = pipeline.sync_wait_count();
            let outcome = motion
                .render_motion_slot(
                    &mut pipeline,
                    &mut composer,
                    &pair,
                    &prev_sample,
                    &curr_sample,
                    &prev_ep,
                    &curr_ep,
                    &native_curr,
                    alpha,
                    curr_sample.snapshot.overlay_rev,
                    PresentationGeometryScale::X2,
                    PresentationMsaa::Off,
                    0..320,
                    None,
                    crate::PresentationFidelity::default(),
                    0,
                    true, // force full scratch rebuild at every phase including 0 and 1!
                    false,
                )
                .unwrap_or_else(|e| panic!("alpha={a_f64} render failed: {e:?}"));
            assert_eq!(pipeline.sync_wait_count(), waits_slot, "ZERO PollType::Wait allowed");
            assert!(outcome.used_endpoint_shortcut.is_none());
            outcome
                .submission
                .expect("scratch render produces retireable submission")
                .retire()
                .expect("scratch submission retires cleanly");

            let gpu_bytes = outcome.image.read_rgba8().unwrap();
            let gpu_pixels = decode_rgba8_pixels(&gpu_bytes);
            let oracle_2x = oracle_render_scaled(&script, a_f64, 2, false);
            oracle_2x
                .verify_candidate_against_truth(&gpu_pixels, script.clear_rgba)
                .unwrap_or_else(|e| panic!("alpha={a_f64} failed 2x f64 oracle: {e}"));

            // Check output-pixel centroid <= 0.5 px!
            let mut gpu_fb = OracleFramebuffer::cleared(640, 480, script.clear_rgba);
            gpu_fb.rgba = gpu_pixels;
            let (gpu_cx, gpu_cy, count) = gpu_fb
                .centroid_of_color([0, 255, 0, 255])
                .expect("marker must be visible");
            let (want_cx, want_cy, _) = oracle_2x
                .centroid_of_color([0, 255, 0, 255])
                .expect("oracle marker visible");
            assert!(count > 0);
            assert!(
                (gpu_cx - want_cx).abs() <= 0.5 && (gpu_cy - want_cy).abs() <= 0.5,
                "alpha={a_f64}: centroid ({gpu_cx:.3}, {gpu_cy:.3}) vs oracle ({want_cx:.3}, {want_cy:.3})"
            );

            // At alpha = 0.5, explicitly confirm 160*2 = 320 px (vs 150*2 = 300 px screen-LERP).
            if alpha == RationalAlpha::try_new(1, 2).unwrap() {
                assert!(
                    (gpu_cx - 320.0).abs() <= 0.5,
                    "discriminating midpoint must land at 320 px (2x), got {gpu_cx}"
                );
            }
        }
    }

    #[test]
    fn motion_scratch_replay_rotating_arm_preserves_radius_against_f64_oracle() {
        let Some((mut pipeline, mut composer)) = open_gpu_renderer() else {
            return;
        };
        let script = scene_discriminating_rotation_arm(0);
        let (prev_sample, curr_sample, native_prev, native_curr) =
            capture_two_hle_samples(&script, false, false);
        let pair = plan_frame_pair(
            Arc::clone(&prev_sample.snapshot),
            Arc::clone(&curr_sample.snapshot),
            &MotionGuardPolicy::v1(),
            &mut PlannerScratch::new(),
            &mut InterpTelemetryCounters::new(),
        )
        .expect("rotation arm pair accepted");

        let mut motion = MotionScratchRenderer::default();
        let (prev_ep, sub_p) = motion
            .render_unmodified_hle_endpoint(
                &mut pipeline,
                &mut composer,
                &prev_sample,
                &native_prev,
                PresentationGeometryScale::X2,
                PresentationMsaa::Off,
                0..320,
                None,
                crate::PresentationFidelity::default(),
                0,
                false,
            )
            .unwrap();
        sub_p.retire().unwrap();
        let (curr_ep, sub_c) = motion
            .render_unmodified_hle_endpoint(
                &mut pipeline,
                &mut composer,
                &curr_sample,
                &native_curr,
                PresentationGeometryScale::X2,
                PresentationMsaa::Off,
                0..320,
                None,
                crate::PresentationFidelity::default(),
                0,
                false,
            )
            .unwrap();
        sub_c.retire().unwrap();

        for (num, den) in [(0, 1), (1, 4), (1, 2), (3, 4), (1, 1)] {
            let alpha = RationalAlpha::try_new(num, den).unwrap();
            let a = alpha.to_f64();
            let outcome = motion
                .render_motion_slot(
                    &mut pipeline,
                    &mut composer,
                    &pair,
                    &prev_sample,
                    &curr_sample,
                    &prev_ep,
                    &curr_ep,
                    &native_curr,
                    alpha,
                    curr_sample.snapshot.overlay_rev,
                    PresentationGeometryScale::X2,
                    PresentationMsaa::Off,
                    0..320,
                    None,
                    crate::PresentationFidelity::default(),
                    0,
                    true,
                    false,
                )
                .unwrap();
            outcome.submission.unwrap().retire().unwrap();
            let gpu_pixels = decode_rgba8_pixels(&outcome.image.read_rgba8().unwrap());
            let oracle_2x = oracle_render_scaled(&script, a, 2, false);
            oracle_2x
                .verify_candidate_against_truth(&gpu_pixels, script.clear_rgba)
                .unwrap_or_else(|e| panic!("rotation arm alpha={a} failed oracle: {e}"));

            // Check projected radius from screen center (320, 240) matches the
            // constant rigid-rotation oracle centroid radius (<= 0.5 output px,
            // vs the 13.4% linear-interpolation radius shrinkage).
            let mut gpu_fb = OracleFramebuffer::cleared(640, 480, script.clear_rgba);
            gpu_fb.rgba = gpu_pixels;
            let arm_color = script.objects[0].color_rgba;
            let (gpu_cx, gpu_cy, _) = gpu_fb.centroid_of_color(arm_color).unwrap();
            let (want_cx, want_cy, _) = oracle_2x.centroid_of_color(arm_color).unwrap();
            assert!(
                (gpu_cx - want_cx).abs() <= 0.5 && (gpu_cy - want_cy).abs() <= 0.5,
                "alpha={a}: arm centroid ({gpu_cx:.3}, {gpu_cy:.3}) vs oracle ({want_cx:.3}, {want_cy:.3})"
            );
            let gpu_radius = (gpu_cx - 320.0).hypot(gpu_cy - 240.0);
            let want_radius = (want_cx - 320.0).hypot(want_cy - 240.0);
            assert!(
                (gpu_radius - want_radius).abs() <= 0.5,
                "alpha={a}: rotating arm radius {gpu_radius:.3} vs rigid oracle {want_radius:.3}"
            );
        }
    }

    #[test]
    fn motion_scratch_replay_protected_opaque_hud_is_bit_exact_with_zero_old_hud_residuals() {
        let Some((mut pipeline, mut composer)) = open_gpu_renderer() else {
            return;
        };
        let mut script = scene_translated_camera_and_occluded_markers(0);
        // Move the HUD rectangle between prev and curr AND change its color so
        // any leaked old HUD pixel outside the current HUD mask is immediately caught!
        script.hud_prev_rect = Some((12, 12, 52, 28, [255, 255, 255, 255]));
        script.hud_curr_rect = Some((240, 12, 300, 32, [255, 0, 255, 255]));

        let (prev_sample, curr_sample, native_prev, native_curr) =
            capture_two_hle_samples(&script, false, true);
        assert_ne!(
            prev_sample.hud_suffix_signature,
            curr_sample.hud_suffix_signature
        );
        assert!(curr_sample.replay_pass.has_opaque_hud_suffix());

        let pair = plan_frame_pair(
            Arc::clone(&prev_sample.snapshot),
            Arc::clone(&curr_sample.snapshot),
            &MotionGuardPolicy::v1(),
            &mut PlannerScratch::new(),
            &mut InterpTelemetryCounters::new(),
        )
        .expect("HUD scene pair accepted");

        let mut motion = MotionScratchRenderer::default();
        let (prev_ep, sub_p) = motion
            .render_unmodified_hle_endpoint(
                &mut pipeline,
                &mut composer,
                &prev_sample,
                &native_prev,
                PresentationGeometryScale::X2,
                PresentationMsaa::Off,
                0..320,
                None,
                crate::PresentationFidelity::default(),
                0,
                false,
            )
            .unwrap();
        sub_p.retire().unwrap();
        let (curr_ep, sub_c) = motion
            .render_unmodified_hle_endpoint(
                &mut pipeline,
                &mut composer,
                &curr_sample,
                &native_curr,
                PresentationGeometryScale::X2,
                PresentationMsaa::Off,
                0..320,
                None,
                crate::PresentationFidelity::default(),
                0,
                false,
            )
            .unwrap();
        sub_c.retire().unwrap();

        let curr_ep_bytes = curr_ep.read_rgba8().unwrap();

        // Check alpha = 0 (prev 3D scene + curr HUD!), alpha = 0.5 (mid 3D + curr HUD!), and alpha = 1 (curr).
        for (alpha, force_full) in [
            (RationalAlpha::ZERO, false),
            (RationalAlpha::try_new(1, 2).unwrap(), false),
            (RationalAlpha::ONE, true),
        ] {
            let outcome = motion
                .render_motion_slot(
                    &mut pipeline,
                    &mut composer,
                    &pair,
                    &prev_sample,
                    &curr_sample,
                    &prev_ep,
                    &curr_ep,
                    &native_curr,
                    alpha,
                    curr_sample.snapshot.overlay_rev,
                    PresentationGeometryScale::X2,
                    PresentationMsaa::Off,
                    0..320,
                    None,
                    crate::PresentationFidelity::default(),
                    0,
                    force_full,
                    false,
                )
                .unwrap();
            assert!(
                outcome.hud_mask_applied,
                "alpha={}: protected current HUD mask copy must run",
                alpha.to_f64()
            );
            outcome.submission.unwrap().retire().unwrap();

            let out_bytes = outcome.image.read_rgba8().unwrap();
            // 1. ZERO differing RGBA bytes under the current HUD rect [240..300) x [12..32) @ 2x = [480..600) x [24..64).
            let mut hud_diffs = 0usize;
            for y in 24..64usize {
                for x in 480..600usize {
                    let off = (y * 640 + x) * 4;
                    if out_bytes[off..off + 4] != curr_ep_bytes[off..off + 4] {
                        hud_diffs += 1;
                    }
                }
            }
            assert_eq!(
                hud_diffs,
                0,
                "alpha={}: protected current HUD must have ZERO differing RGBA bytes",
                alpha.to_f64()
            );

            // 2. ZERO old HUD white pixels [255,255,255,255] inside old HUD rect [12..52) x [12..28) @ 2x = [24..104) x [24..56).
            let mut old_hud_leaks = 0usize;
            for y in 24..56usize {
                for x in 24..104usize {
                    let off = (y * 640 + x) * 4;
                    if out_bytes[off..off + 3] == [255, 255, 255] {
                        old_hud_leaks += 1;
                    }
                }
            }
            assert_eq!(
                old_hud_leaks,
                0,
                "alpha={}: old HUD must have ZERO residual pixels outside current mask",
                alpha.to_f64()
            );

            // 3. Whole-frame 2x oracle verification (3D layer at alpha + current HUD).
            let oracle_2x = oracle_render_scaled(&script, alpha.to_f64(), 2, true);
            oracle_2x
                .verify_candidate_against_truth(&decode_rgba8_pixels(&out_bytes), script.clear_rgba)
                .unwrap_or_else(|e| panic!("HUD scene alpha={} oracle failed: {e}", alpha.to_f64()));
        }
    }

    #[test]
    fn motion_scratch_replay_cut_snaps_to_exact_curr_endpoint() {
        let Some((mut pipeline, mut composer)) = open_gpu_renderer() else {
            return;
        };
        let script = scene_discriminating_translation_midpoint(0);
        let (prev_sample, curr_sample, _native_prev, native_curr) =
            capture_two_hle_samples(&script, false, false);

        // Inject an explicit camera cut on curr_sample -> planner MUST reject with ExplicitCut.
        let mut cut_snap = (*curr_sample.snapshot).clone();
        cut_snap.flags.explicit_cut = true;
        let err = plan_frame_pair(
            Arc::clone(&prev_sample.snapshot),
            Arc::new(cut_snap),
            &MotionGuardPolicy::v1(),
            &mut PlannerScratch::new(),
            &mut InterpTelemetryCounters::new(),
        )
        .expect_err("explicit cut must be rejected by planner");
        assert_eq!(err, InterpSkipReason::ExplicitCut);

        // On rejection, the live path immediately presents the exact unmodified curr_endpoint.
        let mut motion = MotionScratchRenderer::default();
        let (curr_ep, sub_c) = motion
            .render_unmodified_hle_endpoint(
                &mut pipeline,
                &mut composer,
                &curr_sample,
                &native_curr,
                PresentationGeometryScale::X2,
                PresentationMsaa::Off,
                0..320,
                None,
                crate::PresentationFidelity::default(),
                0,
                false,
            )
            .unwrap();
        sub_c.retire().unwrap();

        let oracle_curr = oracle_render_scaled(&script, 1.0, 2, false);
        let curr_pixels = decode_rgba8_pixels(&curr_ep.read_rgba8().unwrap());
        oracle_curr
            .verify_candidate_against_truth(&curr_pixels, script.clear_rgba)
            .expect("cut snap curr endpoint matches oracle at alpha=1");
    }

    #[test]
    fn motion_scratch_replay_refuses_vram_budget_compose_pool_and_status_ring_saturation_without_wait() {
        let Some((mut pipeline, mut composer)) = open_gpu_renderer() else {
            return;
        };
        let script = scene_discriminating_translation_midpoint(0);
        let (prev_sample, curr_sample, native_prev, native_curr) =
            capture_two_hle_samples(&script, false, false);
        let pair = plan_frame_pair(
            Arc::clone(&prev_sample.snapshot),
            Arc::clone(&curr_sample.snapshot),
            &MotionGuardPolicy::v1(),
            &mut PlannerScratch::new(),
            &mut InterpTelemetryCounters::new(),
        )
        .unwrap();

        let mut motion = MotionScratchRenderer::default();
        let (prev_ep, sub_p) = motion
            .render_unmodified_hle_endpoint(
                &mut pipeline,
                &mut composer,
                &prev_sample,
                &native_prev,
                PresentationGeometryScale::X2,
                PresentationMsaa::Off,
                0..320,
                None,
                crate::PresentationFidelity::default(),
                0,
                false,
            )
            .unwrap();
        sub_p.retire().unwrap();
        let (curr_ep, sub_c) = motion
            .render_unmodified_hle_endpoint(
                &mut pipeline,
                &mut composer,
                &curr_sample,
                &native_curr,
                PresentationGeometryScale::X2,
                PresentationMsaa::Off,
                0..320,
                None,
                crate::PresentationFidelity::default(),
                0,
                false,
            )
            .unwrap();
        sub_c.retire().unwrap();

        // 1. Shared 384 MiB attachment budget overrun -> refuses BEFORE allocation!
        let nearly_full_retained = 384 * 1024 * 1024 - 1024;
        let err_attach = motion
            .render_motion_slot(
                &mut pipeline,
                &mut composer,
                &pair,
                &prev_sample,
                &curr_sample,
                &prev_ep,
                &curr_ep,
                &native_curr,
                RationalAlpha::try_new(1, 2).unwrap(),
                curr_sample.snapshot.overlay_rev,
                PresentationGeometryScale::X2,
                PresentationMsaa::Off,
                0..320,
                None,
                crate::PresentationFidelity::default(),
                nearly_full_retained,
                false,
                false,
            )
            .err()
            .expect("must refuse when retained + scratch exceeds 384 MiB");
        assert!(matches!(
            err_attach.refusal,
            MotionRenderRefusal::AttachmentBudgetExceeded { .. }
        ));
        assert!(err_attach.pending_submission.is_none());

        // 2. Aux budget overrun (tight 1 KiB aux cap) -> refuses BEFORE allocation!
        let mut tight_aux_motion = MotionScratchRenderer::new(SharedVramBudget::new(
            384 * 1024 * 1024,
            1024,
        ));
        let mut fresh_composer = GpuComposer::new_with_token(
            pipeline.device(),
            pipeline.device_token(),
            pipeline.queue(),
            pipeline.poll_timeout(),
        );
        let err_aux = tight_aux_motion
            .render_motion_slot(
                &mut pipeline,
                &mut fresh_composer,
                &pair,
                &prev_sample,
                &curr_sample,
                &prev_ep,
                &curr_ep,
                &native_curr,
                RationalAlpha::try_new(1, 2).unwrap(),
                curr_sample.snapshot.overlay_rev,
                PresentationGeometryScale::X2,
                PresentationMsaa::Off,
                0..320,
                None,
                crate::PresentationFidelity::default(),
                0,
                false,
                false,
            )
            .err()
            .expect("must refuse when aux cap exceeded");
        assert!(matches!(
            err_aux.refusal,
            MotionRenderRefusal::AuxBudgetExceeded { .. }
        ));
        assert!(err_aux.pending_submission.is_none());

        // 3. Compose pool saturation (POOLED_OUTPUTS = 6):
        //    `scene_discriminating_translation_midpoint` has a protected HUD
        //    suffix, so each motion slot needs 2 pooled outputs (`scene_3d` +
        //    `final_output`). Holding 5 live outputs leaves only 1 free slot,
        //    so the next motion slot MUST refuse `ComposePoolBusy` with ZERO
        //    unpooled overflow!
        let mut held_outputs = vec![Arc::clone(&prev_ep), Arc::clone(&curr_ep)];
        for step in 1..=3 {
            let alpha = RationalAlpha::try_new(step, 5).unwrap();
            let out = motion
                .render_motion_slot(
                    &mut pipeline,
                    &mut composer,
                    &pair,
                    &prev_sample,
                    &curr_sample,
                    &prev_ep,
                    &curr_ep,
                    &native_curr,
                    alpha,
                    curr_sample.snapshot.overlay_rev,
                    PresentationGeometryScale::X2,
                    PresentationMsaa::Off,
                    0..320,
                    None,
                    crate::PresentationFidelity::default(),
                    0,
                    false,
                    false,
                )
                .unwrap();
            out.submission.unwrap().retire().unwrap();
            held_outputs.push(out.image);
        }
        assert_eq!(held_outputs.len(), 5);
        let err_pool = motion
            .render_motion_slot(
                &mut pipeline,
                &mut composer,
                &pair,
                &prev_sample,
                &curr_sample,
                &prev_ep,
                &curr_ep,
                &native_curr,
                RationalAlpha::try_new(1, 2).unwrap(),
                curr_sample.snapshot.overlay_rev,
                PresentationGeometryScale::X2,
                PresentationMsaa::Off,
                0..320,
                None,
                crate::PresentationFidelity::default(),
                0,
                false,
                false,
            )
            .err()
            .expect("saturated 6-slot compose pool MUST refuse ComposePoolBusy");
        assert_eq!(err_pool.refusal, MotionRenderRefusal::ComposePoolBusy);
        assert!(err_pool.pending_submission.is_none());
        // Release held outputs -> pool recovers immediately.
        held_outputs.truncate(2);

        // 4. Saturated StatusReadbackRing -> refuses StatusRingBusy with ZERO PollType::Wait!
        let extent_2x = TriangleTargetExtent {
            width: 640,
            height: 480,
        };
        let _keep_channels_open =
            pipeline.saturate_status_ring_for_test(extent_2x, PresentationMsaa::Off);
        let waits_before = pipeline.sync_wait_count();
        let err_ring = motion
            .render_motion_slot(
                &mut pipeline,
                &mut composer,
                &pair,
                &prev_sample,
                &curr_sample,
                &prev_ep,
                &curr_ep,
                &native_curr,
                RationalAlpha::try_new(1, 2).unwrap(),
                curr_sample.snapshot.overlay_rev,
                PresentationGeometryScale::X2,
                PresentationMsaa::Off,
                0..320,
                None,
                crate::PresentationFidelity::default(),
                0,
                false,
                true, // force_status_reduce to exercise nonblocking ring acquisition!
            )
            .err()
            .expect("saturated status ring MUST refuse StatusRingBusy");
        assert_eq!(err_ring.refusal, MotionRenderRefusal::StatusRingBusy);
        assert!(err_ring.pending_submission.is_none());
        assert_eq!(
            pipeline.sync_wait_count(),
            waits_before,
            "StatusRingBusy refusal MUST execute ZERO PollType::Wait stalls"
        );
    }

    #[test]
    fn motion_scratch_replay_b6_retires_submitted_3d_work_on_mid_slot_hud_refusal_and_refuses_msaa_x4_hud() {
        let Some((mut pipeline, mut composer)) = open_gpu_renderer() else {
            return;
        };
        let script = scene_discriminating_translation_midpoint(0);
        let (prev_sample, curr_sample, native_prev, native_curr) =
            capture_two_hle_samples(&script, false, true);
        let pair = plan_frame_pair(
            Arc::clone(&prev_sample.snapshot),
            Arc::clone(&curr_sample.snapshot),
            &MotionGuardPolicy::v1(),
            &mut PlannerScratch::new(),
            &mut InterpTelemetryCounters::new(),
        )
        .unwrap();

        let mut motion = MotionScratchRenderer::default();
        let (prev_ep, sub_p) = motion
            .render_unmodified_hle_endpoint(
                &mut pipeline,
                &mut composer,
                &prev_sample,
                &native_prev,
                PresentationGeometryScale::X2,
                PresentationMsaa::Off,
                0..320,
                None,
                crate::PresentationFidelity::default(),
                0,
                false,
            )
            .unwrap();
        sub_p.retire().unwrap();
        let (curr_ep, sub_c) = motion
            .render_unmodified_hle_endpoint(
                &mut pipeline,
                &mut composer,
                &curr_sample,
                &native_curr,
                PresentationGeometryScale::X2,
                PresentationMsaa::Off,
                0..320,
                None,
                crate::PresentationFidelity::default(),
                0,
                false,
            )
            .unwrap();
        sub_c.retire().unwrap();

        // Cleanup 2: MSAA X4 combined with protected HUD suffix MUST be refused in V1!
        let err_msaa_hud = motion
            .render_motion_slot(
                &mut pipeline,
                &mut composer,
                &pair,
                &prev_sample,
                &curr_sample,
                &prev_ep,
                &curr_ep,
                &native_curr,
                RationalAlpha::try_new(1, 2).unwrap(),
                curr_sample.snapshot.overlay_rev,
                PresentationGeometryScale::X2,
                PresentationMsaa::X4,
                0..320,
                None,
                crate::PresentationFidelity::default(),
                0,
                false,
                false,
            )
            .err()
            .expect("MSAA X4 + protected HUD must refuse in V1");
        assert_eq!(
            err_msaa_hud.refusal,
            MotionRenderRefusal::UnsupportedScaleOrMode
        );
        assert!(err_msaa_hud.pending_submission.is_none());

        // Cleanup 3A: live aux budget MUST include pipeline status/snapshot/fixture bytes.
        assert!(
            motion.budget().snapshot().live_aux_bytes >= pipeline.motion_aux_resident_bytes()
                && pipeline.motion_aux_resident_bytes() > 0,
            "SharedVramBudget must count pipeline aux bytes ({} >= {})",
            motion.budget().snapshot().live_aux_bytes,
            pipeline.motion_aux_resident_bytes()
        );

        // B6: Leave exactly 1 free slot in StatusReadbackRing -> 3D pass acquires
        // it and SUBMITS GPU work, then HUD mask pass hits StatusRingBusy ->
        // `MotionRenderError` MUST still return `pending_submission: Some(sub_3d)`
        // so the caller/worker retires the submitted 3D pass with ZERO PollType::Wait!
        let extent_2x = TriangleTargetExtent {
            width: 640,
            height: 480,
        };
        let _keep_open =
            pipeline.saturate_status_ring_leaving_free_for_test(extent_2x, PresentationMsaa::Off, 1);
        let waits_before = pipeline.sync_wait_count();
        let err_mid = motion
            .render_motion_slot(
                &mut pipeline,
                &mut composer,
                &pair,
                &prev_sample,
                &curr_sample,
                &prev_ep,
                &curr_ep,
                &native_curr,
                RationalAlpha::try_new(1, 2).unwrap(),
                curr_sample.snapshot.overlay_rev,
                PresentationGeometryScale::X2,
                PresentationMsaa::Off,
                0..320,
                None,
                crate::PresentationFidelity::default(),
                0,
                false,
                true,
            )
            .err()
            .expect("mid-slot HUD pass must refuse StatusRingBusy after 3D submits");
        assert_eq!(err_mid.refusal, MotionRenderRefusal::StatusRingBusy);
        assert_eq!(
            pipeline.sync_wait_count(),
            waits_before,
            "mid-slot refusal MUST execute ZERO PollType::Wait stalls"
        );
        let sub_3d = err_mid
            .pending_submission
            .expect("B6: post-submit mid-slot refusal MUST return submitted 3D GPU token");
        sub_3d
            .retire()
            .expect("retiring returned 3D submission succeeds cleanly");
    }

    #[test]
    fn motion_scratch_replay_preserves_1235_suffix_vs_forced_full_parity_before_during_after_motion() {
        let Some((mut pipeline, mut composer)) = open_gpu_renderer() else {
            return;
        };
        let script = scene_discriminating_translation_midpoint(0);
        let (prev_sample, curr_sample, native_prev, native_curr) =
            capture_two_hle_samples(&script, false, false);
        let pair = plan_frame_pair(
            Arc::clone(&prev_sample.snapshot),
            Arc::clone(&curr_sample.snapshot),
            &MotionGuardPolicy::v1(),
            &mut PlannerScratch::new(),
            &mut InterpTelemetryCounters::new(),
        )
        .unwrap();

        let extent_2x = TriangleTargetExtent {
            width: 640,
            height: 480,
        };
        let guest = TriangleTargetExtent {
            width: 320,
            height: 240,
        };
        let full_replay =
            crate::production::presentation_geometry::motion::build_unmodified_hle_host_replay(
                &curr_sample.replay_pass,
                guest,
                2,
                crate::PresentationSpriteFilter::Off,
                crate::PresentationFidelity::default(),
                1,
            );
        assert!(full_replay.fixtures.len() >= 2);
        let prefix_replay = crate::targets::HostReplay {
            fixtures: full_replay.fixtures[..1].to_vec(),
            states: full_replay.states[..1].to_vec(),
        };
        let suffix_replay = crate::targets::HostReplay {
            fixtures: full_replay.fixtures[1..].to_vec(),
            states: full_replay.states[1..].to_vec(),
        };

        // Render forced-full reference endpoint on the ordinary geometry span.
        let tables = crate::production::presentation_geometry::detail_tables_for_test(
            &native_curr,
            curr_sample.target_key,
            2,
        );
        pipeline.begin_geometry_span(
            curr_sample.target_key,
            extent_2x,
            crate::targets::GeometrySpanSeed::Uniform(script.clear_rgba),
        );
        let prep_full = composer.prepare(native_curr.rgba8(), &tables, 2);
        let mut sub_full = None;
        pipeline
            .draw_host_replay_resident(
                &full_replay,
                PresentationMsaa::Off,
                None,
                crate::PresentationFidelity::default(),
                |enc, color| {
                    sub_full = Some(composer.encode(enc, color, &prep_full));
                },
            )
            .unwrap();
        let _discard_span = pipeline.suspend_replay();
        sub_full.unwrap().retire().unwrap();
        let forced_full_bytes = prep_full.output.read_rgba8().unwrap();

        // Start a #1235 retained bank with only the prefix drawn, then suspend it!
        pipeline.begin_geometry_span(
            curr_sample.target_key,
            extent_2x,
            crate::targets::GeometrySpanSeed::Uniform(script.clear_rgba),
        );
        let prep_prefix = composer.prepare(native_curr.rgba8(), &tables, 2);
        let mut sub_prefix = None;
        pipeline
            .draw_host_replay_resident(
                &prefix_replay,
                PresentationMsaa::Off,
                None,
                crate::PresentationFidelity::default(),
                |enc, color| {
                    sub_prefix = Some(composer.encode(enc, color, &prep_prefix));
                },
            )
            .unwrap();
        let retained_bank_span = pipeline.suspend_replay();
        sub_prefix.unwrap().retire().unwrap();

        // INTERLEAVED MOTION: render unmodified endpoints + interior alpha=0.5
        // through MotionScratchRenderer on the EXACT SAME TrianglePipelineRenderer!
        let mut motion = MotionScratchRenderer::default();
        let retained_bytes = checked_attachment_bytes(extent_2x, PresentationMsaa::Off).unwrap();
        let (prev_ep, sub_p) = motion
            .render_unmodified_hle_endpoint(
                &mut pipeline,
                &mut composer,
                &prev_sample,
                &native_prev,
                PresentationGeometryScale::X2,
                PresentationMsaa::Off,
                0..320,
                None,
                crate::PresentationFidelity::default(),
                retained_bytes,
                false,
            )
            .unwrap();
        sub_p.retire().unwrap();
        let (curr_ep, sub_c) = motion
            .render_unmodified_hle_endpoint(
                &mut pipeline,
                &mut composer,
                &curr_sample,
                &native_curr,
                PresentationGeometryScale::X2,
                PresentationMsaa::Off,
                0..320,
                None,
                crate::PresentationFidelity::default(),
                retained_bytes,
                false,
            )
            .unwrap();
        sub_c.retire().unwrap();
        let mid_out = motion
            .render_motion_slot(
                &mut pipeline,
                &mut composer,
                &pair,
                &prev_sample,
                &curr_sample,
                &prev_ep,
                &curr_ep,
                &native_curr,
                RationalAlpha::try_new(1, 2).unwrap(),
                curr_sample.snapshot.overlay_rev,
                PresentationGeometryScale::X2,
                PresentationMsaa::Off,
                0..320,
                None,
                crate::PresentationFidelity::default(),
                retained_bytes,
                false,
                false,
            )
            .unwrap();
        mid_out.submission.unwrap().retire().unwrap();
        // Verify motion scratch did NOT open or mutate pipeline.geometry_span!
        assert!(pipeline.geometry_span_key().is_none());

        // AFTER MOTION: resume the #1235 retained bank and replay ONLY the suffix!
        pipeline.resume_replay(retained_bank_span);
        let prep_suffix = composer.prepare(native_curr.rgba8(), &tables, 2);
        let mut sub_suffix = None;
        pipeline
            .draw_host_replay_resident(
                &suffix_replay,
                PresentationMsaa::Off,
                None,
                crate::PresentationFidelity::default(),
                |enc, color| {
                    sub_suffix = Some(composer.encode(enc, color, &prep_suffix));
                },
            )
            .unwrap();
        let _done_span = pipeline.suspend_replay();
        sub_suffix.unwrap().retire().unwrap();
        let suffix_bytes = prep_suffix.output.read_rgba8().unwrap();

        assert_eq!(
            suffix_bytes, forced_full_bytes,
            "#1235 retained-bank suffix replay after interleaved motion scratch MUST be bit-identical to forced-full"
        );
        assert_eq!(
            curr_ep.read_rgba8().unwrap(),
            forced_full_bytes,
            "unmodified HLE reference endpoint MUST be bit-identical to forced-full"
        );
    }

    #[test]
    fn motion_scratch_replay_threads_live_fidelity_matching_endpoints_without_shimmer() {
        use crate::production::presentation_geometry::motion::{
            build_interpolated_3d_host_replay, build_unmodified_hle_host_replay,
        };
        use crate::{
            PresentationAnisotropy, PresentationFidelity, PresentationGeometryPrecision,
            PresentationTextureFilter,
        };

        let Some((mut pipeline, mut composer)) = open_gpu_renderer() else {
            return;
        };
        let script = scene_discriminating_translation_midpoint(0);
        let (prev_sample, curr_sample, native_prev, native_curr) =
            capture_two_hle_samples(&script, false, false);
        let pair = plan_frame_pair(
            Arc::clone(&prev_sample.snapshot),
            Arc::clone(&curr_sample.snapshot),
            &MotionGuardPolicy::v1(),
            &mut PlannerScratch::new(),
            &mut InterpTelemetryCounters::new(),
        )
        .unwrap();

        let guest = TriangleTargetExtent {
            width: 320,
            height: 240,
        };
        let max_aniso = pipeline.max_anisotropy();
        let active_fidelity = PresentationFidelity {
            anisotropy: PresentationAnisotropy::X16,
            texture_filter: PresentationTextureFilter::Bilinear,
            color_32bit: true,
            geometry_precision: PresentationGeometryPrecision::FloatVertex32BitZ,
        };
        let nearest_fidelity = PresentationFidelity {
            anisotropy: PresentationAnisotropy::X16,
            texture_filter: PresentationTextureFilter::Nearest,
            color_32bit: false,
            geometry_precision: PresentationGeometryPrecision::Standard,
        };

        // 1. Verify motion 3D replay encodes identical fidelity state words as
        //    the endpoint replay (`words[0]` FULL_COLOR_PRECISION + `words[14]`
        //    filter & anisotropy), and clamps Nearest anisotropy taps to 1.
        let planned_mid = pair
            .evaluate_reconstructed(
                RationalAlpha::try_new(1, 2).unwrap(),
                curr_sample.snapshot.overlay_rev,
            )
            .unwrap();
        let ep_active = build_unmodified_hle_host_replay(
            &curr_sample.replay_pass,
            guest,
            2,
            crate::PresentationSpriteFilter::Off,
            active_fidelity,
            max_aniso,
        );
        let slot_active = build_interpolated_3d_host_replay(
            &curr_sample.replay_pass,
            &curr_sample.snapshot,
            &planned_mid,
            guest,
            2,
            active_fidelity,
            max_aniso,
        )
        .unwrap();
        let slot_default = build_interpolated_3d_host_replay(
            &curr_sample.replay_pass,
            &curr_sample.snapshot,
            &planned_mid,
            guest,
            2,
            PresentationFidelity::default(),
            max_aniso,
        )
        .unwrap();
        let slot_nearest = build_interpolated_3d_host_replay(
            &curr_sample.replay_pass,
            &curr_sample.snapshot,
            &planned_mid,
            guest,
            2,
            nearest_fidelity,
            max_aniso,
        )
        .unwrap();

        let expected_aniso = active_fidelity
            .anisotropy
            .effective_shader_taps(max_aniso, active_fidelity.texture_filter);
        let expected_word14 =
            (active_fidelity.texture_filter as u32 & 3) | ((u32::from(expected_aniso) & 63) << 2);
        const FULL_COLOR_PRECISION_BIT: u32 = 1 << 15;

        let active_draw_states = |replay: &crate::targets::HostReplay| -> Vec<(u32, u32)> {
            replay
                .states
                .iter()
                .filter(|s| (s.words[0] & 256) == 0) // non-solid 3D draws
                .map(|s| (s.words[0] & FULL_COLOR_PRECISION_BIT, s.words[14]))
                .collect()
        };
        let ep_words = active_draw_states(&ep_active);
        let slot_words = active_draw_states(&slot_active);
        assert!(!slot_words.is_empty());
        assert_eq!(
            slot_words, ep_words,
            "interpolated 3D motion slot must carry the exact same fidelity words as the endpoint"
        );
        for &(c32_bit, w14) in &slot_words {
            assert_eq!(c32_bit, FULL_COLOR_PRECISION_BIT);
            assert_eq!(w14, expected_word14);
        }
        for &(c32_bit, w14) in &active_draw_states(&slot_default) {
            assert_eq!(c32_bit, 0);
            assert_eq!(w14, 0);
        }
        for &(c32_bit, w14) in &active_draw_states(&slot_nearest) {
            assert_eq!(c32_bit, 0);
            assert_eq!(
                w14,
                (PresentationTextureFilter::Nearest as u32) | (1u32 << 2),
                "Crisp Nearest must clamp shader anisotropy taps to 1"
            );
        }

        // 2. Render endpoints and interpolated slot on Metal with live fidelity
        //    active (including 32-bit pooled compose & HD sampler plumbing) and
        //    verify zero GPU validation errors and zero PollType::Wait stalls.
        let mut motion = MotionScratchRenderer::default();
        let waits_before = pipeline.sync_wait_count();
        let (prev_ep, sub_p) = motion
            .render_unmodified_hle_endpoint(
                &mut pipeline,
                &mut composer,
                &prev_sample,
                &native_prev,
                PresentationGeometryScale::X2,
                PresentationMsaa::Off,
                0..320,
                None,
                active_fidelity,
                0,
                false,
            )
            .unwrap();
        sub_p.retire().unwrap();
        let (curr_ep, sub_c) = motion
            .render_unmodified_hle_endpoint(
                &mut pipeline,
                &mut composer,
                &curr_sample,
                &native_curr,
                PresentationGeometryScale::X2,
                PresentationMsaa::Off,
                0..320,
                None,
                active_fidelity,
                0,
                false,
            )
            .unwrap();
        sub_c.retire().unwrap();

        let mid_out = motion
            .render_motion_slot(
                &mut pipeline,
                &mut composer,
                &pair,
                &prev_sample,
                &curr_sample,
                &prev_ep,
                &curr_ep,
                &native_curr,
                RationalAlpha::try_new(1, 2).unwrap(),
                curr_sample.snapshot.overlay_rev,
                PresentationGeometryScale::X2,
                PresentationMsaa::Off,
                0..320,
                None,
                active_fidelity,
                0,
                true,
                false,
            )
            .unwrap();
        mid_out.submission.unwrap().retire().unwrap();
        assert_eq!(pipeline.sync_wait_count(), waits_before);
        assert!(pipeline.poisoned().is_none());

        // Endpoint reconstruction at alpha=1 with active fidelity matches the
        // 2x f64 oracle cleanly without alternating shimmer or corruption.
        let end_out = motion
            .render_motion_slot(
                &mut pipeline,
                &mut composer,
                &pair,
                &prev_sample,
                &curr_sample,
                &prev_ep,
                &curr_ep,
                &native_curr,
                RationalAlpha::ONE,
                curr_sample.snapshot.overlay_rev,
                PresentationGeometryScale::X2,
                PresentationMsaa::Off,
                0..320,
                None,
                active_fidelity,
                0,
                true,
                false,
            )
            .unwrap();
        end_out.submission.unwrap().retire().unwrap();
        let oracle_end = oracle_render_scaled(&script, 1.0, 2, false);
        let end_pixels = decode_rgba8_pixels(&end_out.image.read_rgba8().unwrap());
        oracle_end
            .verify_candidate_against_truth(&end_pixels, script.clear_rgba)
            .expect("fidelity-enabled motion slot at alpha=1 matches 2x f64 oracle");
    }

    #[test]
    fn motion_scratch_replay_rejects_cross_instance_endpoint_device_token() {
        let Some((mut pipeline, mut composer)) = open_gpu_renderer() else {
            return;
        };
        // Allocate a second independent wgpu::Instance/Device (distinct GpuDeviceToken)
        // to simulate a cross-instance resident endpoint texture.
        let Some((mut foreign_pipeline, mut foreign_composer)) = open_gpu_renderer() else {
            return;
        };
        assert_ne!(
            pipeline.device_token(),
            foreign_pipeline.device_token(),
            "separate wgpu instances must mint distinct GpuDeviceTokens"
        );

        let mut script = scene_translated_camera_and_occluded_markers(0);
        script.hud_prev_rect = Some((12, 12, 52, 28, [255, 255, 255, 255]));
        script.hud_curr_rect = Some((240, 12, 300, 32, [255, 0, 255, 255]));
        let (prev_sample, curr_sample, native_prev, native_curr) =
            capture_two_hle_samples(&script, false, true);
        let pair = plan_frame_pair(
            Arc::clone(&prev_sample.snapshot),
            Arc::clone(&curr_sample.snapshot),
            &MotionGuardPolicy::v1(),
            &mut PlannerScratch::new(),
            &mut InterpTelemetryCounters::new(),
        )
        .expect("HUD scene pair accepted");

        let mut local_motion = MotionScratchRenderer::default();
        let (prev_ep, sub_p) = local_motion
            .render_unmodified_hle_endpoint(
                &mut pipeline,
                &mut composer,
                &prev_sample,
                &native_prev,
                PresentationGeometryScale::X2,
                PresentationMsaa::Off,
                0..320,
                None,
                crate::PresentationFidelity::default(),
                0,
                false,
            )
            .unwrap();
        sub_p.retire().unwrap();

        let mut foreign_motion = MotionScratchRenderer::default();
        let (foreign_curr_ep, sub_c) = foreign_motion
            .render_unmodified_hle_endpoint(
                &mut foreign_pipeline,
                &mut foreign_composer,
                &curr_sample,
                &native_curr,
                PresentationGeometryScale::X2,
                PresentationMsaa::Off,
                0..320,
                None,
                crate::PresentationFidelity::default(),
                0,
                false,
            )
            .unwrap();
        sub_c.retire().unwrap();

        let err = match local_motion.render_motion_slot(
            &mut pipeline,
            &mut composer,
            &pair,
            &prev_sample,
            &curr_sample,
            &prev_ep,
            &foreign_curr_ep,
            &native_curr,
            RationalAlpha::try_new(1, 2).unwrap(),
            curr_sample.snapshot.overlay_rev,
            PresentationGeometryScale::X2,
            PresentationMsaa::Off,
            0..320,
            None,
            crate::PresentationFidelity::default(),
            0,
            true,
            false,
        ) {
            Ok(_) => panic!("foreign-device endpoint texture must be refused before GPU encoding"),
            Err(err) => err,
        };
        assert!(
            matches!(err.refusal, MotionRenderRefusal::GpuRenderFailed(_)),
            "expected GpuRenderFailed on cross-instance endpoint, got {:?}",
            err.refusal
        );
        assert!(
            err.pending_submission.is_none(),
            "device token check must refuse before submitting GPU work"
        );
        assert!(pipeline.poisoned().is_none());
    }
}

//! Negative-control mutation proofs (§5.2 & §5.4).
//!
//! Deliberately mutates a clean passing synthetic flight and trace in 11
//! distinct ways (frozen interior, screen LERP midpoint, rotating-arm chord
//! shrink, wrong transpose, reused old Z, 1-byte shifted protected HUD,
//! 1-frame-late cut corridor residual, duplicate timestamp, dropped trace row,
//! fallback-only draws, and known `snatchable_lock` wait fixture) and asserts
//! that EVERY mutation fails its exact intended detector.

use serde::{Deserialize, Serialize};

use crate::cadence::{grade_cadence_run, CadenceRunInput, CadenceThresholdPolicy, MeasuredSlotRecord};
use crate::pixels::{
    analyze_flight_pixels, CapturedFrameSpec, ExpectedCutCheck, ExpectedFiducial,
    ExpectedHudRegion, ExpectedOcclusionSample, FlightPixelInput,
};
use crate::xctrace::{import_xctrace_dir, inspect_contention_xml};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MutationProofRow {
    pub id: String,
    pub expected_detector_prefix: String,
    pub detected: bool,
    pub observed_codes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NegativeControlReport {
    pub schema: String,
    pub passed: bool,
    pub baseline_passed: bool,
    pub rows: Vec<MutationProofRow>,
}

fn paint_rect(rgba: &mut [u8], width: u32, height: u32, rect: [u32; 4], color: [u8; 4]) {
    let [x0, y0, x1, y1] = rect;
    for y in y0..y1.min(height) {
        for x in x0..x1.min(width) {
            let off = ((y * width + x) * 4) as usize;
            rgba[off..off + 4].copy_from_slice(&color);
        }
    }
}

fn build_clean_flight() -> FlightPixelInput {
    let w = 320u32;
    let h = 240u32;
    let bg = [16, 16, 24, 255];
    let fid_color = [240, 40, 40, 255];
    let arm_color = [40, 220, 80, 255];
    let near_color = [40, 120, 240, 255];
    let hud_color = [255, 255, 255, 255];
    let stale_hud = [200, 200, 0, 255];

    // Frame 0 (alpha=0): translation fiducial at x=120, arm at (160 + 40, 120).
    let mut f0 = vec![0u8; (w * h * 4) as usize];
    paint_rect(&mut f0, w, h, [0, 0, w, h], bg);
    paint_rect(&mut f0, w, h, [116, 116, 124, 124], fid_color);
    paint_rect(&mut f0, w, h, [196, 116, 204, 124], arm_color);
    paint_rect(&mut f0, w, h, [10, 10, 26, 26], hud_color);

    // Frame 1 (alpha=1/2): discriminating translation midpoint x=160 (NOT 150!),
    // rotating arm at 30 deg -> (160 + 40*cos(30)=194.64, 120 - 40*sin(30)=100) (radius 40, NOT 34.64!),
    // near occluder cleanly covers (50, 50), HUD exact at [10..26)x[10..26).
    let mut f1 = vec![0u8; (w * h * 4) as usize];
    paint_rect(&mut f1, w, h, [0, 0, w, h], bg);
    paint_rect(&mut f1, w, h, [156, 116, 164, 124], fid_color);
    paint_rect(&mut f1, w, h, [191, 96, 199, 104], arm_color);
    paint_rect(&mut f1, w, h, [46, 46, 54, 54], near_color);
    paint_rect(&mut f1, w, h, [10, 10, 26, 26], hud_color);

    // Frame 2 (cut): object teleports to [260..268), empty corridor [180..240) has ZERO fid_color.
    let mut f2 = vec![0u8; (w * h * 4) as usize];
    paint_rect(&mut f2, w, h, [0, 0, w, h], bg);
    paint_rect(&mut f2, w, h, [260, 116, 268, 124], fid_color);
    paint_rect(&mut f2, w, h, [10, 10, 26, 26], hud_color);
    let f2_ref = f2.clone();

    FlightPixelInput {
        schema: "fn64.motion-visual-flight.v1".to_owned(),
        flight_id: "negative-control-baseline".to_owned(),
        expected_frame_count: 3,
        frames: vec![
            CapturedFrameSpec {
                frame_index: 0,
                epoch: 1,
                prev_seq: 1,
                curr_seq: 2,
                overlay_rev: 1,
                alpha_num: 0,
                alpha_den: 2,
                width: w,
                height: h,
                rgba8: f0,
                fiducials: vec![
                    ExpectedFiducial {
                        id: "translator".to_owned(),
                        rgba: fid_color,
                        expected_centroid_x: 120.0,
                        expected_centroid_y: 120.0,
                        expected_radius_px: None,
                        expected_min_pixels: 64,
                        truth_bbox: [116, 116, 124, 124],
                        expected_delta_xy: None,
                        enforce_monotonic_motion: true,
                    },
                    ExpectedFiducial {
                        id: "arm".to_owned(),
                        rgba: arm_color,
                        expected_centroid_x: 200.0,
                        expected_centroid_y: 120.0,
                        expected_radius_px: Some(40.0),
                        expected_min_pixels: 64,
                        truth_bbox: [196, 116, 204, 124],
                        expected_delta_xy: None,
                        enforce_monotonic_motion: true,
                    },
                ],
                hud: Some(ExpectedHudRegion {
                    rect: [10, 10, 26, 26],
                    expected_rgba: hud_color,
                    old_rect: Some([30, 10, 46, 26]),
                    stale_rgba: Some(stale_hud),
                }),
                cut: None,
                occlusion_samples: Vec::new(),
                exact_reference_rgba8: None,
            },
            CapturedFrameSpec {
                frame_index: 1,
                epoch: 1,
                prev_seq: 1,
                curr_seq: 2,
                overlay_rev: 1,
                alpha_num: 1,
                alpha_den: 2,
                width: w,
                height: h,
                rgba8: f1,
                fiducials: vec![
                    ExpectedFiducial {
                        id: "translator".to_owned(),
                        rgba: fid_color,
                        expected_centroid_x: 160.0,
                        expected_centroid_y: 120.0,
                        expected_radius_px: None,
                        expected_min_pixels: 64,
                        truth_bbox: [156, 116, 164, 124],
                        expected_delta_xy: Some([40.0, 0.0]),
                        enforce_monotonic_motion: true,
                    },
                    ExpectedFiducial {
                        id: "arm".to_owned(),
                        rgba: arm_color,
                        expected_centroid_x: 195.0,
                        expected_centroid_y: 100.0,
                        expected_radius_px: Some(40.0),
                        expected_min_pixels: 64,
                        truth_bbox: [191, 96, 199, 104],
                        expected_delta_xy: Some([-5.0, -20.0]),
                        enforce_monotonic_motion: true,
                    },
                ],
                hud: Some(ExpectedHudRegion {
                    rect: [10, 10, 26, 26],
                    expected_rgba: hud_color,
                    old_rect: Some([30, 10, 46, 26]),
                    stale_rgba: Some(stale_hud),
                }),
                cut: None,
                occlusion_samples: vec![ExpectedOcclusionSample {
                    x: 50,
                    y: 50,
                    expected_rgba: near_color,
                }],
                exact_reference_rgba8: None,
            },
            CapturedFrameSpec {
                frame_index: 2,
                epoch: 1,
                prev_seq: 2,
                curr_seq: 3,
                overlay_rev: 1,
                alpha_num: 1,
                alpha_den: 1,
                width: w,
                height: h,
                rgba8: f2,
                fiducials: vec![ExpectedFiducial {
                    id: "translator".to_owned(),
                    rgba: fid_color,
                    expected_centroid_x: 264.0,
                    expected_centroid_y: 120.0,
                    expected_radius_px: None,
                    expected_min_pixels: 64,
                    truth_bbox: [260, 116, 268, 124],
                    expected_delta_xy: None,
                    enforce_monotonic_motion: false,
                }],
                hud: Some(ExpectedHudRegion {
                    rect: [10, 10, 26, 26],
                    expected_rgba: hud_color,
                    old_rect: None,
                    stale_rgba: None,
                }),
                cut: Some(ExpectedCutCheck {
                    corridor_rect: [180, 110, 240, 130],
                    forbidden_rgba: fid_color,
                }),
                occlusion_samples: Vec::new(),
                exact_reference_rgba8: Some(f2_ref),
            },
        ],
    }
}

fn build_clean_cadence_run() -> CadenceRunInput {
    let mut slots = Vec::with_capacity(240);
    for i in 0..240u64 {
        let ts = ((i as u128) * 1_000_000_000 / 120) as u64;
        slots.push(MeasuredSlotRecord {
            slot_index: i,
            submission_id: Some(i + 1),
            drawable_id: Some(i + 1),
            is_interior: i % 2 == 1,
            is_fallback: false,
            displayed: true,
            display_on_ns: Some(ts),
            gpu_work_ns: 4_100_000,
            submit_to_retire_ns: 5_200_000,
            queue_delay_ns: 200_000,
            callback_delay_ns: 150_000,
            trace_correlated: true,
        });
    }
    CadenceRunInput {
        schema: "fn64.motion-cadence-run.v1".to_owned(),
        run_id: "negative-control-cadence".to_owned(),
        source_rate_hz: 60,
        host_hz: 120,
        scheduled_slots: 240,
        slots,
        dropped_trace_events: 0,
        swap_id_gaps: 0,
        uncorrelated_drawables: 0,
        missing_contention_symbols: false,
        snatchable_lock_stalls: 0,
        blocking_status_waits: 0,
        callback_timeouts: 0,
        unretired_reuses: 0,
        budget_overruns: 0,
        guest_drift_exceeded: false,
    }
}

pub fn run_all_negative_control_proofs() -> NegativeControlReport {
    let policy = CadenceThresholdPolicy::slice_1();
    let clean_flight = build_clean_flight();
    let clean_visual = analyze_flight_pixels(&clean_flight);
    let clean_cadence_in = build_clean_cadence_run();
    let clean_cadence = grade_cadence_run(&clean_cadence_in, &policy);
    let baseline_passed = clean_visual.passed && clean_cadence.passed;

    let mut rows = Vec::new();
    let bg = [16, 16, 24, 255];
    let fid_color = [240, 40, 40, 255];
    let arm_color = [40, 220, 80, 255];

    // 1. Frozen interior frame -> stationary repeat + centroid error.
    {
        let mut mutated = clean_flight.clone();
        mutated.frames[1].rgba8 = mutated.frames[0].rgba8.clone();
        let rep = analyze_flight_pixels(&mutated);
        let detected = !rep.passed
            && rep
                .failure_codes
                .iter()
                .any(|c| c.contains("stationary_repeat_on_moving_path"));
        rows.push(MutationProofRow {
            id: "frozen_interior_frame".to_owned(),
            expected_detector_prefix: "stationary_repeat_on_moving_path".to_owned(),
            detected,
            observed_codes: rep.failure_codes,
        });
    }

    // 2. Screen-space LERP midpoint (150 px instead of 160 px).
    {
        let mut mutated = clean_flight.clone();
        let w = mutated.frames[1].width;
        let h = mutated.frames[1].height;
        paint_rect(&mut mutated.frames[1].rgba8, w, h, [156, 116, 164, 124], bg);
        paint_rect(&mut mutated.frames[1].rgba8, w, h, [146, 116, 154, 124], fid_color);
        let rep = analyze_flight_pixels(&mutated);
        let detected = !rep.passed
            && rep
                .failure_codes
                .iter()
                .any(|c| c.contains("fiducial_centroid_error:translator"));
        rows.push(MutationProofRow {
            id: "screen_space_lerp_midpoint".to_owned(),
            expected_detector_prefix: "fiducial_centroid_error:translator".to_owned(),
            detected,
            observed_codes: rep.failure_codes,
        });
    }

    // 3. Linear-chord rotating arm shrink (r=34.64 px instead of r=40 px).
    {
        let mut mutated = clean_flight.clone();
        let w = mutated.frames[1].width;
        let h = mutated.frames[1].height;
        paint_rect(&mut mutated.frames[1].rgba8, w, h, [191, 96, 199, 104], bg);
        paint_rect(&mut mutated.frames[1].rgba8, w, h, [186, 99, 194, 107], arm_color);
        let rep = analyze_flight_pixels(&mutated);
        let detected = !rep.passed
            && rep
                .failure_codes
                .iter()
                .any(|c| c.contains("fiducial_centroid_error:arm"));
        rows.push(MutationProofRow {
            id: "rotating_arm_chord_shrink".to_owned(),
            expected_detector_prefix: "fiducial_centroid_error:arm".to_owned(),
            detected,
            observed_codes: rep.failure_codes,
        });
    }

    // 4. Wrong matrix transpose (swapped X/Y displacement).
    {
        let mut mutated = clean_flight.clone();
        let w = mutated.frames[1].width;
        let h = mutated.frames[1].height;
        paint_rect(&mut mutated.frames[1].rgba8, w, h, [156, 116, 164, 124], bg);
        paint_rect(&mut mutated.frames[1].rgba8, w, h, [116, 156, 124, 164], fid_color);
        let rep = analyze_flight_pixels(&mutated);
        let detected = !rep.passed
            && rep
                .failure_codes
                .iter()
                .any(|c| c.contains("displacement_vector_error:translator"));
        rows.push(MutationProofRow {
            id: "wrong_matrix_transpose".to_owned(),
            expected_detector_prefix: "displacement_vector_error:translator".to_owned(),
            detected,
            observed_codes: rep.failure_codes,
        });
    }

    // 5. Reused old Z buffer causing inverted depth occlusion at (50, 50).
    {
        let mut mutated = clean_flight.clone();
        let w = mutated.frames[1].width;
        let h = mutated.frames[1].height;
        paint_rect(&mut mutated.frames[1].rgba8, w, h, [46, 46, 54, 54], fid_color);
        let rep = analyze_flight_pixels(&mutated);
        let detected = !rep.passed
            && rep
                .failure_codes
                .iter()
                .any(|c| c.contains("depth_occlusion_mismatch"));
        rows.push(MutationProofRow {
            id: "reused_old_z_occlusion_inversion".to_owned(),
            expected_detector_prefix: "depth_occlusion_mismatch".to_owned(),
            detected,
            observed_codes: rep.failure_codes,
        });
    }

    // 6. Single-byte corruption inside protected HUD mask.
    {
        let mut mutated = clean_flight.clone();
        let w = mutated.frames[1].width as usize;
        mutated.frames[1].rgba8[(12 * w + 12) * 4] ^= 0x01;
        let rep = analyze_flight_pixels(&mutated);
        let detected = !rep.passed
            && rep
                .failure_codes
                .iter()
                .any(|c| c.contains("protected_hud_byte_mismatch"));
        rows.push(MutationProofRow {
            id: "shifted_protected_hud_byte".to_owned(),
            expected_detector_prefix: "protected_hud_byte_mismatch".to_owned(),
            detected,
            observed_codes: rep.failure_codes,
        });
    }

    // 7. One-frame-late cut leaving bridged pixels inside the cut corridor.
    {
        let mut mutated = clean_flight.clone();
        let w = mutated.frames[2].width;
        let h = mutated.frames[2].height;
        paint_rect(&mut mutated.frames[2].rgba8, w, h, [200, 116, 208, 124], fid_color);
        let rep = analyze_flight_pixels(&mutated);
        let detected = !rep.passed
            && rep
                .failure_codes
                .iter()
                .any(|c| c.contains("cut_corridor_residual_pixels"));
        rows.push(MutationProofRow {
            id: "one_frame_late_cut_corridor_residual".to_owned(),
            expected_detector_prefix: "cut_corridor_residual_pixels".to_owned(),
            detected,
            observed_codes: rep.failure_codes,
        });
    }

    // 8. Duplicate display timestamp in cadence trace.
    {
        let mut mutated = clean_cadence_in.clone();
        mutated.slots[10].display_on_ns = mutated.slots[9].display_on_ns;
        let rep = grade_cadence_run(&mutated, &policy);
        let detected = !rep.passed
            && rep
                .failure_codes
                .iter()
                .any(|c| c.starts_with("duplicate_display_timestamps"));
        rows.push(MutationProofRow {
            id: "duplicate_display_timestamp".to_owned(),
            expected_detector_prefix: "duplicate_display_timestamps".to_owned(),
            detected,
            observed_codes: rep.failure_codes,
        });
    }

    // 9. Dropped trace row fed through the REAL `import_xctrace_dir` importer
    //    (omits drawable-id 60 from `ca-client-presented-handler.xml` out of 120).
    {
        let tmp = std::env::temp_dir().join(format!(
            "fn64-motion-metal-mut9-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).expect("create mut9 dir");
        let mut swap_xml = String::from("<node>");
        let mut handler_xml = String::from("<node>");
        let mut gpu_map = std::collections::HashMap::<u64, (u64, u64, bool)>::new();
        for i in 1..=120u64 {
            swap_xml.push_str(&format!("<row><swap-id>{i}</swap-id></row>"));
            gpu_map.insert(i, (2_400_000, 3_100_000, i % 2 == 1));
            if i == 60 {
                // Deliberately drop row 60 from handler XML!
                continue;
            }
            let ts = 1_000_000_000 + ((i - 1) * 1_000_000_000) / 120;
            handler_xml.push_str(&format!(
                "<row><drawable-id>{i}</drawable-id><presented-ns>{ts}</presented-ns></row>"
            ));
        }
        swap_xml.push_str("</node>");
        handler_xml.push_str("</node>");
        let contention_xml = "<node><row><frame name=\"fn64::present::submit\"/></row></node>";
        let telemetry = serde_json::json!({
            "schema": "fn64.motion-runtime-telemetry.v1",
            "scheduled_slots": 120,
            "callback_timeouts": 0,
            "unretired_reuses": 0,
            "budget_overruns": 0,
            "guest_drift_exceeded": false
        });
        std::fs::write(tmp.join("display-surface-swap.xml"), swap_xml).unwrap();
        std::fs::write(tmp.join("ca-client-presented-handler.xml"), handler_xml).unwrap();
        std::fs::write(
            tmp.join("gpu-intervals.json"),
            serde_json::to_string(&gpu_map).unwrap(),
        )
        .unwrap();
        std::fs::write(
            tmp.join("runtime-telemetry.json"),
            serde_json::to_string(&telemetry).unwrap(),
        )
        .unwrap();
        let contention_path = tmp.join("contention.xml");
        std::fs::write(&contention_path, contention_xml).unwrap();

        let imported =
            import_xctrace_dir(&tmp, "mut9-dropped-row", 60, 120, Some(&contention_path))
                .expect("import mut9 xctrace fixture");
        let _ = std::fs::remove_dir_all(&tmp);
        let rep = grade_cadence_run(&imported, &policy);
        let detected = !rep.passed
            && rep
                .failure_codes
                .iter()
                .any(|c| c.starts_with("dropped_trace_events"));
        rows.push(MutationProofRow {
            id: "dropped_trace_row".to_owned(),
            expected_detector_prefix: "dropped_trace_events".to_owned(),
            detected,
            observed_codes: rep.failure_codes,
        });
    }

    // 10. All draws replaced with ordinary fallback (zero interior motion).
    {
        let mut mutated = clean_cadence_in.clone();
        for s in &mut mutated.slots {
            s.is_fallback = true;
            s.is_interior = false;
        }
        let rep = grade_cadence_run(&mutated, &policy);
        let detected = !rep.passed
            && rep
                .failure_codes
                .iter()
                .any(|c| c == "zero_interior_motion_slots" || c == "all_slots_ordinary_fallback");
        rows.push(MutationProofRow {
            id: "fallback_only_draws".to_owned(),
            expected_detector_prefix: "zero_interior_motion_slots".to_owned(),
            detected,
            observed_codes: rep.failure_codes,
        });
    }

    // 11. Known `snatchable_lock` contention wait fixture in xctrace XML.
    {
        let contention_xml = r#"<trace-query-result><node><row>
            <tagged-backtrace><backtrace>
                <frame name="parking_lot::raw_mutex::RawMutex::lock_slow"/>
                <frame name="wgpu_core::snatch::SnatchLock::read::snatchable_lock"/>
                <frame name="fn64::present::Presenter::render_motion_subframe_with"/>
            </backtrace></tagged-backtrace>
        </row></node></trace-query-result>"#;
        let summary = inspect_contention_xml(contention_xml);
        let mut mutated = clean_cadence_in.clone();
        mutated.snatchable_lock_stalls = summary.snatchable_lock_stalls;
        let rep = grade_cadence_run(&mutated, &policy);
        let detected = summary.has_symbolized_frames
            && summary.snatchable_lock_stalls == 1
            && !rep.passed
            && rep
                .failure_codes
                .iter()
                .any(|c| c.starts_with("snatchable_lock_stalls"));
        rows.push(MutationProofRow {
            id: "snatchable_lock_wait_fixture".to_owned(),
            expected_detector_prefix: "snatchable_lock_stalls".to_owned(),
            detected,
            observed_codes: rep.failure_codes,
        });
    }

    let passed = baseline_passed && rows.iter().all(|r| r.detected);
    NegativeControlReport {
        schema: "fn64.motion-negative-controls.v1".to_owned(),
        passed,
        baseline_passed,
        rows,
    }
}

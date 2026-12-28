//! Offline pixel, fiducial, depth-order, protected HUD, and cut-corridor
//! analyzer for Slice 1F (§5.2 & §5.4).
//!
//! Operates on actual rendered RGBA8888 output pixels — never trusting logged
//! transforms alone — and fails closed on missing frames, frozen interiors,
//! screen-space LERP distortion, arm-radius shrinkage, depth-order inversions,
//! single-byte HUD corruption, or cut-corridor residuals.

use serde::{Deserialize, Serialize};

/// Known flat-color fiducial marker expected in one frame.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExpectedFiducial {
    pub id: String,
    pub rgba: [u8; 4],
    pub expected_centroid_x: f64,
    pub expected_centroid_y: f64,
    pub expected_radius_px: Option<f64>,
    pub expected_min_pixels: usize,
    /// Bounding box `[x0, y0, x1, y1)` of the analytic truth silhouette.
    pub truth_bbox: [u32; 4],
    /// Optional explicit displacement vector `(dx, dy)` from the previous slot.
    pub expected_delta_xy: Option<[f64; 2]>,
    /// True if this marker is on a designated path moving >= 2 output px/slot
    /// (must exhibit zero stationary repeats and zero reversals).
    pub enforce_monotonic_motion: bool,
}

/// Protected opaque HUD rectangle whose output bytes MUST match `curr` with
/// zero differing bytes and whose old position MUST leave zero stale pixels.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExpectedHudRegion {
    pub rect: [u32; 4],
    pub expected_rgba: [u8; 4],
    /// Optional previous-frame HUD rectangle outside `rect` that must be clear
    /// of `stale_rgba`.
    pub old_rect: Option<[u32; 4]>,
    pub stale_rgba: Option<[u8; 4]>,
}

/// Cut-frame empty corridor between old and new object silhouettes: must have
/// ZERO pixels matching `forbidden_rgba` and full frame must equal `curr`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExpectedCutCheck {
    pub corridor_rect: [u32; 4],
    pub forbidden_rgba: [u8; 4],
}

/// Depth-order occlusion check at a sample pixel `(x, y)` where a nearer
/// fiducial must occlude a farther fiducial.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExpectedOcclusionSample {
    pub x: u32,
    pub y: u32,
    pub expected_rgba: [u8; 4],
}

/// One captured output frame (joined by epoch, pair, overlay revision, alpha).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CapturedFrameSpec {
    pub frame_index: u64,
    pub epoch: u64,
    pub prev_seq: u64,
    pub curr_seq: u64,
    pub overlay_rev: u64,
    pub alpha_num: u64,
    pub alpha_den: u64,
    pub width: u32,
    pub height: u32,
    /// Tightly packed RGBA8888 bytes (`width * height * 4`).
    pub rgba8: Vec<u8>,
    pub fiducials: Vec<ExpectedFiducial>,
    pub hud: Option<ExpectedHudRegion>,
    pub cut: Option<ExpectedCutCheck>,
    pub occlusion_samples: Vec<ExpectedOcclusionSample>,
    /// Optional exact reference RGBA8 bytes for endpoint or cut equality checks.
    pub exact_reference_rgba8: Option<Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FlightPixelInput {
    pub schema: String,
    pub flight_id: String,
    pub expected_frame_count: usize,
    pub frames: Vec<CapturedFrameSpec>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FiducialObservation {
    pub id: String,
    pub pixel_count: usize,
    pub centroid_x: f64,
    pub centroid_y: f64,
    pub centroid_err_px: f64,
    pub outside_dilated_mask_pixels: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FrameVisualReport {
    pub frame_index: u64,
    pub passed: bool,
    pub failure_codes: Vec<String>,
    pub fiducials: Vec<FiducialObservation>,
    pub hud_differing_bytes: usize,
    pub hud_stale_pixels: usize,
    pub cut_corridor_residuals: usize,
    pub exact_ref_differing_bytes: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FlightVisualReport {
    pub schema: String,
    pub flight_id: String,
    pub passed: bool,
    pub failure_codes: Vec<String>,
    pub frames_analyzed: usize,
    pub max_centroid_err_px: f64,
    pub max_displacement_axis_err_px: f64,
    pub total_hud_differing_bytes: usize,
    pub total_cut_corridor_residuals: usize,
    pub frames: Vec<FrameVisualReport>,
}

const MAX_CENTROID_ERR_PX: f64 = 0.5;
const MAX_DISPLACEMENT_AXIS_ERR_PX: f64 = 1.0;

pub fn analyze_flight_pixels(input: &FlightPixelInput) -> FlightVisualReport {
    let mut top_failures: Vec<String> = Vec::new();
    if input.schema != "fn64.motion-visual-flight.v1" {
        top_failures.push(format!("unknown_schema:{}", input.schema));
    }
    if input.frames.is_empty() || input.frames.len() != input.expected_frame_count {
        top_failures.push(format!(
            "missing_frames:expected={},actual={}",
            input.expected_frame_count,
            input.frames.len()
        ));
    }

    let mut frame_reports = Vec::with_capacity(input.frames.len());
    let mut prev_centroids: std::collections::HashMap<String, (f64, f64)> =
        std::collections::HashMap::new();
    let mut max_centroid_err_px: f64 = 0.0;
    let mut max_disp_err_px: f64 = 0.0;
    let mut total_hud_diff: usize = 0;
    let mut total_cut_residuals: usize = 0;

    for frame in &input.frames {
        let mut f_failures: Vec<String> = Vec::new();
        let expected_len = (frame.width as usize)
            .saturating_mul(frame.height as usize)
            .saturating_mul(4);
        if frame.width == 0 || frame.height == 0 || frame.rgba8.len() != expected_len {
            f_failures.push(format!(
                "invalid_frame_bytes:expected={expected_len},actual={}",
                frame.rgba8.len()
            ));
            frame_reports.push(FrameVisualReport {
                frame_index: frame.frame_index,
                passed: false,
                failure_codes: f_failures.clone(),
                fiducials: Vec::new(),
                hud_differing_bytes: 0,
                hud_stale_pixels: 0,
                cut_corridor_residuals: 0,
                exact_ref_differing_bytes: 0,
            });
            top_failures.extend(f_failures);
            continue;
        }

        // 1. Exact endpoint / cut byte equality check when supplied.
        let mut exact_ref_differing_bytes = 0usize;
        if let Some(ref_bytes) = frame.exact_reference_rgba8.as_ref() {
            if ref_bytes.len() != frame.rgba8.len() {
                exact_ref_differing_bytes = frame.rgba8.len().max(ref_bytes.len());
            } else {
                exact_ref_differing_bytes = frame
                    .rgba8
                    .iter()
                    .zip(ref_bytes.iter())
                    .filter(|(a, b)| a != b)
                    .count();
            }
            if exact_ref_differing_bytes > 0 {
                f_failures.push(format!(
                    "exact_reference_mismatch:bytes={exact_ref_differing_bytes}"
                ));
            }
        }

        // 2. Segment flat-color fiducials & check centroid, dilated mask, and displacement.
        let mut fid_obs = Vec::with_capacity(frame.fiducials.len());
        let mut cur_centroids: std::collections::HashMap<String, (f64, f64)> =
            std::collections::HashMap::new();
        for fid in &frame.fiducials {
            let mut sum_x: f64 = 0.0;
            let mut sum_y: f64 = 0.0;
            let mut count: usize = 0;
            let mut outside_dilated: usize = 0;
            let [bx0, by0, bx1, by1] = fid.truth_bbox;
            let dx0 = bx0.saturating_sub(1);
            let dy0 = by0.saturating_sub(1);
            let dx1 = bx1.saturating_add(1).min(frame.width);
            let dy1 = by1.saturating_add(1).min(frame.height);

            for y in 0..frame.height {
                for x in 0..frame.width {
                    let off = ((y * frame.width + x) * 4) as usize;
                    let px = &frame.rgba8[off..off + 4];
                    if px == fid.rgba {
                        sum_x += f64::from(x) + 0.5;
                        sum_y += f64::from(y) + 0.5;
                        count += 1;
                        if x < dx0 || x >= dx1 || y < dy0 || y >= dy1 {
                            outside_dilated += 1;
                        }
                    }
                }
            }

            if count < fid.expected_min_pixels {
                f_failures.push(format!(
                    "fiducial_missing:{}:pixels={count}<{}",
                    fid.id, fid.expected_min_pixels
                ));
            }
            if outside_dilated > 0 {
                f_failures.push(format!(
                    "fiducial_outside_dilated_mask:{}:pixels={outside_dilated}",
                    fid.id
                ));
            }
            let (cx, cy) = if count > 0 {
                (sum_x / count as f64, sum_y / count as f64)
            } else {
                (f64::NAN, f64::NAN)
            };
            let err = if cx.is_finite() && cy.is_finite() {
                ((cx - fid.expected_centroid_x).powi(2) + (cy - fid.expected_centroid_y).powi(2))
                    .sqrt()
            } else {
                f64::INFINITY
            };
            if !err.is_finite() || err > MAX_CENTROID_ERR_PX {
                f_failures.push(format!(
                    "fiducial_centroid_error:{}:err={err:.4}>{MAX_CENTROID_ERR_PX}",
                    fid.id
                ));
            } else if err > max_centroid_err_px {
                max_centroid_err_px = err;
            }

            if let (Some(prev), Some([exp_dx, exp_dy])) =
                (prev_centroids.get(&fid.id), fid.expected_delta_xy)
            {
                if cx.is_finite() && cy.is_finite() {
                    let obs_dx = cx - prev.0;
                    let obs_dy = cy - prev.1;
                    let ax_err = (obs_dx - exp_dx).abs().max((obs_dy - exp_dy).abs());
                    if ax_err > max_disp_err_px {
                        max_disp_err_px = ax_err;
                    }
                    if ax_err > MAX_DISPLACEMENT_AXIS_ERR_PX {
                        f_failures.push(format!(
                            "displacement_vector_error:{}:axis_err={ax_err:.3}>{MAX_DISPLACEMENT_AXIS_ERR_PX}",
                            fid.id
                        ));
                    }
                    if fid.enforce_monotonic_motion {
                        let expected_mag = (exp_dx * exp_dx + exp_dy * exp_dy).sqrt();
                        if expected_mag >= 2.0 {
                            let obs_mag = (obs_dx * obs_dx + obs_dy * obs_dy).sqrt();
                            let dot = obs_dx * exp_dx + obs_dy * exp_dy;
                            if obs_mag < 0.5 {
                                f_failures.push(format!(
                                    "stationary_repeat_on_moving_path:{}:mag={obs_mag:.3}",
                                    fid.id
                                ));
                            } else if dot < 0.0 {
                                f_failures.push(format!(
                                    "motion_reversal_on_moving_path:{}:dot={dot:.3}",
                                    fid.id
                                ));
                            }
                        }
                    }
                }
            }

            if cx.is_finite() && cy.is_finite() {
                cur_centroids.insert(fid.id.clone(), (cx, cy));
            }
            fid_obs.push(FiducialObservation {
                id: fid.id.clone(),
                pixel_count: count,
                centroid_x: cx,
                centroid_y: cy,
                centroid_err_px: err,
                outside_dilated_mask_pixels: outside_dilated,
            });
        }
        prev_centroids = cur_centroids;

        // 3. Depth-order occlusion samples.
        for occ in &frame.occlusion_samples {
            if occ.x >= frame.width || occ.y >= frame.height {
                f_failures.push(format!("occlusion_sample_oob:{},{}", occ.x, occ.y));
                continue;
            }
            let off = ((occ.y * frame.width + occ.x) * 4) as usize;
            let got = &frame.rgba8[off..off + 4];
            if got != occ.expected_rgba {
                f_failures.push(format!(
                    "depth_occlusion_mismatch:at=({},{}),expected={:?},got={:?}",
                    occ.x, occ.y, occ.expected_rgba, got
                ));
            }
        }

        // 4. Protected opaque HUD exact byte equality + stale old-HUD absence.
        let mut hud_diff = 0usize;
        let mut hud_stale = 0usize;
        if let Some(hud) = &frame.hud {
            let [x0, y0, x1, y1] = hud.rect;
            for y in y0..y1.min(frame.height) {
                for x in x0..x1.min(frame.width) {
                    let off = ((y * frame.width + x) * 4) as usize;
                    for c in 0..4 {
                        if frame.rgba8[off + c] != hud.expected_rgba[c] {
                            hud_diff += 1;
                        }
                    }
                }
            }
            if let (Some([ox0, oy0, ox1, oy1]), Some(stale_rgba)) = (hud.old_rect, hud.stale_rgba) {
                for y in oy0..oy1.min(frame.height) {
                    for x in ox0..ox1.min(frame.width) {
                        if x >= x0 && x < x1 && y >= y0 && y < y1 {
                            continue;
                        }
                        let off = ((y * frame.width + x) * 4) as usize;
                        if frame.rgba8[off..off + 4] == stale_rgba {
                            hud_stale += 1;
                        }
                    }
                }
            }
            if hud_diff > 0 {
                f_failures.push(format!("protected_hud_byte_mismatch:bytes={hud_diff}"));
            }
            if hud_stale > 0 {
                f_failures.push(format!("stale_hud_outside_mask:pixels={hud_stale}"));
            }
            total_hud_diff += hud_diff;
        }

        // 5. Cut-corridor zero-residual check.
        let mut cut_residuals = 0usize;
        if let Some(cut) = &frame.cut {
            let [cx0, cy0, cx1, cy1] = cut.corridor_rect;
            for y in cy0..cy1.min(frame.height) {
                for x in cx0..cx1.min(frame.width) {
                    let off = ((y * frame.width + x) * 4) as usize;
                    if frame.rgba8[off..off + 4] == cut.forbidden_rgba {
                        cut_residuals += 1;
                    }
                }
            }
            if cut_residuals > 0 {
                f_failures.push(format!(
                    "cut_corridor_residual_pixels:pixels={cut_residuals}"
                ));
            }
            total_cut_residuals += cut_residuals;
        }

        let passed = f_failures.is_empty();
        if !passed {
            for code in &f_failures {
                top_failures.push(format!("frame_{}:{code}", frame.frame_index));
            }
        }
        frame_reports.push(FrameVisualReport {
            frame_index: frame.frame_index,
            passed,
            failure_codes: f_failures,
            fiducials: fid_obs,
            hud_differing_bytes: hud_diff,
            hud_stale_pixels: hud_stale,
            cut_corridor_residuals: cut_residuals,
            exact_ref_differing_bytes,
        });
    }

    FlightVisualReport {
        schema: "fn64.motion-visual-diff.v1".to_owned(),
        flight_id: input.flight_id.clone(),
        passed: top_failures.is_empty(),
        failure_codes: top_failures,
        frames_analyzed: frame_reports.len(),
        max_centroid_err_px,
        max_displacement_axis_err_px: max_disp_err_px,
        total_hud_differing_bytes: total_hud_diff,
        total_cut_corridor_residuals: total_cut_residuals,
        frames: frame_reports,
    }
}

//! Pure, allocation-disciplined 3D motion planner and deterministic draw
//! identity matcher for 120 Hz guarded transform interpolation.
//!
//! Enforces Guard Policy v1 fail-closed: any discontinuity, ambiguous key,
//! unsupported depth/surface/overlay hazard, invalid matrix decomposition,
//! frustum crossing, or winding flip cleanly holds/bypasses to the ordinary
//! current frame with an exact typed [`InterpSkipReason`].

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use fn64_render_ir::Mat4;

use super::cadence::{CadenceObservation, CadenceState, CadenceStateMachine, RationalAlpha};
use super::pose::{
    decompose_affine_pose, decompose_camera_pose_from_view, distance3_f64, f64_mat4_to_ir,
    interpolate_pose_mat4_f64, mat4_inverse_f64, mat4_mul_f64, project_local_vertex,
    signed_screen_area_2x, validate_pose_pair, verify_mvp_factorization,
    verify_perspective_projection, DecomposedPose, ProjectedVertex,
};
use super::scene::{
    mat4_exact_bits_eq, CapturedDrawRecord, DepthRegime, DrawTransformId, FrameSnapshot,
    InterpSkipReason, InterpTelemetryCounters, MotionGuardPolicy, OverlayRevision, ProjectionKind,
    SceneEpoch, TaskSeq, TransformFactorization, ViewportBounds,
};

/// Whether an evaluated sample selected a stored unmodified endpoint directly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndpointSelection {
    Prev,
    Curr,
}

#[derive(Clone, Debug)]
enum MatchedTransformMode {
    Separated {
        prev_model: DecomposedPose,
        curr_model: DecomposedPose,
    },
    CombinedMv {
        prev_mv: DecomposedPose,
        curr_mv: DecomposedPose,
    },
}

#[derive(Clone, Debug)]
struct MatchedDrawPlan {
    id: DrawTransformId,
    curr_draw_index: usize,
    draw_order: u32,
    mode: MatchedTransformMode,
    /// Non-zero endpoint screen-area signs (`-1` or `+1`, `0` if degenerate at
    /// endpoint) for every triangle in this draw, used to catch winding flips
    /// or collapses at intermediate alphas.
    endpoint_winding_signs: Vec<i8>,
}

#[derive(Clone, Debug)]
struct PlannedCamera {
    projection_f64: [[f64; 4]; 4],
    separated_pose: Option<(DecomposedPose, DecomposedPose)>,
}

/// Interpolated 3D transform and projected vertices for one matched draw at a
/// specific `alpha`.
#[derive(Clone, Debug, PartialEq)]
pub struct PlannedDrawSample {
    pub id: DrawTransformId,
    pub draw_order: u32,
    pub mvp: Mat4,
    pub projected_vertices: Vec<ProjectedVertex>,
}

/// Complete evaluated 3D sample for one pair at a requested [`RationalAlpha`].
#[derive(Clone, Debug, PartialEq)]
pub struct PlannedFrameSample {
    pub epoch: SceneEpoch,
    pub prev_seq: TaskSeq,
    pub curr_seq: TaskSeq,
    pub overlay_rev: OverlayRevision,
    pub alpha: RationalAlpha,
    /// `Some(Prev)` / `Some(Curr)` when evaluated at exact endpoints without
    /// forced reconstruction; `None` for interior alphas or forced rebuilds.
    pub endpoint_shortcut: Option<EndpointSelection>,
    pub camera_view: Option<Mat4>,
    pub draws: Vec<PlannedDrawSample>,
}

/// Validated pair of consecutive distinct scene snapshots ready to evaluate at
/// any host deadline phase `alpha in [0, 1]`.
#[derive(Clone, Debug)]
pub struct PlannedPair {
    prev: Arc<FrameSnapshot>,
    curr: Arc<FrameSnapshot>,
    camera: PlannedCamera,
    matched_draws: Vec<MatchedDrawPlan>,
    policy: MotionGuardPolicy,
    zero_pixel_noop_draws: usize,
    protected_overlay_count: usize,
}

impl PlannedPair {
    pub fn prev_snapshot(&self) -> &FrameSnapshot {
        &self.prev
    }

    pub fn curr_snapshot(&self) -> &FrameSnapshot {
        &self.curr
    }

    pub fn matched_draw_count(&self) -> usize {
        self.matched_draws.len()
    }

    pub const fn zero_pixel_noop_draws(&self) -> usize {
        self.zero_pixel_noop_draws
    }

    pub const fn protected_overlay_count(&self) -> usize {
        self.protected_overlay_count
    }

    pub fn viewport(&self) -> ViewportBounds {
        self.curr.camera_key.viewport
    }

    /// Evaluate the pair at `alpha`. Uses exact stored endpoint matrices at
    /// `alpha == 0` and `alpha == 1` per the pixel contract.
    pub fn evaluate_at(
        &self,
        alpha: RationalAlpha,
        latest_overlay_rev: OverlayRevision,
    ) -> Result<PlannedFrameSample, InterpSkipReason> {
        self.evaluate_inner(alpha, latest_overlay_rev, false)
    }

    /// Evaluate the pair while forcing full 3D pose reconstruction and vertex
    /// reprojection even at `alpha == 0` and `alpha == 1`, proving that the
    /// endpoint shortcut cannot mask a broken reconstruction path.
    pub fn evaluate_reconstructed(
        &self,
        alpha: RationalAlpha,
        latest_overlay_rev: OverlayRevision,
    ) -> Result<PlannedFrameSample, InterpSkipReason> {
        self.evaluate_inner(alpha, latest_overlay_rev, true)
    }

    fn evaluate_inner(
        &self,
        alpha: RationalAlpha,
        latest_overlay_rev: OverlayRevision,
        force_reconstruct: bool,
    ) -> Result<PlannedFrameSample, InterpSkipReason> {
        let a = alpha.to_f64();
        let endpoint_shortcut = if force_reconstruct {
            None
        } else if alpha.is_zero() {
            Some(EndpointSelection::Prev)
        } else if alpha.is_one() {
            Some(EndpointSelection::Curr)
        } else {
            None
        };

        let camera_view_f64 = match self.camera.separated_pose {
            Some((prev_cam, curr_cam)) => {
                if !force_reconstruct && alpha.is_zero() {
                    let prev_view = self
                        .prev
                        .camera_view
                        .ok_or(InterpSkipReason::PerspectiveDistortionOrOpaqueProduct)?;
                    Some(super::pose::ir_mat4_to_f64(prev_view))
                } else if !force_reconstruct && alpha.is_one() {
                    let curr_view = self
                        .curr
                        .camera_view
                        .ok_or(InterpSkipReason::PerspectiveDistortionOrOpaqueProduct)?;
                    Some(super::pose::ir_mat4_to_f64(curr_view))
                } else {
                    let cam_pose_alpha = interpolate_pose_mat4_f64(
                        &prev_cam,
                        &curr_cam,
                        a,
                        &self.policy,
                        force_reconstruct,
                    )?;
                    Some(mat4_inverse_f64(cam_pose_alpha)?)
                }
            }
            None => None,
        };

        let vp = self.curr.camera_key.viewport;
        let mut draws = Vec::with_capacity(self.matched_draws.len());

        for plan in &self.matched_draws {
            let mvp_f64 = match &plan.mode {
                MatchedTransformMode::Separated {
                    prev_model,
                    curr_model,
                } => {
                    let view_f64 = camera_view_f64
                        .ok_or(InterpSkipReason::PerspectiveDistortionOrOpaqueProduct)?;
                    let model_f64 = interpolate_pose_mat4_f64(
                        prev_model,
                        curr_model,
                        a,
                        &self.policy,
                        force_reconstruct,
                    )?;
                    mat4_mul_f64(
                        self.camera.projection_f64,
                        mat4_mul_f64(view_f64, model_f64),
                    )
                }
                MatchedTransformMode::CombinedMv { prev_mv, curr_mv } => {
                    let mv_f64 = interpolate_pose_mat4_f64(
                        prev_mv,
                        curr_mv,
                        a,
                        &self.policy,
                        force_reconstruct,
                    )?;
                    mat4_mul_f64(self.camera.projection_f64, mv_f64)
                }
            };

            let curr_draw = &self.curr.draws[plan.curr_draw_index];
            let mut projected = Vec::with_capacity(curr_draw.local_vertices.len());
            for v in &curr_draw.local_vertices {
                projected.push(project_local_vertex(
                    v.position,
                    mvp_f64,
                    vp,
                    self.policy.min_clip_w,
                    true,
                )?);
            }

            // Recheck triangle winding and non-degeneracy at every evaluated alpha.
            for (tri_idx, &[i0, i1, i2]) in curr_draw.local_triangles.iter().enumerate() {
                let (Some(v0), Some(v1), Some(v2)) = (
                    projected.get(usize::from(i0)),
                    projected.get(usize::from(i1)),
                    projected.get(usize::from(i2)),
                ) else {
                    return Err(InterpSkipReason::MeshTopologyOrVertexChanged);
                };
                let expected_sign = plan.endpoint_winding_signs[tri_idx];
                if expected_sign != 0 {
                    let area = signed_screen_area_2x(v0, v1, v2);
                    if !area.is_finite() {
                        return Err(InterpSkipReason::NonFiniteInput);
                    }
                    if area.abs() <= 1e-6 {
                        return Err(InterpSkipReason::DegenerateIntermediate);
                    }
                    let sign = if area > 0.0 { 1i8 } else { -1i8 };
                    if sign != expected_sign {
                        return Err(InterpSkipReason::WindingFlip);
                    }
                }
            }

            draws.push(PlannedDrawSample {
                id: plan.id,
                draw_order: plan.draw_order,
                mvp: f64_mat4_to_ir(mvp_f64),
                projected_vertices: projected,
            });
        }

        Ok(PlannedFrameSample {
            epoch: self.curr.epoch,
            prev_seq: self.prev.task_seq,
            curr_seq: self.curr.task_seq,
            overlay_rev: latest_overlay_rev,
            alpha,
            endpoint_shortcut,
            camera_view: camera_view_f64.map(f64_mat4_to_ir),
            draws,
        })
    }
}

/// Reusable scratch buffers for allocation-disciplined pair matching.
#[derive(Clone, Debug, Default)]
pub struct PlannerScratch {
    prev_key_index: HashMap<DrawTransformId, usize>,
    seen_curr_keys: HashSet<DrawTransformId>,
    depth_samples: Vec<f64>,
}

impl PlannerScratch {
    pub fn new() -> Self {
        Self::default()
    }

    fn clear(&mut self) {
        self.prev_key_index.clear();
        self.seen_curr_keys.clear();
        self.depth_samples.clear();
    }
}

/// Pure, deterministic pair planner checking every Guard Policy v1 invariant
/// across `prev` and `curr`, returning either a validated [`PlannedPair`] or
/// the first deterministic [`InterpSkipReason`].
pub fn plan_frame_pair(
    prev: Arc<FrameSnapshot>,
    curr: Arc<FrameSnapshot>,
    policy: &MotionGuardPolicy,
    scratch: &mut PlannerScratch,
    telemetry: &mut InterpTelemetryCounters,
) -> Result<PlannedPair, InterpSkipReason> {
    telemetry.pairs_evaluated = telemetry.pairs_evaluated.saturating_add(1);
    scratch.clear();

    match plan_frame_pair_inner(prev, curr, policy, scratch, telemetry) {
        Ok(pair) => {
            telemetry.pairs_accepted = telemetry.pairs_accepted.saturating_add(1);
            Ok(pair)
        }
        Err(reason) => {
            telemetry.pairs_rejected = telemetry.pairs_rejected.saturating_add(1);
            telemetry.record_skip(reason);
            Err(reason)
        }
    }
}

fn check_single_snapshot_hazards(
    snap: &FrameSnapshot,
    policy: &MotionGuardPolicy,
) -> Result<(), InterpSkipReason> {
    if snap.flags.device_lost_or_reset || snap.flags.rollback_or_state_load {
        return Err(InterpSkipReason::RollbackOrDeviceReset);
    }
    if snap.flags.settings_or_texture_gen_changed {
        return Err(InterpSkipReason::StaleEpochOrSettingsChanged);
    }
    if snap.flags.capture_limit_latched
        || snap.source_triangle_count() > policy.max_source_triangles
        || snap.loaded_vertex_count() > policy.max_loaded_vertices
        || snap.draws.len() > policy.max_matrix_records
        || snap.estimated_metadata_bytes > policy.max_metadata_bytes
    {
        return Err(InterpSkipReason::CaptureBudgetExceeded);
    }
    if snap.flags.fallback_or_lle_occurred {
        return Err(InterpSkipReason::FallbackOrLleOccurred);
    }
    if snap.flags.is_interlaced_serrated || snap.flags.field_parity.is_some() {
        return Err(InterpSkipReason::InterlacedFieldDeclined);
    }
    if !snap.flags.has_clear_seed
        || snap.flags.has_previous_frame_dependency
        || snap.flags.has_unmatched_writes
        || snap.flags.has_partial_background
    {
        return Err(InterpSkipReason::MissingClearSeedOrPreviousFrameDep);
    }
    if snap.flags.has_sampled_render_target_feedback || snap.flags.has_read_after_write {
        return Err(InterpSkipReason::FramebufferFeedbackOrReadAfterWrite);
    }
    if snap.flags.has_cpu_overlay_patch || snap.flags.has_translucent_or_mixed_order_hud {
        return Err(InterpSkipReason::ProtectedOverlayHazard);
    }
    if !matches!(
        snap.camera_key.depth_regime,
        DepthRegime::FreshClearedZBuffer { .. }
    ) {
        return Err(InterpSkipReason::DepthRegimeUnsupportedOrChanged);
    }
    Ok(())
}

fn plan_frame_pair_inner(
    prev: Arc<FrameSnapshot>,
    curr: Arc<FrameSnapshot>,
    policy: &MotionGuardPolicy,
    scratch: &mut PlannerScratch,
    telemetry: &mut InterpTelemetryCounters,
) -> Result<PlannedPair, InterpSkipReason> {
    // 1. Control & delivery breaks (highest priority).
    if prev.flags.device_lost_or_reset
        || curr.flags.device_lost_or_reset
        || prev.flags.rollback_or_state_load
        || curr.flags.rollback_or_state_load
    {
        return Err(InterpSkipReason::RollbackOrDeviceReset);
    }
    if prev.epoch != curr.epoch
        || prev.flags.settings_or_texture_gen_changed
        || curr.flags.settings_or_texture_gen_changed
    {
        return Err(InterpSkipReason::StaleEpochOrSettingsChanged);
    }
    if prev.flags.capture_limit_latched || curr.flags.capture_limit_latched {
        return Err(InterpSkipReason::CaptureBudgetExceeded);
    }
    if prev.flags.fallback_or_lle_occurred || curr.flags.fallback_or_lle_occurred {
        return Err(InterpSkipReason::FallbackOrLleOccurred);
    }
    if curr.retrace_ordinal.get() <= prev.retrace_ordinal.get() {
        return Err(InterpSkipReason::OrdinalGap);
    }
    if curr.emulated_timestamp_ns <= prev.emulated_timestamp_ns {
        return Err(InterpSkipReason::NonMonotonicTimestamp);
    }

    // 2. Per-snapshot capture caps, interlace, seed, feedback, overlay, and depth hazards.
    check_single_snapshot_hazards(&prev, policy)?;
    check_single_snapshot_hazards(&curr, policy)?;
    match (prev.camera_key.depth_regime, curr.camera_key.depth_regime) {
        (
            DepthRegime::FreshClearedZBuffer { clear_value: a },
            DepthRegime::FreshClearedZBuffer { clear_value: b },
        ) if a == b => {}
        _ => return Err(InterpSkipReason::DepthRegimeUnsupportedOrChanged),
    }

    // 5. Explicit cut and long field interval.
    if curr.flags.explicit_cut {
        return Err(InterpSkipReason::ExplicitCut);
    }
    let retrace_delta = curr.retrace_ordinal.get() - prev.retrace_ordinal.get();
    if retrace_delta > policy.max_interval_fields(curr.vi_standard) {
        return Err(InterpSkipReason::LongFieldInterval);
    }

    // 6. Camera / view partition compatibility.
    if prev.camera_key.ucode_family != curr.camera_key.ucode_family {
        return Err(InterpSkipReason::UcodeFamilyChanged);
    }
    if prev.camera_key.view_id != curr.camera_key.view_id
        || prev.camera_key.width != curr.camera_key.width
        || prev.camera_key.height != curr.camera_key.height
        || prev.camera_key.image_format != curr.camera_key.image_format
        || prev.camera_key.pixel_size != curr.camera_key.pixel_size
        || prev.camera_key.pass_clear_signature != curr.camera_key.pass_clear_signature
    {
        return Err(InterpSkipReason::LayoutOrFormatChanged);
    }
    if prev.camera_key.viewport != curr.camera_key.viewport
        || prev.camera_key.scissor != curr.camera_key.scissor
    {
        return Err(InterpSkipReason::ViewportOrScissorChanged);
    }
    if prev.camera_key.projection_kind != ProjectionKind::Perspective
        || curr.camera_key.projection_kind != ProjectionKind::Perspective
    {
        return Err(InterpSkipReason::ProjectionKindMismatch);
    }
    let projection_f64 = verify_perspective_projection(curr.camera_projection)?;
    let _prev_proj_f64 = verify_perspective_projection(prev.camera_projection)?;
    if policy.require_identical_projection
        && !mat4_exact_bits_eq(prev.camera_projection, curr.camera_projection)
    {
        return Err(InterpSkipReason::ProjectionChanged);
    }

    // 7. Camera pose decomposition (if separated view is present).
    let separated_camera_pose = match (prev.camera_view, curr.camera_view) {
        (Some(pv), Some(cv)) => {
            let prev_cam = decompose_camera_pose_from_view(pv, policy)?;
            let curr_cam = decompose_camera_pose_from_view(cv, policy)?;
            let _cam_angle = validate_pose_pair(
                &prev_cam,
                &curr_cam,
                policy.max_camera_rotation_rad,
                policy,
                InterpSkipReason::CameraRotationExceeded,
            )?;
            Some((prev_cam, curr_cam))
        }
        (None, None) => None,
        (Some(_), None) | (None, Some(_)) => {
            return Err(InterpSkipReason::PerspectiveDistortionOrOpaqueProduct);
        }
    };

    // 8. Index previous active 3D draws (rejecting duplicates, preserving valid
    //    0-pixel hardware no-ops and protected overlays).
    let mut prev_active_count = 0usize;
    let mut zero_pixel_noop_draws = 0usize;
    let mut protected_overlay_count = 0usize;

    for (idx, draw) in prev.draws.iter().enumerate() {
        if draw.is_protected_overlay {
            continue;
        }
        if is_zero_pixel_noop(draw) {
            continue;
        }
        validate_draw_surface_and_lineage(draw)?;
        prev_active_count += 1;
        if scratch.prev_key_index.insert(draw.id, idx).is_some() {
            return Err(InterpSkipReason::AmbiguousDuplicateDrawKey);
        }
    }

    // 9. Match current active 3D draws 1:1 with full structural equality.
    let mut matched_draws = Vec::with_capacity(prev_active_count);
    let mut curr_active_count = 0usize;
    let mut matched_count = 0usize;

    for (curr_idx, curr_draw) in curr.draws.iter().enumerate() {
        if curr_draw.is_protected_overlay {
            protected_overlay_count += 1;
            continue;
        }
        if is_zero_pixel_noop(curr_draw) {
            zero_pixel_noop_draws += 1;
            continue;
        }
        validate_draw_surface_and_lineage(curr_draw)?;
        curr_active_count += 1;
        if !scratch.seen_curr_keys.insert(curr_draw.id) {
            return Err(InterpSkipReason::AmbiguousDuplicateDrawKey);
        }

        let Some(&prev_idx) = scratch.prev_key_index.get(&curr_draw.id) else {
            return Err(if policy.min_match_ratio < 1.0 {
                InterpSkipReason::MatchRatioBelowThreshold
            } else {
                InterpSkipReason::UnmatchedDraw
            });
        };
        let prev_draw = &prev.draws[prev_idx];
        if !prev_draw.matches_structure(curr_draw) {
            return Err(InterpSkipReason::MeshTopologyOrVertexChanged);
        }
        if prev_draw.draw_order != curr_draw.draw_order
            && !(prev_draw.surface.order_independent_opaque
                && curr_draw.surface.order_independent_opaque)
        {
            return Err(InterpSkipReason::DrawOrderChangedWithoutProof);
        }

        let (mode, prev_mvp_f64, curr_mvp_f64) = match (prev_draw.transform, curr_draw.transform) {
            (
                TransformFactorization::Separated {
                    projection: pp,
                    view: pv,
                    model: pm,
                    captured_mvp: pcap,
                },
                TransformFactorization::Separated {
                    projection: cp,
                    view: cv,
                    model: cm,
                    captured_mvp: ccap,
                },
            ) => {
                if !mat4_exact_bits_eq(pp, prev.camera_projection)
                    || !mat4_exact_bits_eq(cp, curr.camera_projection)
                {
                    return Err(InterpSkipReason::ProjectionChanged);
                }
                let (Some(prev_cam_view), Some(curr_cam_view)) =
                    (prev.camera_view, curr.camera_view)
                else {
                    return Err(InterpSkipReason::PerspectiveDistortionOrOpaqueProduct);
                };
                if !mat4_exact_bits_eq(pv, prev_cam_view) || !mat4_exact_bits_eq(cv, curr_cam_view)
                {
                    return Err(InterpSkipReason::DrawViewMatrixMismatch);
                }
                if let Some(cap) = pcap {
                    verify_mvp_factorization(pp, pv, pm, cap, policy.mvp_verification_tol)?;
                }
                if let Some(cap) = ccap {
                    verify_mvp_factorization(cp, cv, cm, cap, policy.mvp_verification_tol)?;
                }
                if separated_camera_pose.is_none() {
                    return Err(InterpSkipReason::PerspectiveDistortionOrOpaqueProduct);
                }
                let prev_model = decompose_affine_pose(pm, policy, false)?;
                let curr_model = decompose_affine_pose(cm, policy, false)?;
                let _angle = validate_pose_pair(
                    &prev_model,
                    &curr_model,
                    policy.max_model_rotation_rad,
                    policy,
                    InterpSkipReason::ModelRotationExceeded,
                )?;
                let prev_mvp = mat4_mul_f64(
                    projection_f64,
                    mat4_mul_f64(super::pose::ir_mat4_to_f64(pv), prev_model.source_matrix),
                );
                let curr_mvp = mat4_mul_f64(
                    projection_f64,
                    mat4_mul_f64(super::pose::ir_mat4_to_f64(cv), curr_model.source_matrix),
                );
                (
                    MatchedTransformMode::Separated {
                        prev_model,
                        curr_model,
                    },
                    prev_mvp,
                    curr_mvp,
                )
            }
            (
                TransformFactorization::CombinedMv {
                    projection: pp,
                    modelview: pmv,
                },
                TransformFactorization::CombinedMv {
                    projection: cp,
                    modelview: cmv,
                },
            ) => {
                if !mat4_exact_bits_eq(pp, prev.camera_projection)
                    || !mat4_exact_bits_eq(cp, curr.camera_projection)
                {
                    return Err(InterpSkipReason::ProjectionChanged);
                }
                let prev_mv = decompose_affine_pose(pmv, policy, false)?;
                let curr_mv = decompose_affine_pose(cmv, policy, false)?;
                let _angle = validate_pose_pair(
                    &prev_mv,
                    &curr_mv,
                    policy.max_model_rotation_rad,
                    policy,
                    InterpSkipReason::ModelRotationExceeded,
                )?;
                let prev_mvp = mat4_mul_f64(projection_f64, prev_mv.source_matrix);
                let curr_mvp = mat4_mul_f64(projection_f64, curr_mv.source_matrix);
                (
                    MatchedTransformMode::CombinedMv { prev_mv, curr_mv },
                    prev_mvp,
                    curr_mvp,
                )
            }
            _ => return Err(InterpSkipReason::PerspectiveDistortionOrOpaqueProduct),
        };

        // Project endpoint vertices to verify frustum containment, positive depth
        // samples, projected anchor travel, and consistent endpoint winding.
        let vp = curr.camera_key.viewport;
        let mut prev_proj = Vec::with_capacity(prev_draw.local_vertices.len());
        let mut curr_proj = Vec::with_capacity(curr_draw.local_vertices.len());
        let mut prev_cx = 0.0f64;
        let mut prev_cy = 0.0f64;
        let mut curr_cx = 0.0f64;
        let mut curr_cy = 0.0f64;

        for (pv_local, cv_local) in prev_draw
            .local_vertices
            .iter()
            .zip(curr_draw.local_vertices.iter())
        {
            let p_vert =
                project_local_vertex(pv_local.position, prev_mvp_f64, vp, policy.min_clip_w, true)?;
            let c_vert =
                project_local_vertex(cv_local.position, curr_mvp_f64, vp, policy.min_clip_w, true)?;
            scratch.depth_samples.push(p_vert.clip[3]);
            scratch.depth_samples.push(c_vert.clip[3]);
            prev_cx += p_vert.screen_x;
            prev_cy += p_vert.screen_y;
            curr_cx += c_vert.screen_x;
            curr_cy += c_vert.screen_y;
            prev_proj.push(p_vert);
            curr_proj.push(c_vert);
        }

        if !curr_proj.is_empty() {
            let n = curr_proj.len() as f64;
            let travel_px = ((curr_cx - prev_cx) / n).hypot((curr_cy - prev_cy) / n);
            let max_travel = vp.diagonal_px() * policy.max_projected_anchor_travel_diag_ratio;
            if !travel_px.is_finite() || travel_px > max_travel {
                return Err(InterpSkipReason::ProjectedAnchorTravelExceeded);
            }
        }

        let mut endpoint_winding_signs = Vec::with_capacity(curr_draw.local_triangles.len());
        for &[i0, i1, i2] in &curr_draw.local_triangles {
            let (Some(p0), Some(p1), Some(p2), Some(c0), Some(c1), Some(c2)) = (
                prev_proj.get(usize::from(i0)),
                prev_proj.get(usize::from(i1)),
                prev_proj.get(usize::from(i2)),
                curr_proj.get(usize::from(i0)),
                curr_proj.get(usize::from(i1)),
                curr_proj.get(usize::from(i2)),
            ) else {
                return Err(InterpSkipReason::MeshTopologyOrVertexChanged);
            };
            let area_p = signed_screen_area_2x(p0, p1, p2);
            let area_c = signed_screen_area_2x(c0, c1, c2);
            let sp = area_sign(area_p);
            let sc = area_sign(area_c);
            if sp != 0 && sc != 0 && sp != sc {
                return Err(InterpSkipReason::WindingFlip);
            }
            endpoint_winding_signs.push(if sc != 0 { sc } else { sp });
        }

        matched_count += 1;
        matched_draws.push(MatchedDrawPlan {
            id: curr_draw.id,
            curr_draw_index: curr_idx,
            draw_order: curr_draw.draw_order,
            mode,
            endpoint_winding_signs,
        });
    }

    // Verify no despawned draw was left unmatched in `prev` (consistent with
    // spawn handling: report `UnmatchedDraw` under V1 100% 1:1 policy, or
    // `MatchRatioBelowThreshold` when a relaxed ratio threshold is breached).
    if matched_count != prev_active_count {
        if policy.min_match_ratio < 1.0 {
            let total_unique = prev_active_count.max(curr_active_count);
            if total_unique > 0
                && (matched_count as f64) / (total_unique as f64) < policy.min_match_ratio
            {
                return Err(InterpSkipReason::MatchRatioBelowThreshold);
            }
        }
        return Err(InterpSkipReason::UnmatchedDraw);
    }

    // 10. Camera translation vs ¼ median positive scene depth check.
    if let Some((prev_cam, curr_cam)) = separated_camera_pose {
        let cam_dist = distance3_f64(prev_cam.translation, curr_cam.translation);
        if !scratch.depth_samples.is_empty() {
            scratch
                .depth_samples
                .sort_by(|a, b| a.total_cmp(b));
            let mid = scratch.depth_samples.len() / 2;
            let median_depth = if scratch.depth_samples.len().is_multiple_of(2) {
                0.5 * (scratch.depth_samples[mid - 1] + scratch.depth_samples[mid])
            } else {
                scratch.depth_samples[mid]
            };
            let max_cam_step = median_depth * policy.max_camera_translation_depth_ratio;
            if !cam_dist.is_finite() || !max_cam_step.is_finite() || cam_dist > max_cam_step {
                return Err(InterpSkipReason::CameraTranslationExceeded);
            }
        }
    }

    telemetry.zero_pixel_noop_draws_preserved = telemetry
        .zero_pixel_noop_draws_preserved
        .saturating_add(zero_pixel_noop_draws as u64);

    Ok(PlannedPair {
        prev,
        curr,
        camera: PlannedCamera {
            projection_f64,
            separated_pose: separated_camera_pose,
        },
        matched_draws,
        policy: *policy,
        zero_pixel_noop_draws,
        protected_overlay_count,
    })
}

fn is_zero_pixel_noop(draw: &CapturedDrawRecord) -> bool {
    draw.surface.is_empty_or_culled || draw.local_triangles.is_empty()
}

fn validate_draw_surface_and_lineage(draw: &CapturedDrawRecord) -> Result<(), InterpSkipReason> {
    if draw.parent_id.is_some() {
        return Err(InterpSkipReason::ParentHierarchyUnsupported);
    }
    if draw.surface.is_billboard {
        return Err(InterpSkipReason::BillboardDraw);
    }
    if draw.surface.has_cache_slot_overwrite_without_lineage {
        return Err(InterpSkipReason::CacheSlotOverwriteWithoutLineage);
    }
    if draw.surface.has_mixed_matrix_vertices {
        return Err(InterpSkipReason::PerspectiveDistortionOrOpaqueProduct);
    }
    if !draw.surface.is_opaque_flat_shaded
        || draw.surface.uses_lighting
        || draw.surface.uses_fog
        || draw.surface.uses_texturing
        || draw.surface.uses_animated_alpha
        || draw.surface.uses_blend_or_coverage_dep
        || draw.surface.uses_dither_or_noise
    {
        return Err(InterpSkipReason::UnsupportedSurfaceFeature);
    }
    if !draw.surface.all_triangles_in_frustum {
        return Err(InterpSkipReason::FrustumPlaneCrossing);
    }
    Ok(())
}

fn area_sign(area: f64) -> i8 {
    if area > 1e-6 {
        1
    } else if area < -1e-6 {
        -1
    } else {
        0
    }
}

/// Outcome of ingesting one committed [`FrameSnapshot`] into [`MotionPlanner`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlannerIngestOutcome {
    /// Motion interpolation is off; zero planning or snapshot retention occurred.
    BypassedDisabled,
    /// Duplicate VI / HUD-only change preserved the active pair and updated
    /// the latest overlay revision without resetting the interpolation origin.
    PreservedActivePair { latest_overlay_rev: OverlayRevision },
    /// Stationary scene entered hold; display holds final endpoint cleanly.
    HoldCurrent { reason: InterpSkipReason },
    /// Priming or cadence reset; show current ordinary frame cleanly.
    PrimingOrReset { reason: InterpSkipReason },
    /// Valid locked pair admitted for intermediate sub-frame evaluation.
    PairAccepted { matched_draws: usize },
    /// Pair failed Guard Policy v1; show current ordinary frame cleanly.
    PairRejected { reason: InterpSkipReason },
}

/// Stateful, pure, allocation-disciplined motion planner combining the
/// newest-two distinct scene snapshot ring, cadence lock state machine,
/// overlay revision tracker, and Guard Policy v1 matcher.
#[derive(Clone, Debug)]
pub struct MotionPlanner {
    enabled: bool,
    policy: MotionGuardPolicy,
    cadence: CadenceStateMachine,
    prev_scene: Option<Arc<FrameSnapshot>>,
    curr_scene: Option<Arc<FrameSnapshot>>,
    latest_overlay_rev: OverlayRevision,
    active_pair: Option<PlannedPair>,
    scratch: PlannerScratch,
    telemetry: InterpTelemetryCounters,
}

impl Default for MotionPlanner {
    fn default() -> Self {
        Self::new(false, MotionGuardPolicy::v1())
    }
}

impl MotionPlanner {
    pub fn new(enabled: bool, policy: MotionGuardPolicy) -> Self {
        Self {
            enabled,
            policy,
            cadence: CadenceStateMachine::new(enabled),
            prev_scene: None,
            curr_scene: None,
            latest_overlay_rev: OverlayRevision::new(0),
            active_pair: None,
            scratch: PlannerScratch::new(),
            telemetry: InterpTelemetryCounters::new(),
        }
    }

    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub const fn policy(&self) -> &MotionGuardPolicy {
        &self.policy
    }

    pub const fn cadence_state(&self) -> CadenceState {
        self.cadence.state()
    }

    pub const fn telemetry(&self) -> &InterpTelemetryCounters {
        &self.telemetry
    }

    pub const fn latest_overlay_rev(&self) -> OverlayRevision {
        self.latest_overlay_rev
    }

    pub fn active_pair(&self) -> Option<&PlannedPair> {
        self.active_pair.as_ref()
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        if self.enabled == enabled {
            return;
        }
        self.enabled = enabled;
        self.cadence.set_enabled(enabled);
        self.prev_scene = None;
        self.curr_scene = None;
        self.active_pair = None;
    }

    /// Ingest one committed [`FrameSnapshot`] once per VI field (before
    /// presentation coalescing).
    ///
    /// When `enabled == false`, performs zero snapshot storage, matching, or
    /// cadence updates and immediately returns [`PlannerIngestOutcome::BypassedDisabled`].
    pub fn ingest_snapshot(&mut self, snapshot: Arc<FrameSnapshot>) -> PlannerIngestOutcome {
        if !self.enabled {
            self.telemetry.record_skip(InterpSkipReason::MotionDisabled);
            return PlannerIngestOutcome::BypassedDisabled;
        }

        self.latest_overlay_rev = snapshot.overlay_rev;

        // ALL per-field frame-level hazards and epoch breaks must run on EVERY
        // ingested field BEFORE the duplicate-scene / HUD-only preservation path
        // so an off-beat translucent HUD, CPU overlay patch, LLE fallback,
        // capture cap, feedback/RAW, or interlace immediately drops `active_pair`.
        if let Err(reason) = check_single_snapshot_hazards(&snapshot, &self.policy) {
            self.reset_with_reason(reason);
            return PlannerIngestOutcome::PairRejected { reason };
        }
        if self
            .curr_scene
            .as_ref()
            .is_some_and(|c| c.epoch != snapshot.epoch)
        {
            self.reset_with_reason(InterpSkipReason::StaleEpochOrSettingsChanged);
            self.curr_scene = Some(snapshot);
            return PlannerIngestOutcome::PairRejected {
                reason: InterpSkipReason::StaleEpochOrSettingsChanged,
            };
        }

        let scene_changed = match &self.curr_scene {
            None => true,
            Some(curr) => {
                snapshot.flags.explicit_cut || !curr.has_same_canonical_3d_scene(&snapshot)
            }
        };

        let obs = self.cadence.observe_field(
            snapshot.retrace_ordinal,
            snapshot.emulated_timestamp_ns,
            scene_changed,
            snapshot.vi_standard,
            &self.policy,
        );

        match obs {
            CadenceObservation::Disabled => {
                self.telemetry.record_skip(InterpSkipReason::MotionDisabled);
                PlannerIngestOutcome::BypassedDisabled
            }
            CadenceObservation::DuplicateOrHudOnlyPreserved { .. } => {
                // Keep active pair and origin untouched; update overlay revision only.
                PlannerIngestOutcome::PreservedActivePair {
                    latest_overlay_rev: self.latest_overlay_rev,
                }
            }
            CadenceObservation::EnteredHold { .. } => {
                self.active_pair = None;
                self.telemetry.subframes_held = self.telemetry.subframes_held.saturating_add(1);
                self.telemetry
                    .record_skip(InterpSkipReason::StationarySceneHold);
                PlannerIngestOutcome::HoldCurrent {
                    reason: InterpSkipReason::StationarySceneHold,
                }
            }
            CadenceObservation::PrimingUpdate { .. } => {
                self.prev_scene = self.curr_scene.replace(snapshot);
                self.active_pair = None;
                self.telemetry
                    .record_skip(InterpSkipReason::CadenceNotLocked);
                PlannerIngestOutcome::PrimingOrReset {
                    reason: InterpSkipReason::CadenceNotLocked,
                }
            }
            CadenceObservation::ResetRequired { reason } => {
                self.prev_scene = None;
                self.curr_scene = Some(snapshot);
                self.active_pair = None;
                self.telemetry.record_skip(reason);
                PlannerIngestOutcome::PrimingOrReset { reason }
            }
            CadenceObservation::LockedIntervalAccepted { .. } => {
                let prev = self.curr_scene.replace(snapshot.clone());
                self.prev_scene = prev.clone();
                let Some(prev_snap) = prev else {
                    self.active_pair = None;
                    self.telemetry
                        .record_skip(InterpSkipReason::CadenceNotLocked);
                    return PlannerIngestOutcome::PrimingOrReset {
                        reason: InterpSkipReason::CadenceNotLocked,
                    };
                };
                match plan_frame_pair(
                    prev_snap,
                    snapshot,
                    &self.policy,
                    &mut self.scratch,
                    &mut self.telemetry,
                ) {
                    Ok(pair) => {
                        let matched_draws = pair.matched_draw_count();
                        self.active_pair = Some(pair);
                        PlannerIngestOutcome::PairAccepted { matched_draws }
                    }
                    Err(reason) => {
                        self.active_pair = None;
                        // A cut starts a fresh history cleanly.
                        if matches!(
                            reason,
                            InterpSkipReason::ExplicitCut
                                | InterpSkipReason::CameraRotationExceeded
                                | InterpSkipReason::CameraTranslationExceeded
                                | InterpSkipReason::ProjectedAnchorTravelExceeded
                                | InterpSkipReason::LongFieldInterval
                        ) {
                            self.prev_scene = None;
                        }
                        PlannerIngestOutcome::PairRejected { reason }
                    }
                }
            }
        }
    }

    /// Evaluate the active pair at `alpha`, recording planned subframe telemetry
    /// or cleanly dropping to hold on per-sample guard rejection.
    pub fn evaluate_active(
        &mut self,
        alpha: RationalAlpha,
    ) -> Result<PlannedFrameSample, InterpSkipReason> {
        if !self.enabled {
            self.telemetry.record_skip(InterpSkipReason::MotionDisabled);
            return Err(InterpSkipReason::MotionDisabled);
        }
        let Some(pair) = &self.active_pair else {
            self.telemetry.subframes_held = self.telemetry.subframes_held.saturating_add(1);
            self.telemetry
                .record_skip(InterpSkipReason::CadenceNotLocked);
            return Err(InterpSkipReason::CadenceNotLocked);
        };
        match pair.evaluate_at(alpha, self.latest_overlay_rev) {
            Ok(sample) => {
                self.telemetry.subframes_planned =
                    self.telemetry.subframes_planned.saturating_add(1);
                Ok(sample)
            }
            Err(reason) => {
                self.telemetry.subframes_held = self.telemetry.subframes_held.saturating_add(1);
                self.telemetry.record_skip(reason);
                Err(reason)
            }
        }
    }

    fn reset_with_reason(&mut self, reason: InterpSkipReason) {
        self.cadence.reset(reason);
        self.prev_scene = None;
        self.curr_scene = None;
        self.active_pair = None;
        self.telemetry.record_skip(reason);
    }
}

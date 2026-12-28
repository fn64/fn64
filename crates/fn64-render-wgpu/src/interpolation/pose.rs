//! Pure 3D rigid/TRS pose decomposition, shortest-arc quaternion SLERP,
//! factorization verification, and N64 viewport vertex reprojection.
//!
//! Public boundaries use `fn64_render_ir::{Mat4, Vec3, Vec4}` (one vector type
//! per crate per `docs/RENDER-PORTING.md`) while internal decomposition,
//! inversion, residual checks, and SLERP execute in `f64` so S15.16 matrix
//! quantization and float rounding never introduce spurious drift.

use fn64_render_ir::{Mat4, Vec3, Vec4};

use super::scene::{InterpSkipReason, MotionGuardPolicy, ViewportBounds};
use super::Quat;

/// High-precision `f64` decomposed 3D affine pose (`T · R · S`) paired with the
/// exact source matrix so `alpha = 0.0` and `alpha = 1.0` preserve endpoints
/// with zero unintended drift.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DecomposedPose {
    pub translation: [f64; 3],
    /// Unit quaternion `(x, y, z, w)` in `f64`.
    pub rotation: [f64; 4],
    pub scale: [f64; 3],
    /// Original column-vector matrix in `f64` for exact endpoint fidelity.
    pub source_matrix: [[f64; 4]; 4],
}

impl DecomposedPose {
    pub fn translation_vec3(&self) -> Vec3 {
        Vec3::new(
            self.translation[0] as f32,
            self.translation[1] as f32,
            self.translation[2] as f32,
        )
    }

    pub fn scale_vec3(&self) -> Vec3 {
        Vec3::new(self.scale[0] as f32, self.scale[1] as f32, self.scale[2] as f32)
    }

    pub fn rotation_quat(&self) -> Quat {
        Quat {
            x: self.rotation[0] as f32,
            y: self.rotation[1] as f32,
            z: self.rotation[2] as f32,
            w: self.rotation[3] as f32,
        }
    }

    /// Compose `T · R · S` in `f64` (column-vector convention: `M · v`).
    pub fn to_mat4_f64(&self) -> [[f64; 4]; 4] {
        let r = quat_to_rot3_f64(self.rotation);
        let [sx, sy, sz] = self.scale;
        let [tx, ty, tz] = self.translation;
        [
            [r[0][0] * sx, r[0][1] * sy, r[0][2] * sz, tx],
            [r[1][0] * sx, r[1][1] * sy, r[1][2] * sz, ty],
            [r[2][0] * sx, r[2][1] * sy, r[2][2] * sz, tz],
            [0.0, 0.0, 0.0, 1.0],
        ]
    }

    /// Compose `T · R · S` as `fn64_render_ir::Mat4`.
    pub fn to_mat4(&self) -> Mat4 {
        f64_mat4_to_ir(self.to_mat4_f64())
    }
}

/// Reprojected vertex in homogeneous clip, NDC, and N64 viewport screen space
/// following `hle/gbi.rs::project_clipped_vertex` conventions.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProjectedVertex {
    pub clip: [f64; 4],
    pub ndc: [f64; 3],
    pub screen_x: f64,
    pub screen_y: f64,
    pub screen_z: f64,
    pub normalized_z: f64,
    pub inv_w: f64,
}

/// Convert `fn64_render_ir::Mat4` into a `[[f64; 4]; 4]` row-major array.
pub fn ir_mat4_to_f64(m: Mat4) -> [[f64; 4]; 4] {
    [
        [
            f64::from(m.rows[0].x),
            f64::from(m.rows[0].y),
            f64::from(m.rows[0].z),
            f64::from(m.rows[0].w),
        ],
        [
            f64::from(m.rows[1].x),
            f64::from(m.rows[1].y),
            f64::from(m.rows[1].z),
            f64::from(m.rows[1].w),
        ],
        [
            f64::from(m.rows[2].x),
            f64::from(m.rows[2].y),
            f64::from(m.rows[2].z),
            f64::from(m.rows[2].w),
        ],
        [
            f64::from(m.rows[3].x),
            f64::from(m.rows[3].y),
            f64::from(m.rows[3].z),
            f64::from(m.rows[3].w),
        ],
    ]
}

/// Convert a `[[f64; 4]; 4]` row-major array back into `fn64_render_ir::Mat4`.
pub fn f64_mat4_to_ir(m: [[f64; 4]; 4]) -> Mat4 {
    Mat4::from_rows([
        Vec4::new(m[0][0] as f32, m[0][1] as f32, m[0][2] as f32, m[0][3] as f32),
        Vec4::new(m[1][0] as f32, m[1][1] as f32, m[1][2] as f32, m[1][3] as f32),
        Vec4::new(m[2][0] as f32, m[2][1] as f32, m[2][2] as f32, m[2][3] as f32),
        Vec4::new(m[3][0] as f32, m[3][1] as f32, m[3][2] as f32, m[3][3] as f32),
    ])
}

/// Multiply two column-vector 4×4 matrices in `f64` (`(a · b) · v = a · (b · v)`).
pub fn mat4_mul_f64(a: [[f64; 4]; 4], b: [[f64; 4]; 4]) -> [[f64; 4]; 4] {
    let mut out = [[0.0f64; 4]; 4];
    for r in 0..4 {
        for c in 0..4 {
            out[r][c] = a[r][0] * b[0][c]
                + a[r][1] * b[1][c]
                + a[r][2] * b[2][c]
                + a[r][3] * b[3][c];
        }
    }
    out
}

/// Invert a 4×4 matrix in `f64` using Gaussian elimination with partial pivoting.
pub fn mat4_inverse_f64(m: [[f64; 4]; 4]) -> Result<[[f64; 4]; 4], InterpSkipReason> {
    if !is_mat4_finite_f64(&m) {
        return Err(InterpSkipReason::NonFiniteInput);
    }
    let mut aug = [[0.0f64; 8]; 4];
    for r in 0..4 {
        aug[r][..4].copy_from_slice(&m[r]);
        aug[r][4 + r] = 1.0;
    }
    for col in 0..4 {
        let mut pivot_row = col;
        let mut pivot_abs = aug[col][col].abs();
        for (r, row) in aug.iter().enumerate().skip(col + 1) {
            let v = row[col].abs();
            if v > pivot_abs {
                pivot_abs = v;
                pivot_row = r;
            }
        }
        if !pivot_abs.is_finite() || pivot_abs < 1e-12 {
            return Err(InterpSkipReason::SingularMatrix);
        }
        if pivot_row != col {
            aug.swap(col, pivot_row);
        }
        let inv_pivot = 1.0 / aug[col][col];
        for v in &mut aug[col] {
            *v *= inv_pivot;
        }
        for r in 0..4 {
            if r == col {
                continue;
            }
            let factor = aug[r][col];
            if factor != 0.0 {
                let pivot_vals = aug[col];
                for (dst, src) in aug[r].iter_mut().zip(pivot_vals) {
                    *dst -= factor * src;
                }
            }
        }
    }
    let mut out = [[0.0f64; 4]; 4];
    for r in 0..4 {
        out[r].copy_from_slice(&aug[r][4..8]);
    }
    if !is_mat4_finite_f64(&out) {
        return Err(InterpSkipReason::NonFiniteInput);
    }
    Ok(out)
}

/// Transform a 4-vector `m · v` in `f64`.
pub fn mat4_transform_vec4_f64(m: [[f64; 4]; 4], v: [f64; 4]) -> [f64; 4] {
    [
        m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2] + m[0][3] * v[3],
        m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2] + m[1][3] * v[3],
        m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2] + m[2][3] * v[3],
        m[3][0] * v[0] + m[3][1] * v[1] + m[3][2] * v[2] + m[3][3] * v[3],
    ]
}

/// Verify that `p` is a finite, invertible perspective projection matrix.
pub fn verify_perspective_projection(p: Mat4) -> Result<[[f64; 4]; 4], InterpSkipReason> {
    let m = ir_mat4_to_f64(p);
    if !is_mat4_finite_f64(&m) {
        return Err(InterpSkipReason::NonFiniteInput);
    }
    // Perspective projection requires non-zero focal scales on X/Y and projective W
    // driven by eye Z (`m[3][2] != 0`, `m[3][0] == m[3][1] == m[3][3] == 0`).
    if m[0][0].abs() < 1e-6 || m[1][1].abs() < 1e-6 {
        return Err(InterpSkipReason::SingularMatrix);
    }
    if m[3][2].abs() < 1e-6
        || m[3][0].abs() > 1e-5
        || m[3][1].abs() > 1e-5
        || m[3][3].abs() > 1e-5
    {
        return Err(InterpSkipReason::ProjectionKindMismatch);
    }
    let _inv = mat4_inverse_f64(m)?;
    Ok(m)
}

/// Verify `P · V · M` matches a captured combined matrix product within `tol`.
pub fn verify_mvp_factorization(
    projection: Mat4,
    view: Mat4,
    model: Mat4,
    captured_mvp: Mat4,
    tol: f64,
) -> Result<(), InterpSkipReason> {
    let p = ir_mat4_to_f64(projection);
    let v = ir_mat4_to_f64(view);
    let m = ir_mat4_to_f64(model);
    let cap = ir_mat4_to_f64(captured_mvp);
    if !is_mat4_finite_f64(&p)
        || !is_mat4_finite_f64(&v)
        || !is_mat4_finite_f64(&m)
        || !is_mat4_finite_f64(&cap)
    {
        return Err(InterpSkipReason::NonFiniteInput);
    }
    let expected = mat4_mul_f64(p, mat4_mul_f64(v, m));
    let rel_err = relative_max_entry_error(&expected, &cap);
    if !rel_err.is_finite() || rel_err > tol {
        return Err(InterpSkipReason::MvpFactorizationMismatch);
    }
    Ok(())
}

/// Decompose a column-vector affine matrix (`T · R · S`) under Guard Policy v1.
///
/// Rejects non-finite entries, non-affine/perspective bottom rows, singular or
/// low-determinant bases, shear, negative-determinant reflections (when
/// configured in `policy`), non-unit camera scale (when `require_unit_scale`),
/// and high TRS reconstruction residuals.
pub fn decompose_affine_pose(
    mat: Mat4,
    policy: &MotionGuardPolicy,
    require_unit_scale: bool,
) -> Result<DecomposedPose, InterpSkipReason> {
    decompose_affine_pose_f64(ir_mat4_to_f64(mat), policy, require_unit_scale)
}

pub fn decompose_affine_pose_f64(
    m: [[f64; 4]; 4],
    policy: &MotionGuardPolicy,
    require_unit_scale: bool,
) -> Result<DecomposedPose, InterpSkipReason> {
    if !is_mat4_finite_f64(&m) {
        return Err(InterpSkipReason::NonFiniteInput);
    }
    // Reject projective / perspective-distorted bottom rows loudly.
    if m[3][0].abs() > 1e-5
        || m[3][1].abs() > 1e-5
        || m[3][2].abs() > 1e-5
        || (m[3][3] - 1.0).abs() > 1e-5
    {
        return Err(InterpSkipReason::PerspectiveDistortionOrOpaqueProduct);
    }

    let translation = [m[0][3], m[1][3], m[2][3]];
    let c0 = [m[0][0], m[1][0], m[2][0]];
    let c1 = [m[0][1], m[1][1], m[2][1]];
    let c2 = [m[0][2], m[1][2], m[2][2]];

    let mut sx = norm3(c0);
    let sy = norm3(c1);
    let sz = norm3(c2);
    const MIN_SCALE: f64 = 1e-6;
    if !sx.is_finite()
        || !sy.is_finite()
        || !sz.is_finite()
        || sx < MIN_SCALE
        || sy < MIN_SCALE
        || sz < MIN_SCALE
    {
        return Err(InterpSkipReason::SingularMatrix);
    }

    let mut r0 = scale3(c0, 1.0 / sx);
    let r1 = scale3(c1, 1.0 / sy);
    let r2 = scale3(c2, 1.0 / sz);

    let det = dot3(r0, cross3(r1, r2));
    if !det.is_finite() {
        return Err(InterpSkipReason::NonFiniteInput);
    }
    if det.abs() < policy.min_normalized_basis_det_abs {
        return Err(InterpSkipReason::LowBasisDeterminant);
    }

    let max_dot = dot3(r0, r1)
        .abs()
        .max(dot3(r1, r2).abs())
        .max(dot3(r2, r0).abs());
    if max_dot > policy.max_shear_dot {
        return Err(InterpSkipReason::ShearedMatrix);
    }

    if det < 0.0 {
        if policy.reject_negative_determinant {
            return Err(InterpSkipReason::NegativeDeterminantReflection);
        }
        sx = -sx;
        r0 = scale3(r0, -1.0);
    }

    if require_unit_scale
        && ((sx - 1.0).abs() > policy.camera_unit_scale_tol
            || (sy - 1.0).abs() > policy.camera_unit_scale_tol
            || (sz - 1.0).abs() > policy.camera_unit_scale_tol)
    {
        return Err(InterpSkipReason::ScaleRatioExceeded);
    }

    // Orthonormalize residual quantization noise before Shepperd extraction.
    let g0 = normalize3(r0).ok_or(InterpSkipReason::SingularMatrix)?;
    let g1_proj = sub3(r1, scale3(g0, dot3(r1, g0)));
    let g1 = normalize3(g1_proj).ok_or(InterpSkipReason::SingularMatrix)?;
    let g2 = cross3(g0, g1);

    let rot = [[g0[0], g1[0], g2[0]], [g0[1], g1[1], g2[1]], [g0[2], g1[2], g2[2]]];
    let rotation = rot3_to_quat_f64(rot)?;

    let scale = if require_unit_scale {
        [1.0, 1.0, 1.0]
    } else {
        [sx, sy, sz]
    };

    let pose = DecomposedPose {
        translation,
        rotation,
        scale,
        source_matrix: m,
    };

    let rebuilt = pose.to_mat4_f64();
    let residual = relative_max_entry_error(&m, &rebuilt);
    if !residual.is_finite() || residual > policy.max_trs_residual {
        return Err(InterpSkipReason::TrsResidualExceeded);
    }

    Ok(pose)
}

/// Extract rigid world-space camera pose `C = inverse(V)` with unit scale.
///
/// Never uses non-TRS matrix LERP fallback.
pub fn decompose_camera_pose_from_view(
    view: Mat4,
    policy: &MotionGuardPolicy,
) -> Result<DecomposedPose, InterpSkipReason> {
    let view_f64 = ir_mat4_to_f64(view);
    // Validate view matrix structure first so reflection/shear/perspective
    // errors report on `view` cleanly before inversion.
    let _ = decompose_affine_pose_f64(view_f64, policy, true)?;
    let cam_pose_mat = mat4_inverse_f64(view_f64)?;
    decompose_affine_pose_f64(cam_pose_mat, policy, true)
}

/// Shortest-arc angular distance in radians `[0, π]` between two `f64` unit
/// quaternions via `4 · atan2(‖q0 − s·q1‖, ‖q0 + s·q1‖)`.
pub fn quat_angular_distance_rad_f64(q0: [f64; 4], q1: [f64; 4]) -> f64 {
    let dot = q0[0] * q1[0] + q0[1] * q1[1] + q0[2] * q1[2] + q0[3] * q1[3];
    let s = if dot < 0.0 { -1.0 } else { 1.0 };
    let diff = [
        q0[0] - s * q1[0],
        q0[1] - s * q1[1],
        q0[2] - s * q1[2],
        q0[3] - s * q1[3],
    ];
    let sum = [
        q0[0] + s * q1[0],
        q0[1] + s * q1[1],
        q0[2] + s * q1[2],
        q0[3] + s * q1[3],
    ];
    let diff_norm = (diff[0] * diff[0] + diff[1] * diff[1] + diff[2] * diff[2] + diff[3] * diff[3]).sqrt();
    let sum_norm = (sum[0] * sum[0] + sum[1] * sum[1] + sum[2] * sum[2] + sum[3] * sum[3]).sqrt();
    4.0 * diff_norm.atan2(sum_norm)
}

/// Guarded shortest-arc quaternion SLERP in `f64`.
///
/// - Handles antipodal sign-flip (`dot < 0 => negate q1`).
/// - Rejects unstable near-π axes (`angle >= near_pi_limit_rad`) cleanly.
/// - Preserves exact endpoints at `alpha == 0.0` and `alpha == 1.0`.
/// - Guarantees finite unit-norm output.
pub fn shortest_arc_slerp_f64(
    q0: [f64; 4],
    q1: [f64; 4],
    alpha: f64,
    near_pi_limit_rad: f64,
) -> Result<[f64; 4], InterpSkipReason> {
    if !alpha.is_finite()
        || !(0.0..=1.0).contains(&alpha)
        || !q0.iter().all(|v| v.is_finite())
        || !q1.iter().all(|v| v.is_finite())
    {
        return Err(InterpSkipReason::NonFiniteInput);
    }
    let norm0 = (q0[0] * q0[0] + q0[1] * q0[1] + q0[2] * q0[2] + q0[3] * q0[3]).sqrt();
    let norm1 = (q1[0] * q1[0] + q1[1] * q1[1] + q1[2] * q1[2] + q1[3] * q1[3]).sqrt();
    if !norm0.is_finite() || !norm1.is_finite() {
        return Err(InterpSkipReason::NonFiniteInput);
    }
    if (norm0 - 1.0).abs() > 1e-4 || (norm1 - 1.0).abs() > 1e-4 {
        return Err(InterpSkipReason::SingularMatrix);
    }
    let angle = quat_angular_distance_rad_f64(q0, q1);
    if !angle.is_finite() {
        return Err(InterpSkipReason::NonFiniteInput);
    }
    if angle >= near_pi_limit_rad {
        return Err(InterpSkipReason::UnstableNearPiRotation);
    }
    if alpha == 0.0 {
        return Ok(q0);
    }
    if alpha == 1.0 {
        return Ok(q1);
    }

    let mut dot = q0[0] * q1[0] + q0[1] * q1[1] + q0[2] * q1[2] + q0[3] * q1[3];
    let q1_aligned = if dot < 0.0 {
        dot = -dot;
        [-q1[0], -q1[1], -q1[2], -q1[3]]
    } else {
        q1
    };

    let (w0, w1) = if dot > 0.999_999_5 {
        (1.0 - alpha, alpha)
    } else {
        let theta = dot.clamp(-1.0, 1.0).acos();
        let sin_theta = theta.sin();
        if sin_theta.abs() < 1e-12 {
            (1.0 - alpha, alpha)
        } else {
            (
                ((1.0 - alpha) * theta).sin() / sin_theta,
                (alpha * theta).sin() / sin_theta,
            )
        }
    };

    let raw = [
        w0 * q0[0] + w1 * q1_aligned[0],
        w0 * q0[1] + w1 * q1_aligned[1],
        w0 * q0[2] + w1 * q1_aligned[2],
        w0 * q0[3] + w1 * q1_aligned[3],
    ];
    let norm = (raw[0] * raw[0] + raw[1] * raw[1] + raw[2] * raw[2] + raw[3] * raw[3]).sqrt();
    if !norm.is_finite() || norm <= 1e-12 {
        return Err(InterpSkipReason::SingularMatrix);
    }
    let inv = 1.0 / norm;
    Ok([raw[0] * inv, raw[1] * inv, raw[2] * inv, raw[3] * inv])
}

/// Validate pair-level pose compatibility (parity, scale ratio, near-π stability,
/// max rotation step) before admitting interpolation.
pub fn validate_pose_pair(
    prev: &DecomposedPose,
    curr: &DecomposedPose,
    max_rotation_rad: f64,
    policy: &MotionGuardPolicy,
    rotation_exceeded_reason: InterpSkipReason,
) -> Result<f64, InterpSkipReason> {
    for axis in 0..3 {
        let a = prev.scale[axis];
        let b = curr.scale[axis];
        if (a < 0.0) != (b < 0.0) {
            return Err(InterpSkipReason::ParityOrSignFlip);
        }
        let aa = a.abs();
        let bb = b.abs();
        if aa < 1e-6 || bb < 1e-6 {
            return Err(InterpSkipReason::SingularMatrix);
        }
        let ratio = if aa >= bb { aa / bb } else { bb / aa };
        if ratio > policy.max_scale_ratio {
            return Err(InterpSkipReason::ScaleRatioExceeded);
        }
    }

    let angle = quat_angular_distance_rad_f64(prev.rotation, curr.rotation);
    if !angle.is_finite() {
        return Err(InterpSkipReason::NonFiniteInput);
    }
    if angle >= policy.near_pi_axis_stability_rad {
        return Err(InterpSkipReason::UnstableNearPiRotation);
    }
    if angle > max_rotation_rad {
        return Err(rotation_exceeded_reason);
    }
    Ok(angle)
}

/// Interpolate a validated pose pair at `alpha in [0.0, 1.0]`.
///
/// Returns exact `prev` / `curr` matrix bits at `alpha == 0.0` / `alpha == 1.0`
/// unless `force_reconstruct` is true (which always runs TRS recomposition for
/// endpoint verification without hiding behind the shortcut).
pub fn interpolate_pose_mat4_f64(
    prev: &DecomposedPose,
    curr: &DecomposedPose,
    alpha: f64,
    policy: &MotionGuardPolicy,
    force_reconstruct: bool,
) -> Result<[[f64; 4]; 4], InterpSkipReason> {
    if !alpha.is_finite() || !(0.0..=1.0).contains(&alpha) {
        return Err(InterpSkipReason::NonFiniteInput);
    }
    if !force_reconstruct {
        if alpha == 0.0 {
            return Ok(prev.source_matrix);
        }
        if alpha == 1.0 {
            return Ok(curr.source_matrix);
        }
    }
    let rot = shortest_arc_slerp_f64(
        prev.rotation,
        curr.rotation,
        alpha,
        policy.near_pi_axis_stability_rad,
    )?;
    let translation = [
        prev.translation[0] + (curr.translation[0] - prev.translation[0]) * alpha,
        prev.translation[1] + (curr.translation[1] - prev.translation[1]) * alpha,
        prev.translation[2] + (curr.translation[2] - prev.translation[2]) * alpha,
    ];
    let scale = [
        prev.scale[0] + (curr.scale[0] - prev.scale[0]) * alpha,
        prev.scale[1] + (curr.scale[1] - prev.scale[1]) * alpha,
        prev.scale[2] + (curr.scale[2] - prev.scale[2]) * alpha,
    ];
    let pose = DecomposedPose {
        translation,
        rotation: rot,
        scale,
        source_matrix: [[0.0; 4]; 4],
    };
    Ok(pose.to_mat4_f64())
}

/// Project one local-space N64 vertex through `mvp` and `viewport` using
/// `hle/gbi.rs::project_clipped_vertex` conventions.
///
/// When `require_in_frustum` is true, any vertex crossing `[-w, +w]` on X, Y,
/// or Z fails closed with [`InterpSkipReason::FrustumPlaneCrossing`].
pub fn project_local_vertex(
    local_pos: [i16; 3],
    mvp: [[f64; 4]; 4],
    vp: ViewportBounds,
    min_clip_w: f64,
    require_in_frustum: bool,
) -> Result<ProjectedVertex, InterpSkipReason> {
    let v = [
        f64::from(local_pos[0]),
        f64::from(local_pos[1]),
        f64::from(local_pos[2]),
        1.0,
    ];
    let clip = mat4_transform_vec4_f64(mvp, v);
    if !clip.iter().all(|c| c.is_finite()) {
        return Err(InterpSkipReason::NonFiniteInput);
    }
    let w = clip[3];
    if w <= min_clip_w {
        return Err(InterpSkipReason::ClipWTooSmall);
    }
    let inv_w = 1.0 / w;
    let ndc_x = clip[0] * inv_w;
    let ndc_y = clip[1] * inv_w;
    let ndc_z = clip[2] * inv_w;
    if !(ndc_x.is_finite() && ndc_y.is_finite() && ndc_z.is_finite()) {
        return Err(InterpSkipReason::NonFiniteInput);
    }
    if require_in_frustum && (ndc_x.abs() > 1.0 || ndc_y.abs() > 1.0 || ndc_z.abs() > 1.0) {
        return Err(InterpSkipReason::FrustumPlaneCrossing);
    }
    let screen_x = vp.tx_f64() + ndc_x * vp.sx_f64();
    let screen_y = vp.ty_f64() - ndc_y * vp.sy_f64();
    let screen_z = (vp.tz_f64() + ndc_z * vp.sz_f64()) * 32.0;
    let normalized_z = (ndc_z + 1.0) * 0.5;
    Ok(ProjectedVertex {
        clip,
        ndc: [ndc_x, ndc_y, ndc_z],
        screen_x,
        screen_y,
        screen_z,
        normalized_z,
        inv_w,
    })
}

/// Signed double-area of a projected triangle in N64 screen space (`y` down).
pub fn signed_screen_area_2x(
    v0: &ProjectedVertex,
    v1: &ProjectedVertex,
    v2: &ProjectedVertex,
) -> f64 {
    (v1.screen_x - v0.screen_x) * (v2.screen_y - v0.screen_y)
        - (v2.screen_x - v0.screen_x) * (v1.screen_y - v0.screen_y)
}

/// Euclidean distance between two `f64` 3D points.
pub fn distance3_f64(a: [f64; 3], b: [f64; 3]) -> f64 {
    norm3(sub3(b, a))
}

fn is_mat4_finite_f64(m: &[[f64; 4]; 4]) -> bool {
    m.iter().all(|row| row.iter().all(|v| v.is_finite()))
}

fn relative_max_entry_error(a: &[[f64; 4]; 4], b: &[[f64; 4]; 4]) -> f64 {
    // Normalize the upper 3x3 linear basis independently of the translation
    // column and projective bottom row so a large world translation can never
    // dilute or mask rotation/scale/shear reconstruction residuals.
    let mut upper_diff = 0.0f64;
    let mut upper_mag = 1.0f64;
    for r in 0..3 {
        for c in 0..3 {
            upper_diff = upper_diff.max((a[r][c] - b[r][c]).abs());
            upper_mag = upper_mag.max(a[r][c].abs().max(b[r][c].abs()));
        }
    }

    let mut trans_diff = 0.0f64;
    let mut trans_mag = 1.0f64;
    for r in 0..3 {
        trans_diff = trans_diff.max((a[r][3] - b[r][3]).abs());
        trans_mag = trans_mag.max(a[r][3].abs().max(b[r][3].abs()));
    }

    let mut bottom_diff = 0.0f64;
    let mut bottom_mag = 1.0f64;
    for c in 0..4 {
        bottom_diff = bottom_diff.max((a[3][c] - b[3][c]).abs());
        bottom_mag = bottom_mag.max(a[3][c].abs().max(b[3][c].abs()));
    }

    (upper_diff / upper_mag)
        .max(trans_diff / trans_mag)
        .max(bottom_diff / bottom_mag)
}

fn dot3(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross3(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn sub3(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn scale3(a: [f64; 3], s: f64) -> [f64; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}

fn norm3(a: [f64; 3]) -> f64 {
    dot3(a, a).sqrt()
}

fn normalize3(a: [f64; 3]) -> Option<[f64; 3]> {
    let len = norm3(a);
    if !len.is_finite() || len <= 1e-12 {
        return None;
    }
    Some(scale3(a, 1.0 / len))
}

fn rot3_to_quat_f64(m: [[f64; 3]; 3]) -> Result<[f64; 4], InterpSkipReason> {
    let trace = m[0][0] + m[1][1] + m[2][2];
    let (x, y, z, w) = if trace > 0.0 {
        let s = 2.0 * (trace + 1.0).sqrt();
        (
            (m[2][1] - m[1][2]) / s,
            (m[0][2] - m[2][0]) / s,
            (m[1][0] - m[0][1]) / s,
            0.25 * s,
        )
    } else if m[0][0] >= m[1][1] && m[0][0] >= m[2][2] {
        let s = 2.0 * (1.0 + m[0][0] - m[1][1] - m[2][2]).max(0.0).sqrt();
        (
            0.25 * s,
            (m[0][1] + m[1][0]) / s,
            (m[0][2] + m[2][0]) / s,
            (m[2][1] - m[1][2]) / s,
        )
    } else if m[1][1] >= m[2][2] {
        let s = 2.0 * (1.0 + m[1][1] - m[0][0] - m[2][2]).max(0.0).sqrt();
        (
            (m[0][1] + m[1][0]) / s,
            0.25 * s,
            (m[1][2] + m[2][1]) / s,
            (m[0][2] - m[2][0]) / s,
        )
    } else {
        let s = 2.0 * (1.0 + m[2][2] - m[0][0] - m[1][1]).max(0.0).sqrt();
        (
            (m[0][2] + m[2][0]) / s,
            (m[1][2] + m[2][1]) / s,
            0.25 * s,
            (m[1][0] - m[0][1]) / s,
        )
    };
    let norm = (x * x + y * y + z * z + w * w).sqrt();
    if !norm.is_finite() || norm <= 1e-12 {
        return Err(InterpSkipReason::SingularMatrix);
    }
    let inv = 1.0 / norm;
    Ok([x * inv, y * inv, z * inv, w * inv])
}

fn quat_to_rot3_f64(q: [f64; 4]) -> [[f64; 3]; 3] {
    let [x, y, z, w] = q;
    let xx = x * x;
    let yy = y * y;
    let zz = z * z;
    let xy = x * y;
    let xz = x * z;
    let yz = y * z;
    let wx = w * x;
    let wy = w * y;
    let wz = w * z;
    [
        [1.0 - 2.0 * (yy + zz), 2.0 * (xy - wz), 2.0 * (xz + wy)],
        [2.0 * (xy + wz), 1.0 - 2.0 * (xx + zz), 2.0 * (yz - wx)],
        [2.0 * (xz - wy), 2.0 * (yz + wx), 1.0 - 2.0 * (xx + yy)],
    ]
}

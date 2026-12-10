//! Stage 6e: Presentation-only 60 / 120 Hz camera, model, and HUD transform
//! interpolation (`FrameRateTarget`).
//!
//! Strictly `Presentation`-scoped:
//! - Guest logic ticks, VI cadence, RDRAM bytes, exact CPU/compute rasterizers,
//!   and `SimulationStateDigest` are never modified.
//! - Per-title [`TransformInterpolationHook`]s receive only a read-only `&[u8]`
//!   slice of guest RDRAM, enforcing the no-guest-mutation invariant in the
//!   type system.
//! - Uses `fn64_render_ir::{Vec3, Vec4, Mat4}` directly (one vector type per
//!   crate per `docs/RENDER-PORTING.md`) with clean-room TRS/quaternion math,
//!   exact rational sub-frame scheduling, and loud validation errors on
//!   corrupt/non-finite inputs or duplicate entity/HUD IDs.
//!
//! ## Matrix convention
//!
//! [`fn64_render_ir::Mat4`] is row-major with column-vector transform
//! multiplication (`Mat4::transform_point(v) = M · v`, translation in column 3:
//! `rows[0..3].w`). Public libultra N64 `Mtx` fixed-point matrices (`guMtxF2L`,
//! N64 Programming Manual §11.3) store S15.16 entries in row-vector convention
//! (`vᵀ · M`, translation in row 3). Both [`decode_n64_mtx_row_vector`] and
//! [`decode_n64_mtx_as_column_transform`] are provided so per-title hooks
//! convert explicitly without silent transpose errors.

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub use fn64_render_ir::{Mat4, Vec3, Vec4};

use crate::targets::TriangleFixture;

/// Presentation-only target frame rate for camera, model, and HUD transform
/// interpolation between committed guest logic ticks.
///
/// Guest simulation tick rate, VI interrupts, AI audio timing, and RDRAM are
/// completely unaffected by this setting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum FrameRateTarget {
    /// Present strictly at the guest's native tick cadence (no sub-frame
    /// transform interpolation; always emits `alpha = 1.0`).
    #[default]
    Native = 0,
    /// Interpolate camera, model, and HUD transforms to 60 Hz presentation
    /// cadence between guest ticks.
    Hz60 = 1,
    /// Interpolate camera, model, and HUD transforms to 120 Hz presentation
    /// cadence between guest ticks.
    Hz120 = 2,
}

impl FrameRateTarget {
    pub const ALL: [Self; 3] = [Self::Native, Self::Hz60, Self::Hz120];

    const fn from_u8(raw: u8) -> Self {
        match raw {
            1 => Self::Hz60,
            2 => Self::Hz120,
            _ => Self::Native,
        }
    }

    /// Target host presentation rate in Hz, or `None` for [`Self::Native`].
    pub const fn target_hz(self) -> Option<u32> {
        match self {
            Self::Native => None,
            Self::Hz60 => Some(60),
            Self::Hz120 => Some(120),
        }
    }

    /// True when sub-frame transform interpolation is enabled (`Hz60` or `Hz120`).
    pub const fn is_interpolated(self) -> bool {
        !matches!(self, Self::Native)
    }

    /// Nominal host presentation interval (rounded to nearest nanosecond) for
    /// display/timer pacing, or `None` for [`Self::Native`].
    ///
    /// Sub-frame alpha scheduling uses exact integer rational arithmetic in
    /// [`SubframeScheduler`] so long runs never accumulate rounding drift.
    pub const fn nominal_frame_interval(self) -> Option<Duration> {
        match self {
            Self::Native => None,
            Self::Hz60 => Some(Duration::from_nanos(16_666_667)),
            Self::Hz120 => Some(Duration::from_nanos(8_333_333)),
        }
    }

    /// Deterministic sub-frame interpolation factors for one guest tick interval
    /// starting from phase zero.
    ///
    /// - Returns `[1.0]` for [`Self::Native`] or when `target_hz <= guest_tick_hz`.
    /// - For integer ratios (e.g. 30 Hz -> 60 Hz, 30 Hz -> 120 Hz, 20 Hz -> 60 Hz,
    ///   20 Hz -> 120 Hz, 60 Hz -> 120 Hz), returns evenly spaced alphas ending
    ///   at exact `1.0`.
    /// - For non-integer ratios (e.g. PAL 50 Hz -> 60 Hz), use
    ///   [`SubframeScheduler`] across consecutive ticks for drift-free rational
    ///   phase carry.
    pub fn subframe_alphas(
        self,
        guest_tick_hz: u32,
    ) -> Result<Vec<InterpolationAlpha>, InterpolationError> {
        let mut scheduler = SubframeScheduler::try_new(self, guest_tick_hz)?;
        Ok(scheduler.next_guest_tick())
    }
}

/// Loud typed errors returned by transform interpolation validation and math.
#[derive(Clone, Debug, PartialEq)]
pub enum InterpolationError {
    ZeroTickRate,
    NonFiniteValue {
        field: &'static str,
    },
    AlphaOutOfRange {
        value: f32,
    },
    OpacityOutOfRange {
        value: f32,
    },
    NonPositiveScale {
        field: &'static str,
        value: f32,
    },
    InvalidPolicyThreshold {
        field: &'static str,
        value: f32,
    },
    NonAffineMatrix {
        bottom_row: [f32; 4],
    },
    SingularMatrix,
    ShearedMatrix {
        max_dot: f32,
    },
    ZeroQuaternionNorm,
    DuplicateEntityId {
        id: EntityId,
    },
    DuplicateHudId {
        id: HudElementId,
    },
    NonMonotonicTick {
        previous: u64,
        current: u64,
    },
    InvalidRdramSlice {
        offset: u32,
        needed: usize,
        available: usize,
    },
    InvalidFixtureExtent {
        width: f32,
        height: f32,
    },
    FixtureKindMismatch {
        expected: &'static str,
    },
}

impl fmt::Display for InterpolationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroTickRate => write!(f, "guest tick rate must be greater than zero"),
            Self::NonFiniteValue { field } => write!(f, "`{field}` contains a non-finite float"),
            Self::AlphaOutOfRange { value } => {
                write!(f, "interpolation alpha ({value}) must be finite in 0.0..=1.0")
            }
            Self::OpacityOutOfRange { value } => {
                write!(f, "HUD opacity ({value}) must be finite in 0.0..=1.0")
            }
            Self::NonPositiveScale { field, value } => {
                write!(f, "`{field}` ({value}) must be finite and > 0")
            }
            Self::InvalidPolicyThreshold { field, value } => {
                write!(f, "policy threshold `{field}` ({value}) is invalid")
            }
            Self::NonAffineMatrix { bottom_row } => write!(
                f,
                "expected affine 4x4 matrix with bottom row [0, 0, 0, 1], got {bottom_row:?}"
            ),
            Self::SingularMatrix => write!(f, "matrix is singular or degenerate"),
            Self::ShearedMatrix { max_dot } => write!(
                f,
                "rotation columns are not orthogonal (max |dot| = {max_dot:.5})"
            ),
            Self::ZeroQuaternionNorm => write!(f, "quaternion norm must be positive and finite"),
            Self::DuplicateEntityId { id } => {
                write!(f, "duplicate model EntityId({}) in one guest tick snapshot", id.get())
            }
            Self::DuplicateHudId { id } => {
                write!(f, "duplicate HUD HudElementId({}) in one guest tick snapshot", id.get())
            }
            Self::NonMonotonicTick { previous, current } => write!(
                f,
                "non-monotonic guest tick ordinal: current {current} <= previous {previous}"
            ),
            Self::InvalidRdramSlice {
                offset,
                needed,
                available,
            } => write!(
                f,
                "RDRAM slice too small for {needed}-byte read at offset {offset:#x} (len {available})"
            ),
            Self::InvalidFixtureExtent { width, height } => write!(
                f,
                "TriangleFixture has invalid guest resolution ({width}x{height})"
            ),
            Self::FixtureKindMismatch { expected } => {
                write!(f, "TriangleFixture kind mismatch: expected {expected}")
            }
        }
    }
}

impl std::error::Error for InterpolationError {}

/// Validated finite interpolation factor `alpha` in `[0.0, 1.0]`.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
pub struct InterpolationAlpha(f32);

impl InterpolationAlpha {
    pub const ZERO: Self = Self(0.0);
    pub const ONE: Self = Self(1.0);

    pub fn try_new(value: f32) -> Result<Self, InterpolationError> {
        if !value.is_finite() {
            return Err(InterpolationError::NonFiniteValue { field: "alpha" });
        }
        if !(0.0..=1.0).contains(&value) {
            return Err(InterpolationError::AlphaOutOfRange { value });
        }
        Ok(Self(value))
    }

    pub const fn get(self) -> f32 {
        self.0
    }
}

/// Exact rational sub-frame phase scheduler mapping guest logic ticks to
/// `FrameRateTarget` presentation sub-frames without floating-point drift.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubframeScheduler {
    target: FrameRateTarget,
    guest_tick_hz: u32,
    /// Next presentation instant measured from the start of the current guest
    /// tick interval, in `1 / target_hz` guest-tick units (`1..=guest_tick_hz`).
    phase_num: u64,
}

impl SubframeScheduler {
    pub fn try_new(
        target: FrameRateTarget,
        guest_tick_hz: u32,
    ) -> Result<Self, InterpolationError> {
        if guest_tick_hz == 0 {
            return Err(InterpolationError::ZeroTickRate);
        }
        Ok(Self {
            target,
            guest_tick_hz,
            phase_num: u64::from(guest_tick_hz),
        })
    }

    pub const fn target(self) -> FrameRateTarget {
        self.target
    }

    pub const fn guest_tick_hz(self) -> u32 {
        self.guest_tick_hz
    }

    pub fn reset(&mut self) {
        self.phase_num = u64::from(self.guest_tick_hz);
    }

    /// Advance by one committed guest logic tick and return the strictly
    /// increasing presentation interpolation alphas `in (0.0, 1.0]` for that
    /// interval.
    ///
    /// Never downsamples: when `target == Native` or `target_hz <= guest_tick_hz`,
    /// always emits `[InterpolationAlpha::ONE]`.
    pub fn next_guest_tick(&mut self) -> Vec<InterpolationAlpha> {
        let Some(target_hz) = self.target.target_hz() else {
            return vec![InterpolationAlpha::ONE];
        };
        if target_hz <= self.guest_tick_hz {
            return vec![InterpolationAlpha::ONE];
        }
        let g = u64::from(self.guest_tick_hz);
        let t = u64::from(target_hz);
        let mut alphas = Vec::with_capacity((t.div_ceil(g) + 1) as usize);
        while self.phase_num <= t {
            let alpha = if self.phase_num == t {
                InterpolationAlpha::ONE
            } else {
                // Compute in f64 before narrowing so rational steps stay accurate.
                let raw = ((self.phase_num as f64) / (t as f64)) as f32;
                InterpolationAlpha(raw.clamp(0.0, 1.0))
            };
            alphas.push(alpha);
            self.phase_num += g;
        }
        self.phase_num -= t;
        debug_assert!(
            !alphas.is_empty(),
            "target_hz > guest_tick_hz always emits >= 1 alpha"
        );
        alphas
    }
}

/// Unit Hamilton quaternion `(x, y, z, w)` for shortest-arc 3D rotation SLERP.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Quat {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub w: f32,
}

impl Default for Quat {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl Quat {
    pub const IDENTITY: Self = Self {
        x: 0.0,
        y: 0.0,
        z: 0.0,
        w: 1.0,
    };

    /// Construct and normalize a unit quaternion. Rejects non-finite or
    /// zero-length inputs loudly.
    pub fn try_new(x: f32, y: f32, z: f32, w: f32) -> Result<Self, InterpolationError> {
        if !(x.is_finite() && y.is_finite() && z.is_finite() && w.is_finite()) {
            return Err(InterpolationError::NonFiniteValue {
                field: "quaternion",
            });
        }
        let norm_sq = f64::from(x) * f64::from(x)
            + f64::from(y) * f64::from(y)
            + f64::from(z) * f64::from(z)
            + f64::from(w) * f64::from(w);
        if !norm_sq.is_finite() || norm_sq <= 1e-12 {
            return Err(InterpolationError::ZeroQuaternionNorm);
        }
        let inv = 1.0 / norm_sq.sqrt();
        Ok(Self {
            x: (f64::from(x) * inv) as f32,
            y: (f64::from(y) * inv) as f32,
            z: (f64::from(z) * inv) as f32,
            w: (f64::from(w) * inv) as f32,
        })
    }

    /// Construct a unit rotation quaternion from an axis and angle in radians.
    pub fn from_axis_angle(axis: Vec3, angle_rad: f32) -> Result<Self, InterpolationError> {
        if !(axis.x.is_finite()
            && axis.y.is_finite()
            && axis.z.is_finite()
            && angle_rad.is_finite())
        {
            return Err(InterpolationError::NonFiniteValue {
                field: "axis_angle",
            });
        }
        let len_sq = f64::from(axis.x) * f64::from(axis.x)
            + f64::from(axis.y) * f64::from(axis.y)
            + f64::from(axis.z) * f64::from(axis.z);
        if len_sq <= 1e-12 {
            return Err(InterpolationError::ZeroQuaternionNorm);
        }
        let inv_len = 1.0 / len_sq.sqrt();
        let half = f64::from(angle_rad) * 0.5;
        let (s, c) = half.sin_cos();
        Self::try_new(
            (f64::from(axis.x) * inv_len * s) as f32,
            (f64::from(axis.y) * inv_len * s) as f32,
            (f64::from(axis.z) * inv_len * s) as f32,
            c as f32,
        )
    }

    /// Extract a unit quaternion from a right-handed orthonormal 3×3 rotation
    /// matrix `rows[row][col]` using Shepperd's branch-stable method.
    pub fn from_rotation_matrix(m: [[f32; 3]; 3]) -> Result<Self, InterpolationError> {
        for row in m {
            if !row.iter().all(|v| v.is_finite()) {
                return Err(InterpolationError::NonFiniteValue {
                    field: "rotation_matrix",
                });
            }
        }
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
        Self::try_new(x, y, z, w)
    }

    /// Convert this unit quaternion to a row-major 3×3 rotation matrix
    /// matching column-vector multiplication (`R · v`).
    pub fn to_rotation_matrix(self) -> [[f32; 3]; 3] {
        let xx = self.x * self.x;
        let yy = self.y * self.y;
        let zz = self.z * self.z;
        let xy = self.x * self.y;
        let xz = self.x * self.z;
        let yz = self.y * self.z;
        let wx = self.w * self.x;
        let wy = self.w * self.y;
        let wz = self.w * self.z;
        [
            [1.0 - 2.0 * (yy + zz), 2.0 * (xy - wz), 2.0 * (xz + wy)],
            [2.0 * (xy + wz), 1.0 - 2.0 * (xx + zz), 2.0 * (yz - wx)],
            [2.0 * (xz - wy), 2.0 * (yz + wx), 1.0 - 2.0 * (xx + yy)],
        ]
    }

    /// Shortest-arc angular distance in radians (`[0, π]`) between two unit
    /// quaternions using the numerically stable `4 · atan2(‖q1 − s·q2‖, ‖q1 + s·q2‖)`
    /// identity (avoids `acos(1 − ε)` precision loss near zero angle).
    pub fn angular_distance_rad(self, other: Self) -> f32 {
        let dot = f64::from(self.x) * f64::from(other.x)
            + f64::from(self.y) * f64::from(other.y)
            + f64::from(self.z) * f64::from(other.z)
            + f64::from(self.w) * f64::from(other.w);
        let sign = if dot < 0.0 { -1.0 } else { 1.0 };
        let (dx, dy, dz, dw) = (
            f64::from(self.x) - sign * f64::from(other.x),
            f64::from(self.y) - sign * f64::from(other.y),
            f64::from(self.z) - sign * f64::from(other.z),
            f64::from(self.w) - sign * f64::from(other.w),
        );
        let (sx, sy, sz, sw) = (
            f64::from(self.x) + sign * f64::from(other.x),
            f64::from(self.y) + sign * f64::from(other.y),
            f64::from(self.z) + sign * f64::from(other.z),
            f64::from(self.w) + sign * f64::from(other.w),
        );
        let diff_norm = (dx * dx + dy * dy + dz * dz + dw * dw).sqrt();
        let sum_norm = (sx * sx + sy * sy + sz * sz + sw * sw).sqrt();
        (4.0 * diff_norm.atan2(sum_norm)) as f32
    }

    /// Shortest-arc spherical linear interpolation (SLERP) with smooth NLERP
    /// fallback for nearly identical orientations.
    pub fn slerp(self, other: Self, alpha: InterpolationAlpha) -> Self {
        let t = alpha.get();
        if t == 0.0 {
            return self;
        }
        if t == 1.0 {
            return other;
        }
        let mut dot = f64::from(self.x) * f64::from(other.x)
            + f64::from(self.y) * f64::from(other.y)
            + f64::from(self.z) * f64::from(other.z)
            + f64::from(self.w) * f64::from(other.w);
        let (ox, oy, oz, ow) = if dot < 0.0 {
            dot = -dot;
            (-other.x, -other.y, -other.z, -other.w)
        } else {
            (other.x, other.y, other.z, other.w)
        };
        let t64 = f64::from(t);
        let (w0, w1) = if dot > 0.9995 {
            (1.0 - t64, t64)
        } else {
            let theta = dot.clamp(-1.0, 1.0).acos();
            let sin_theta = theta.sin();
            (
                ((1.0 - t64) * theta).sin() / sin_theta,
                (t64 * theta).sin() / sin_theta,
            )
        };
        let rx = w0 * f64::from(self.x) + w1 * f64::from(ox);
        let ry = w0 * f64::from(self.y) + w1 * f64::from(oy);
        let rz = w0 * f64::from(self.z) + w1 * f64::from(oz);
        let rw = w0 * f64::from(self.w) + w1 * f64::from(ow);
        let inv = 1.0 / (rx * rx + ry * ry + rz * rz + rw * rw).sqrt();
        Self {
            x: (rx * inv) as f32,
            y: (ry * inv) as f32,
            z: (rz * inv) as f32,
            w: (rw * inv) as f32,
        }
    }
}

/// Decomposed 3D affine TRS transform (`T · R · S`) using `fn64_render_ir::Vec3`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Transform3D {
    pub translation: Vec3,
    pub rotation: Quat,
    pub scale: Vec3,
}

impl Default for Transform3D {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl Transform3D {
    pub const IDENTITY: Self = Self {
        translation: Vec3::new(0.0, 0.0, 0.0),
        rotation: Quat::IDENTITY,
        scale: Vec3::new(1.0, 1.0, 1.0),
    };

    /// Compose `T · R · S` into a row-major [`Mat4`] (`Mat4::transform_point`).
    pub fn to_mat4(self) -> Mat4 {
        let r = self.rotation.to_rotation_matrix();
        let sx = self.scale.x;
        let sy = self.scale.y;
        let sz = self.scale.z;
        Mat4::from_rows([
            Vec4::new(r[0][0] * sx, r[0][1] * sy, r[0][2] * sz, self.translation.x),
            Vec4::new(r[1][0] * sx, r[1][1] * sy, r[1][2] * sz, self.translation.y),
            Vec4::new(r[2][0] * sx, r[2][1] * sy, r[2][2] * sz, self.translation.z),
            Vec4::new(0.0, 0.0, 0.0, 1.0),
        ])
    }

    /// Decompose a row-major affine [`Mat4`] (`T · R · S`) into translation,
    /// unit rotation quaternion, and signed scale (preserving negative-determinant
    /// mirrored animations on `scale.x` so `R` stays proper right-handed `SO(3)`).
    pub fn from_mat4(m: Mat4) -> Result<Self, InterpolationError> {
        validate_mat4_finite(m)?;
        let bottom = [m.rows[3].x, m.rows[3].y, m.rows[3].z, m.rows[3].w];
        if bottom[0].abs() > 1e-4
            || bottom[1].abs() > 1e-4
            || bottom[2].abs() > 1e-4
            || (bottom[3] - 1.0).abs() > 1e-4
        {
            return Err(InterpolationError::NonAffineMatrix { bottom_row: bottom });
        }
        let translation = Vec3::new(m.rows[0].w, m.rows[1].w, m.rows[2].w);
        let c0 = Vec3::new(m.rows[0].x, m.rows[1].x, m.rows[2].x);
        let c1 = Vec3::new(m.rows[0].y, m.rows[1].y, m.rows[2].y);
        let c2 = Vec3::new(m.rows[0].z, m.rows[1].z, m.rows[2].z);

        let mut sx = vec3_len(c0);
        let sy = vec3_len(c1);
        let sz = vec3_len(c2);
        const MIN_SCALE: f32 = 1e-6;
        if sx < MIN_SCALE || sy < MIN_SCALE || sz < MIN_SCALE {
            return Err(InterpolationError::SingularMatrix);
        }

        let mut r0 = c0.scale(1.0 / sx);
        let r1 = c1.scale(1.0 / sy);
        let r2 = c2.scale(1.0 / sz);

        // Allow minor quantization drift from N64 S15.16 fixed-point matrices
        // while still rejecting genuinely sheared matrices loudly. Minor shear
        // below 1e-2 (~0.57 deg) is orthonormalized via Gram-Schmidt on
        // in-between sub-frames; endpoints alpha=0 and alpha=1 stay bit-exact.
        const ORTHO_TOLERANCE: f32 = 1e-2;
        let max_dot = r0.dot(r1).abs().max(r1.dot(r2).abs()).max(r2.dot(r0).abs());
        if max_dot > ORTHO_TOLERANCE {
            return Err(InterpolationError::ShearedMatrix { max_dot });
        }

        // Preserve reflection parity on `scale.x` so the extracted rotation
        // matrix always has det(R) = +1 (valid SO(3) for quaternion conversion).
        let det = r0.dot(vec3_cross(r1, r2));
        if det < 0.0 {
            sx = -sx;
            r0 = r0.scale(-1.0);
        }

        // Gram-Schmidt polish removes residual S15.16 fixed-point drift.
        let g0 = normalize_vec3(r0).ok_or(InterpolationError::SingularMatrix)?;
        let g1_raw = r1.sub(g0.scale(r1.dot(g0)));
        let g1 = normalize_vec3(g1_raw).ok_or(InterpolationError::SingularMatrix)?;
        let g2 = vec3_cross(g0, g1);

        let rot_mat = [[g0.x, g1.x, g2.x], [g0.y, g1.y, g2.y], [g0.z, g1.z, g2.z]];
        let rotation = Quat::from_rotation_matrix(rot_mat)?;
        Ok(Self {
            translation,
            rotation,
            scale: Vec3::new(sx, sy, sz),
        })
    }

    /// Interpolate translation linearly, rotation via shortest-arc SLERP, and
    /// scale linearly.
    pub fn interpolate(self, other: Self, alpha: InterpolationAlpha) -> Self {
        let t = alpha.get();
        if t == 0.0 {
            return self;
        }
        if t == 1.0 {
            return other;
        }
        Self {
            translation: vec3_lerp(self.translation, other.translation, t),
            rotation: self.rotation.slerp(other.rotation, alpha),
            scale: vec3_lerp(self.scale, other.scale, t),
        }
    }
}

/// Discontinuity thresholds preventing cross-room camera cuts, entity teleports,
/// or HUD menu swaps from smearing across the screen during 60/120 Hz
/// interpolation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TransformInterpolationPolicy {
    pub max_camera_translation_step: f32,
    pub max_camera_rotation_step_rad: f32,
    pub max_model_translation_step: f32,
    pub max_model_rotation_step_rad: f32,
    pub max_scale_ratio: f32,
    pub max_hud_translation_step_px: f32,
    pub max_hud_rotation_step_rad: f32,
    /// When true, view/model matrices that contain shear or non-affine terms
    /// fall back to finite element-wise interpolation (still enforcing the
    /// column-3 translation jump check) instead of failing TRS decomposition.
    /// When false, non-TRS matrices return an error.
    pub allow_non_trs_matrix_lerp: bool,
}

impl TransformInterpolationPolicy {
    pub fn validate(&self) -> Result<(), InterpolationError> {
        let non_neg = [
            (
                "max_camera_translation_step",
                self.max_camera_translation_step,
            ),
            (
                "max_camera_rotation_step_rad",
                self.max_camera_rotation_step_rad,
            ),
            (
                "max_model_translation_step",
                self.max_model_translation_step,
            ),
            (
                "max_model_rotation_step_rad",
                self.max_model_rotation_step_rad,
            ),
            (
                "max_hud_translation_step_px",
                self.max_hud_translation_step_px,
            ),
            ("max_hud_rotation_step_rad", self.max_hud_rotation_step_rad),
        ];
        for (field, value) in non_neg {
            if !value.is_finite() || value < 0.0 {
                return Err(InterpolationError::InvalidPolicyThreshold { field, value });
            }
        }
        if !self.max_scale_ratio.is_finite() || self.max_scale_ratio < 1.0 {
            return Err(InterpolationError::InvalidPolicyThreshold {
                field: "max_scale_ratio",
                value: self.max_scale_ratio,
            });
        }
        Ok(())
    }
}

impl Default for TransformInterpolationPolicy {
    fn default() -> Self {
        Self {
            max_camera_translation_step: 500.0,
            max_camera_rotation_step_rad: std::f32::consts::FRAC_PI_2,
            max_model_translation_step: 500.0,
            max_model_rotation_step_rad: 2.0 * std::f32::consts::FRAC_PI_3,
            max_scale_ratio: 4.0,
            max_hud_translation_step_px: 120.0,
            max_hud_rotation_step_rad: 2.0 * std::f32::consts::FRAC_PI_3,
            allow_non_trs_matrix_lerp: true,
        }
    }
}

/// Camera view + projection state captured at one committed guest tick.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CameraTransform {
    /// World-to-camera rigid/affine view matrix (`Mat4::transform_point`).
    pub view: Mat4,
    /// Camera-to-clip projection matrix (perspective or orthographic).
    pub projection: Mat4,
    /// Explicit discontinuity hint set by the title hook on camera cuts or
    /// room/scene transitions.
    pub cut: bool,
}

impl CameraTransform {
    pub fn identity() -> Self {
        Self {
            view: mat4_identity(),
            projection: mat4_identity(),
            cut: false,
        }
    }

    pub fn validate(&self) -> Result<(), InterpolationError> {
        validate_mat4_finite(self.view)?;
        validate_mat4_finite(self.projection)?;
        Ok(())
    }

    /// Combined `projection · view` clip-space transform.
    pub fn view_projection(&self) -> Mat4 {
        mat4_mul(self.projection, self.view)
    }

    /// Interpolate between `prev` and `curr` at `alpha`, returning `(result, snapped)`.
    ///
    /// Snaps directly to `curr` when `curr.cut` is set or when the view
    /// translation/rotation jump exceeds `policy`.
    pub fn interpolate(
        prev: &Self,
        curr: &Self,
        alpha: InterpolationAlpha,
        policy: &TransformInterpolationPolicy,
    ) -> Result<(Self, bool), InterpolationError> {
        prev.validate()?;
        curr.validate()?;
        if curr.cut {
            return Ok((*curr, true));
        }
        if alpha == InterpolationAlpha::ZERO {
            return Ok((*prev, false));
        }
        if alpha == InterpolationAlpha::ONE {
            return Ok((*curr, false));
        }

        if projection_changed_discontinuously(
            prev.projection,
            curr.projection,
            policy.max_scale_ratio,
        ) {
            return Ok((*curr, true));
        }

        let prev_trs = Transform3D::from_mat4(prev.view);
        let curr_trs = Transform3D::from_mat4(curr.view);
        match (prev_trs, curr_trs) {
            (Ok(a), Ok(b)) => {
                let dist = vec3_len(b.translation.sub(a.translation));
                let angle = a.rotation.angular_distance_rad(b.rotation);
                let parity_flipped = (a.scale.x < 0.0) != (b.scale.x < 0.0);
                if parity_flipped
                    || dist > policy.max_camera_translation_step
                    || angle > policy.max_camera_rotation_step_rad
                    || scale_ratio_exceeded(a.scale, b.scale, policy.max_scale_ratio)
                {
                    return Ok((*curr, true));
                }
                let view = a.interpolate(b, alpha).to_mat4();
                let projection =
                    mat4_lerp_components(prev.projection, curr.projection, alpha.get());
                Ok((
                    Self {
                        view,
                        projection,
                        cut: false,
                    },
                    false,
                ))
            }
            (Err(err), _) | (_, Err(err)) => {
                if !policy.allow_non_trs_matrix_lerp {
                    return Err(err);
                }
                let dist = vec3_len(mat4_translation(curr.view).sub(mat4_translation(prev.view)));
                let det_flipped = mat4_upper3x3_det_sign_flipped(prev.view, curr.view);
                if det_flipped || dist > policy.max_camera_translation_step {
                    return Ok((*curr, true));
                }
                let view = mat4_lerp_components(prev.view, curr.view, alpha.get());
                let projection =
                    mat4_lerp_components(prev.projection, curr.projection, alpha.get());
                Ok((
                    Self {
                        view,
                        projection,
                        cut: false,
                    },
                    false,
                ))
            }
        }
    }
}

/// Stable per-title entity / model-matrix slot identifier (e.g., actor RDRAM
/// address or `(actor_addr << 16) | limb_index`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EntityId(pub u64);

impl EntityId {
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

/// One model/entity transform captured from read-only guest RDRAM at a tick.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ModelTransform {
    pub id: EntityId,
    /// Model-to-world (or modelview) 4×4 matrix (`Mat4::transform_point`).
    pub matrix: Mat4,
    /// Explicit snap flag (e.g. actor respawn, teleport, pose reset).
    pub discontinuous: bool,
}

impl ModelTransform {
    pub fn validate(&self) -> Result<(), InterpolationError> {
        validate_mat4_finite(self.matrix)
    }

    /// Interpolate between `prev` and `curr`, returning `(interpolated, snapped)`.
    pub fn interpolate(
        prev: &Self,
        curr: &Self,
        alpha: InterpolationAlpha,
        policy: &TransformInterpolationPolicy,
    ) -> Result<(Self, bool), InterpolationError> {
        prev.validate()?;
        curr.validate()?;
        if curr.discontinuous {
            return Ok((*curr, true));
        }
        if alpha == InterpolationAlpha::ZERO {
            return Ok((
                Self {
                    id: curr.id,
                    matrix: prev.matrix,
                    discontinuous: false,
                },
                false,
            ));
        }
        if alpha == InterpolationAlpha::ONE {
            return Ok((*curr, false));
        }

        let prev_trs = Transform3D::from_mat4(prev.matrix);
        let curr_trs = Transform3D::from_mat4(curr.matrix);
        match (prev_trs, curr_trs) {
            (Ok(a), Ok(b)) => {
                let dist = vec3_len(b.translation.sub(a.translation));
                let angle = a.rotation.angular_distance_rad(b.rotation);
                let parity_flipped = (a.scale.x < 0.0) != (b.scale.x < 0.0);
                if parity_flipped
                    || dist > policy.max_model_translation_step
                    || angle > policy.max_model_rotation_step_rad
                    || scale_ratio_exceeded(a.scale, b.scale, policy.max_scale_ratio)
                {
                    return Ok((*curr, true));
                }
                Ok((
                    Self {
                        id: curr.id,
                        matrix: a.interpolate(b, alpha).to_mat4(),
                        discontinuous: false,
                    },
                    false,
                ))
            }
            (Err(err), _) | (_, Err(err)) => {
                if !policy.allow_non_trs_matrix_lerp {
                    return Err(err);
                }
                let dist =
                    vec3_len(mat4_translation(curr.matrix).sub(mat4_translation(prev.matrix)));
                let det_flipped = mat4_upper3x3_det_sign_flipped(prev.matrix, curr.matrix);
                if det_flipped || dist > policy.max_model_translation_step {
                    return Ok((*curr, true));
                }
                Ok((
                    Self {
                        id: curr.id,
                        matrix: mat4_lerp_components(prev.matrix, curr.matrix, alpha.get()),
                        discontinuous: false,
                    },
                    false,
                ))
            }
        }
    }
}

/// Stable per-title HUD element identifier (e.g., health bar, clock, reticle).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HudElementId(pub u64);

impl HudElementId {
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

/// One HUD element transform in guest framebuffer pixel space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HudTransform {
    pub id: HudElementId,
    /// Anchor or top-left position in guest framebuffer pixels `[x, y]`.
    pub position: [f32; 2],
    /// Positive scale `[sx, sy]` (`[1.0, 1.0]` = native size).
    pub scale: [f32; 2],
    /// 2D rotation angle in radians (interpolated along shortest angular arc).
    pub rotation_rad: f32,
    /// Presentation opacity in `0.0..=1.0`.
    pub opacity: f32,
    /// Explicit snap flag (e.g. menu transition, HUD reposition).
    pub discontinuous: bool,
}

impl HudTransform {
    pub fn validate(&self) -> Result<(), InterpolationError> {
        if !(self.position[0].is_finite() && self.position[1].is_finite()) {
            return Err(InterpolationError::NonFiniteValue {
                field: "hud.position",
            });
        }
        if !(self.scale[0].is_finite() && self.scale[1].is_finite()) {
            return Err(InterpolationError::NonFiniteValue { field: "hud.scale" });
        }
        if self.scale[0] <= 0.0 {
            return Err(InterpolationError::NonPositiveScale {
                field: "hud.scale[0]",
                value: self.scale[0],
            });
        }
        if self.scale[1] <= 0.0 {
            return Err(InterpolationError::NonPositiveScale {
                field: "hud.scale[1]",
                value: self.scale[1],
            });
        }
        if !self.rotation_rad.is_finite() {
            return Err(InterpolationError::NonFiniteValue {
                field: "hud.rotation_rad",
            });
        }
        if !self.opacity.is_finite() {
            return Err(InterpolationError::NonFiniteValue {
                field: "hud.opacity",
            });
        }
        if !(0.0..=1.0).contains(&self.opacity) {
            return Err(InterpolationError::OpacityOutOfRange {
                value: self.opacity,
            });
        }
        Ok(())
    }

    /// Interpolate between `prev` and `curr`, returning `(interpolated, snapped)`.
    pub fn interpolate(
        prev: &Self,
        curr: &Self,
        alpha: InterpolationAlpha,
        policy: &TransformInterpolationPolicy,
    ) -> Result<(Self, bool), InterpolationError> {
        prev.validate()?;
        curr.validate()?;
        if curr.discontinuous {
            return Ok((*curr, true));
        }
        let t = alpha.get();
        if t == 0.0 {
            return Ok((
                Self {
                    id: curr.id,
                    discontinuous: false,
                    ..*prev
                },
                false,
            ));
        }
        if t == 1.0 {
            return Ok((*curr, false));
        }
        let dx = curr.position[0] - prev.position[0];
        let dy = curr.position[1] - prev.position[1];
        let dist = (dx * dx + dy * dy).sqrt();
        let angle_step = shortest_angle_delta(prev.rotation_rad, curr.rotation_rad).abs();
        if dist > policy.max_hud_translation_step_px
            || angle_step > policy.max_hud_rotation_step_rad
            || axis_scale_ratio_exceeded(prev.scale[0], curr.scale[0], policy.max_scale_ratio)
            || axis_scale_ratio_exceeded(prev.scale[1], curr.scale[1], policy.max_scale_ratio)
        {
            return Ok((*curr, true));
        }
        let rot = lerp_angle_shortest_arc(prev.rotation_rad, curr.rotation_rad, t);
        Ok((
            Self {
                id: curr.id,
                position: [prev.position[0] + dx * t, prev.position[1] + dy * t],
                scale: [
                    prev.scale[0] + (curr.scale[0] - prev.scale[0]) * t,
                    prev.scale[1] + (curr.scale[1] - prev.scale[1]) * t,
                ],
                rotation_rad: rot,
                opacity: (prev.opacity + (curr.opacity - prev.opacity) * t).clamp(0.0, 1.0),
                discontinuous: false,
            },
            false,
        ))
    }
}

/// Complete camera, model, and HUD transform snapshot captured from read-only
/// guest RDRAM at one committed guest logic tick.
#[derive(Clone, Debug, PartialEq)]
pub struct GuestTransformSnapshot {
    pub tick_ordinal: u64,
    pub camera: Option<CameraTransform>,
    pub models: Vec<ModelTransform>,
    pub hud: Vec<HudTransform>,
}

impl GuestTransformSnapshot {
    pub fn validate(&self) -> Result<(), InterpolationError> {
        if let Some(cam) = &self.camera {
            cam.validate()?;
        }
        let mut seen_models = HashSet::with_capacity(self.models.len());
        for model in &self.models {
            model.validate()?;
            if !seen_models.insert(model.id) {
                return Err(InterpolationError::DuplicateEntityId { id: model.id });
            }
        }
        let mut seen_hud = HashSet::with_capacity(self.hud.len());
        for hud in &self.hud {
            hud.validate()?;
            if !seen_hud.insert(hud.id) {
                return Err(InterpolationError::DuplicateHudId { id: hud.id });
            }
        }
        Ok(())
    }
}

/// Interpolated presentation transforms for one sub-frame between guest ticks
/// `tick_ordinal - 1` and `tick_ordinal`.
#[derive(Clone, Debug, PartialEq)]
pub struct InterpolatedFrameTransforms {
    pub tick_ordinal: u64,
    pub alpha: InterpolationAlpha,
    pub target: FrameRateTarget,
    pub camera: Option<CameraTransform>,
    pub models: Vec<ModelTransform>,
    pub hud: Vec<HudTransform>,
    pub camera_snapped: bool,
    pub snapped_model_count: usize,
    pub snapped_hud_count: usize,
}

impl InterpolatedFrameTransforms {
    pub fn model(&self, id: EntityId) -> Option<&ModelTransform> {
        self.models.iter().find(|m| m.id == id)
    }

    pub fn hud_element(&self, id: HudElementId) -> Option<&HudTransform> {
        self.hud.iter().find(|h| h.id == id)
    }
}

/// Read-only per-title hook that snapshots camera, model, and HUD transforms
/// from guest RDRAM at each committed guest tick.
///
/// Strictly `Presentation`-scoped: receives `&[u8]` (immutable RDRAM) so a hook
/// can never mutate guest memory or perturb `SimulationStateDigest`.
pub trait TransformInterpolationHook: Send + Sync {
    /// Guest simulation/logic tick cadence in Hz (e.g. 20, 30, 50, or 60).
    fn guest_tick_hz(&self) -> u32;

    /// Read camera, model, and HUD transforms from read-only guest RDRAM at
    /// committed guest tick `tick_ordinal`.
    ///
    /// Return `None` during loading screens, menus, or unsupported scenes; the
    /// interpolator clears its history so returning to gameplay never smears
    /// from stale transforms.
    fn capture_transforms(&self, rdram: &[u8], tick_ordinal: u64)
        -> Option<GuestTransformSnapshot>;

    /// Optional discontinuity/cut detection thresholds for this title.
    fn policy(&self) -> TransformInterpolationPolicy {
        TransformInterpolationPolicy::default()
    }
}

/// Deterministic, double-buffered transform interpolator operating strictly on
/// presentation-side snapshots.
#[derive(Clone, Debug)]
pub struct TransformInterpolator {
    target: FrameRateTarget,
    policy: TransformInterpolationPolicy,
    scheduler: SubframeScheduler,
    prev: Option<GuestTransformSnapshot>,
    curr: Option<GuestTransformSnapshot>,
    prev_models_index: HashMap<EntityId, usize>,
    prev_hud_index: HashMap<HudElementId, usize>,
}

impl TransformInterpolator {
    pub fn try_new(
        target: FrameRateTarget,
        guest_tick_hz: u32,
        policy: TransformInterpolationPolicy,
    ) -> Result<Self, InterpolationError> {
        policy.validate()?;
        let scheduler = SubframeScheduler::try_new(target, guest_tick_hz)?;
        Ok(Self {
            target,
            policy,
            scheduler,
            prev: None,
            curr: None,
            prev_models_index: HashMap::new(),
            prev_hud_index: HashMap::new(),
        })
    }

    pub const fn target(&self) -> FrameRateTarget {
        self.target
    }

    pub const fn guest_tick_hz(&self) -> u32 {
        self.scheduler.guest_tick_hz()
    }

    /// Update [`FrameRateTarget`] live. Resets sub-frame phase cleanly and
    /// drops stale previous-tick history when switching back to `Native`.
    pub fn set_target(&mut self, target: FrameRateTarget) {
        if self.target == target {
            return;
        }
        self.target = target;
        self.scheduler = SubframeScheduler::try_new(target, self.scheduler.guest_tick_hz())
            .expect("guest_tick_hz already validated > 0");
        if !target.is_interpolated() {
            self.prev = None;
            self.prev_models_index.clear();
            self.prev_hud_index.clear();
        }
    }

    /// Clear previous/current snapshot history and phase (e.g. on scene change,
    /// menu transition, or `capture_transforms -> None`).
    pub fn reset_history(&mut self) {
        self.prev = None;
        self.curr = None;
        self.prev_models_index.clear();
        self.prev_hud_index.clear();
        self.scheduler.reset();
    }

    pub fn current_snapshot(&self) -> Option<&GuestTransformSnapshot> {
        self.curr.as_ref()
    }

    pub fn previous_snapshot(&self) -> Option<&GuestTransformSnapshot> {
        self.prev.as_ref()
    }

    /// Commit one validated guest tick snapshot and return the presentation
    /// sub-frame alphas scheduled for the interval leading into this tick.
    pub fn push_guest_tick(
        &mut self,
        snapshot: GuestTransformSnapshot,
    ) -> Result<Vec<InterpolationAlpha>, InterpolationError> {
        snapshot.validate()?;
        if let Some(curr) = &self.curr {
            if snapshot.tick_ordinal <= curr.tick_ordinal {
                return Err(InterpolationError::NonMonotonicTick {
                    previous: curr.tick_ordinal,
                    current: snapshot.tick_ordinal,
                });
            }
        }
        let next_prev = self.curr.replace(snapshot);
        self.prev_models_index.clear();
        self.prev_hud_index.clear();
        if let Some(prev_snap) = next_prev {
            for (idx, m) in prev_snap.models.iter().enumerate() {
                self.prev_models_index.insert(m.id, idx);
            }
            for (idx, h) in prev_snap.hud.iter().enumerate() {
                self.prev_hud_index.insert(h.id, idx);
            }
            self.prev = Some(prev_snap);
            Ok(self.scheduler.next_guest_tick())
        } else {
            // First captured tick has no predecessor to interpolate from: emit
            // exact alpha = 1.0 once and start sub-frame scheduling on tick 2.
            self.prev = None;
            self.scheduler.reset();
            Ok(vec![InterpolationAlpha::ONE])
        }
    }

    /// Evaluate smooth interpolated camera, model, and HUD transforms at
    /// `alpha in [0.0, 1.0]`.
    ///
    /// Returns `None` if no guest tick snapshot has been pushed yet.
    /// When `self.target == FrameRateTarget::Native` or no previous snapshot
    /// exists yet, returns the exact current guest transforms (`alpha = 1.0`,
    /// zero interpolation drift).
    pub fn evaluate(
        &self,
        alpha: InterpolationAlpha,
    ) -> Result<Option<InterpolatedFrameTransforms>, InterpolationError> {
        let Some(curr) = &self.curr else {
            return Ok(None);
        };
        if !self.target.is_interpolated() {
            return Ok(Some(InterpolatedFrameTransforms {
                tick_ordinal: curr.tick_ordinal,
                alpha: InterpolationAlpha::ONE,
                target: self.target,
                camera: curr.camera,
                models: curr.models.clone(),
                hud: curr.hud.clone(),
                camera_snapped: false,
                snapped_model_count: 0,
                snapped_hud_count: 0,
            }));
        }
        let Some(prev) = &self.prev else {
            return Ok(Some(InterpolatedFrameTransforms {
                tick_ordinal: curr.tick_ordinal,
                alpha: InterpolationAlpha::ONE,
                target: self.target,
                camera: curr.camera,
                models: curr.models.clone(),
                hud: curr.hud.clone(),
                camera_snapped: curr.camera.is_some(),
                snapped_model_count: curr.models.len(),
                snapped_hud_count: curr.hud.len(),
            }));
        };

        let (camera, camera_snapped) = match (&prev.camera, &curr.camera) {
            (Some(p), Some(c)) => {
                let (interp, snapped) = CameraTransform::interpolate(p, c, alpha, &self.policy)?;
                (Some(interp), snapped)
            }
            (None, Some(c)) => (Some(*c), true),
            (_, None) => (None, false),
        };

        let mut models = Vec::with_capacity(curr.models.len());
        let mut snapped_model_count = 0usize;
        for c in &curr.models {
            if let Some(&prev_idx) = self.prev_models_index.get(&c.id) {
                let p = &prev.models[prev_idx];
                let (interp, snapped) = ModelTransform::interpolate(p, c, alpha, &self.policy)?;
                if snapped {
                    snapped_model_count += 1;
                }
                models.push(interp);
            } else {
                // Newly spawned entity snaps cleanly instead of flying in from origin.
                snapped_model_count += 1;
                models.push(*c);
            }
        }

        let mut hud = Vec::with_capacity(curr.hud.len());
        let mut snapped_hud_count = 0usize;
        for c in &curr.hud {
            if let Some(&prev_idx) = self.prev_hud_index.get(&c.id) {
                let p = &prev.hud[prev_idx];
                let (interp, snapped) = HudTransform::interpolate(p, c, alpha, &self.policy)?;
                if snapped {
                    snapped_hud_count += 1;
                }
                hud.push(interp);
            } else {
                snapped_hud_count += 1;
                hud.push(*c);
            }
        }

        Ok(Some(InterpolatedFrameTransforms {
            tick_ordinal: curr.tick_ordinal,
            alpha,
            target: self.target,
            camera,
            models,
            hud,
            camera_snapped,
            snapped_model_count,
            snapped_hud_count,
        }))
    }

    /// Evaluate every scheduled sub-frame for the most recently committed guest
    /// tick in ascending `alpha` order.
    pub fn evaluate_subframes(
        &self,
        alphas: &[InterpolationAlpha],
    ) -> Result<Vec<InterpolatedFrameTransforms>, InterpolationError> {
        let mut out = Vec::with_capacity(alphas.len());
        for &alpha in alphas {
            if let Some(frame) = self.evaluate(alpha)? {
                out.push(frame);
            }
        }
        Ok(out)
    }
}

/// Telemetry counters for Presentation-only transform interpolation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InterpolationStats {
    pub target: FrameRateTarget,
    pub hook_installed: bool,
    pub guest_ticks_captured: u64,
    pub subframes_scheduled: u64,
    pub history_resets: u64,
    pub last_tick_ordinal: Option<u64>,
}

struct InterpolationShared {
    target: AtomicU8,
    state: Mutex<InterpolationInner>,
}

#[derive(Default)]
struct InterpolationInner {
    target: FrameRateTarget,
    hook: Option<Arc<dyn TransformInterpolationHook>>,
    interpolator: Option<TransformInterpolator>,
    last_alphas: Vec<InterpolationAlpha>,
    guest_ticks_captured: u64,
    subframes_scheduled: u64,
    history_resets: u64,
    last_tick_ordinal: Option<u64>,
}

/// Thread-safe, Presentation-only handle attached to
/// [`crate::PresentationGeometryControl`] so the shell/UI can toggle
/// [`FrameRateTarget`] and per-title hooks can capture read-only guest tick
/// transforms without touching guest RDRAM or blocking raw-DPC execution.
#[derive(Clone)]
pub struct PresentationInterpolationControl {
    shared: Arc<InterpolationShared>,
}

impl Default for PresentationInterpolationControl {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for PresentationInterpolationControl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PresentationInterpolationControl")
            .field("target", &self.frame_rate_target())
            .finish()
    }
}

impl PresentationInterpolationControl {
    pub fn new() -> Self {
        Self {
            shared: Arc::new(InterpolationShared {
                target: AtomicU8::new(FrameRateTarget::Native as u8),
                state: Mutex::new(InterpolationInner::default()),
            }),
        }
    }

    pub fn frame_rate_target(&self) -> FrameRateTarget {
        FrameRateTarget::from_u8(self.shared.target.load(Ordering::Acquire))
    }

    /// Interleaving closed here: concurrent `set_frame_rate_target` and
    /// `set_hook` calls cannot leave the lock-free `AtomicU8` mirror and
    /// `inner.interpolator.target()` out of sync because every writer mutates
    /// `inner.target`, `self.shared.target`, and `inner.interpolator` inside
    /// the same `self.shared.state` mutex critical section.
    pub fn set_frame_rate_target(&self, target: FrameRateTarget) {
        let mut inner = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if inner.target == target {
            return;
        }
        inner.target = target;
        self.shared.target.store(target as u8, Ordering::Release);
        if let Some(interp) = inner.interpolator.as_mut() {
            interp.set_target(target);
        }
        inner.last_alphas.clear();
    }

    /// Install or replace the active title's read-only
    /// [`TransformInterpolationHook`]. Passing `None` clears the hook and
    /// resets interpolation history.
    pub fn set_hook(
        &self,
        hook: Option<Arc<dyn TransformInterpolationHook>>,
    ) -> Result<(), InterpolationError> {
        let mut inner = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next_interp = match &hook {
            Some(h) => Some(TransformInterpolator::try_new(
                inner.target,
                h.guest_tick_hz(),
                h.policy(),
            )?),
            None => None,
        };
        inner.hook = hook;
        inner.interpolator = next_interp;
        inner.last_alphas.clear();
        inner.history_resets += 1;
        Ok(())
    }

    /// Reset buffered previous/current snapshots and phase (e.g. on swap count
    /// reset or scene transition).
    pub fn reset_history(&self) {
        let mut inner = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(interp) = inner.interpolator.as_mut() {
            interp.reset_history();
        }
        inner.last_alphas.clear();
        inner.history_resets += 1;
    }

    pub fn has_hook(&self) -> bool {
        let inner = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.hook.is_some()
    }

    /// Capture camera/model/HUD transforms from read-only guest RDRAM at
    /// committed guest tick `tick_ordinal` via the installed title hook.
    ///
    /// Runs `hook.capture_transforms(rdram, tick_ordinal)` strictly outside
    /// the internal mutex so a hook can never deadlock. Returns the scheduled
    /// sub-frame alphas for this tick (empty when no hook is installed or the
    /// hook paused interpolation by returning `None`).
    pub fn capture_guest_tick(
        &self,
        rdram: &[u8],
        tick_ordinal: u64,
    ) -> Result<Vec<InterpolationAlpha>, InterpolationError> {
        let hook = {
            let inner = self
                .shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.hook.clone()
        };
        let Some(hook) = hook else {
            return Ok(Vec::new());
        };
        let captured = hook.capture_transforms(rdram, tick_ordinal);
        let mut inner = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Interleaving closed here: if another thread calls `set_hook` while
        // `hook.capture_transforms` is running outside the mutex, `Arc::ptr_eq`
        // detects the swap and discards the stale capture rather than pushing
        // it into the replacement hook's interpolator.
        if !inner
            .hook
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &hook))
        {
            return Ok(Vec::new());
        }
        let Some(interp) = inner.interpolator.as_mut() else {
            return Ok(Vec::new());
        };
        match captured {
            Some(snapshot) => {
                let alphas = interp.push_guest_tick(snapshot)?;
                inner.guest_ticks_captured += 1;
                inner.subframes_scheduled += alphas.len() as u64;
                inner.last_tick_ordinal = Some(tick_ordinal);
                inner.last_alphas = alphas.clone();
                Ok(alphas)
            }
            None => {
                interp.reset_history();
                inner.last_alphas.clear();
                inner.history_resets += 1;
                Ok(Vec::new())
            }
        }
    }

    /// Evaluate the latest committed guest tick's interpolated transforms at
    /// `alpha`.
    pub fn evaluate(
        &self,
        alpha: InterpolationAlpha,
    ) -> Result<Option<InterpolatedFrameTransforms>, InterpolationError> {
        let inner = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &inner.interpolator {
            Some(interp) => interp.evaluate(alpha),
            None => Ok(None),
        }
    }

    /// Evaluate every scheduled sub-frame for the most recently captured guest
    /// tick in ascending `alpha` order.
    pub fn evaluate_last_tick_subframes(
        &self,
    ) -> Result<Vec<InterpolatedFrameTransforms>, InterpolationError> {
        let inner = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &inner.interpolator {
            Some(interp) => interp.evaluate_subframes(&inner.last_alphas),
            None => Ok(Vec::new()),
        }
    }

    pub fn stats(&self) -> InterpolationStats {
        let inner = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        InterpolationStats {
            target: self.frame_rate_target(),
            hook_installed: inner.hook.is_some(),
            guest_ticks_captured: inner.guest_ticks_captured,
            subframes_scheduled: inner.subframes_scheduled,
            history_resets: inner.history_resets,
            last_tick_ordinal: inner.last_tick_ordinal,
        }
    }
}

/// Apply a presentation-only HUD position and scale delta (`curr -> interp`)
/// to an axis-aligned `TextureRectangle` [`TriangleFixture`] (`is_rect == true`)
/// in NDC space.
///
/// Scales around the HUD element's anchor point `curr.position` (in guest
/// framebuffer pixels) and translates by `interp.position - curr.position`.
/// For `TextureRectangle` draws (`production/state.rs`), `screen_scale` is
/// `[rect_w / fb_w, rect_h / fb_h]` and `screen_offset` is the rect center in
/// full-screen NDC, so a guest-pixel center shift `(dc_x, dc_y)` maps to
/// `(+2 * dc_x / res_x, -2 * dc_y / res_y)` in NDC.
///
/// Scope: `TextureRectangle` draws are axis-aligned and carry no per-draw
/// opacity override uniform, so `rotation_rad` and `opacity` deltas are not
/// applied here (callers needing rotated or alpha-faded HUD elements must
/// apply `interp.rotation_rad` / `interp.opacity` when emitting triangles or
/// material colors). Never touches guest RDRAM or exact single-sample paths.
pub fn apply_hud_transform_delta_to_rect_fixture(
    fixture: &mut TriangleFixture,
    curr: &HudTransform,
    interp: &HudTransform,
) -> Result<(), InterpolationError> {
    if !fixture.is_rect {
        return Err(InterpolationError::FixtureKindMismatch {
            expected: "TextureRectangle (is_rect = true)",
        });
    }
    curr.validate()?;
    interp.validate()?;
    let res_x = fixture.raster_params.resolution[0];
    let res_y = fixture.raster_params.resolution[1];
    if !res_x.is_finite() || !res_y.is_finite() || res_x <= 0.0 || res_y <= 0.0 {
        return Err(InterpolationError::InvalidFixtureExtent {
            width: res_x,
            height: res_y,
        });
    }
    let sx_ratio = interp.scale[0] / curr.scale[0];
    let sy_ratio = interp.scale[1] / curr.scale[1];

    // Recover current rect center `(cx, cy)` in guest pixels from full-screen NDC
    // `screen_offset`, then scale around `curr.position` and translate to
    // `interp.position`: `c' = interp.position + (c - curr.position) * ratio`.
    let cx = (fixture.raster_params.screen_offset[0] + 1.0) * (res_x * 0.5);
    let cy = (1.0 - fixture.raster_params.screen_offset[1]) * (res_y * 0.5);
    let dc_x = (interp.position[0] - curr.position[0]) + (cx - curr.position[0]) * (sx_ratio - 1.0);
    let dc_y = (interp.position[1] - curr.position[1]) + (cy - curr.position[1]) * (sy_ratio - 1.0);

    fixture.raster_params.screen_scale[0] *= sx_ratio;
    fixture.raster_params.screen_scale[1] *= sy_ratio;
    fixture.raster_params.screen_offset[0] += (2.0 * dc_x) / res_x;
    fixture.raster_params.screen_offset[1] -= (2.0 * dc_y) / res_y;
    Ok(())
}

/// Apply a presentation-only screen-pixel offset `(dx_guest_px, dy_guest_px)`
/// to a [`TriangleFixture`]: updates RDP screen-space vertex positions for
/// `RawTriangle` draws (`!is_rect`, accounting for `screen_scale` when non-unit)
/// or full-screen NDC `screen_offset` for `TextureRectangle` draws (`is_rect`).
pub fn apply_screen_offset_to_triangle_fixture(
    fixture: &mut TriangleFixture,
    dx_guest_px: f32,
    dy_guest_px: f32,
) -> Result<(), InterpolationError> {
    if !(dx_guest_px.is_finite() && dy_guest_px.is_finite()) {
        return Err(InterpolationError::NonFiniteValue {
            field: "screen_offset",
        });
    }
    let res_x = fixture.raster_params.resolution[0];
    let res_y = fixture.raster_params.resolution[1];
    if !res_x.is_finite() || !res_y.is_finite() || res_x <= 0.0 || res_y <= 0.0 {
        return Err(InterpolationError::InvalidFixtureExtent {
            width: res_x,
            height: res_y,
        });
    }
    if fixture.is_rect {
        fixture.raster_params.screen_offset[0] += (2.0 * dx_guest_px) / res_x;
        fixture.raster_params.screen_offset[1] -= (2.0 * dy_guest_px) / res_y;
    } else {
        let sx = fixture.raster_params.screen_scale[0];
        let sy = fixture.raster_params.screen_scale[1];
        if !sx.is_finite() || !sy.is_finite() || sx.abs() <= 1e-6 || sy.abs() <= 1e-6 {
            return Err(InterpolationError::NonPositiveScale {
                field: "raster_params.screen_scale",
                value: if sx.abs() <= 1e-6 { sx } else { sy },
            });
        }
        let dx_pre_scale = dx_guest_px / sx;
        let dy_pre_scale = dy_guest_px / sy;
        for v in &mut fixture.vertices {
            v.position[0] += dx_pre_scale;
            v.position[1] += dy_pre_scale;
        }
    }
    Ok(())
}

/// Decode a 64-byte public libultra N64 S15.16 fixed-point `Mtx` struct
/// (`guMtxF2L`, N64 Programming Manual §11.3: 16 big-endian `i16` integer parts
/// followed by 16 big-endian `u16` fractional parts) from logical big-endian
/// bytes in N64 row-vector layout (`vᵀ · M`, translation in row 3).
pub fn decode_n64_mtx_row_vector(bytes: &[u8; 64]) -> Mat4 {
    let mut rows = [Vec4::default(); 4];
    for (r, row_slot) in rows.iter_mut().enumerate() {
        let mut cols = [0.0f32; 4];
        for (c, slot) in cols.iter_mut().enumerate() {
            let idx = (r * 4 + c) * 2;
            let int_part = i16::from_be_bytes([bytes[idx], bytes[idx + 1]]);
            let frac_part = u16::from_be_bytes([bytes[32 + idx], bytes[32 + idx + 1]]);
            let fixed = (i32::from(int_part) << 16) | i32::from(frac_part);
            *slot = (fixed as f32) / 65536.0;
        }
        *row_slot = Vec4::new(cols[0], cols[1], cols[2], cols[3]);
    }
    Mat4::from_rows(rows)
}

/// Decode a 64-byte public libultra N64 S15.16 fixed-point `Mtx` struct and
/// transpose it from N64 row-vector layout (`vᵀ · M`) into [`Mat4`]'s
/// column-vector transform convention (`Mat4::transform_point(v) = M · v`,
/// translation in column 3).
pub fn decode_n64_mtx_as_column_transform(bytes: &[u8; 64]) -> Mat4 {
    mat4_transpose(decode_n64_mtx_row_vector(bytes))
}

/// Read a 64-byte 8-byte-aligned N64 `Mtx` (N64 Programming Manual §11.3) from
/// raw host-swizzled RDRAM (`RdramView`) at `offset` and decode it in
/// column-vector [`Mat4`] convention.
pub fn read_n64_mtx_from_rdram(rdram: &[u8], offset: u32) -> Result<Mat4, InterpolationError> {
    let end = (offset as usize)
        .checked_add(64)
        .ok_or(InterpolationError::InvalidRdramSlice {
            offset,
            needed: 64,
            available: rdram.len(),
        })?;
    if end > rdram.len() || !rdram.len().is_multiple_of(4) || !offset.is_multiple_of(8) {
        return Err(InterpolationError::InvalidRdramSlice {
            offset,
            needed: 64,
            available: rdram.len(),
        });
    }
    let view = fn64_runtime::RdramView::from_storage(rdram);
    let mut raw = [0u8; 64];
    for (i, byte) in raw.iter_mut().enumerate() {
        *byte = view.read_u8(fn64_runtime::RdramAddr::from_offset(offset + i as u32));
    }
    Ok(decode_n64_mtx_as_column_transform(&raw))
}

/// Read a 16-float IEEE-754 big-endian 4×4 matrix from host-swizzled RDRAM
/// (`RdramView`) at `offset` (row-major `Mat4`).
pub fn read_f32_mat4_from_rdram(rdram: &[u8], offset: u32) -> Result<Mat4, InterpolationError> {
    let end = (offset as usize)
        .checked_add(64)
        .ok_or(InterpolationError::InvalidRdramSlice {
            offset,
            needed: 64,
            available: rdram.len(),
        })?;
    if end > rdram.len() || !rdram.len().is_multiple_of(4) || !offset.is_multiple_of(4) {
        return Err(InterpolationError::InvalidRdramSlice {
            offset,
            needed: 64,
            available: rdram.len(),
        });
    }
    let view = fn64_runtime::RdramView::from_storage(rdram);
    let mut rows = [Vec4::default(); 4];
    for (r, row) in rows.iter_mut().enumerate() {
        let base = offset + (r as u32) * 16;
        let x = f32::from_bits(view.read_u32(fn64_runtime::RdramAddr::from_offset(base)));
        let y = f32::from_bits(view.read_u32(fn64_runtime::RdramAddr::from_offset(base + 4)));
        let z = f32::from_bits(view.read_u32(fn64_runtime::RdramAddr::from_offset(base + 8)));
        let w = f32::from_bits(view.read_u32(fn64_runtime::RdramAddr::from_offset(base + 12)));
        *row = Vec4::new(x, y, z, w);
    }
    let mat = Mat4::from_rows(rows);
    validate_mat4_finite(mat)?;
    Ok(mat)
}

/// Standard 4×4 identity matrix.
pub const fn mat4_identity() -> Mat4 {
    Mat4::from_rows([
        Vec4::new(1.0, 0.0, 0.0, 0.0),
        Vec4::new(0.0, 1.0, 0.0, 0.0),
        Vec4::new(0.0, 0.0, 1.0, 0.0),
        Vec4::new(0.0, 0.0, 0.0, 1.0),
    ])
}

/// Transpose a 4×4 matrix.
pub const fn mat4_transpose(m: Mat4) -> Mat4 {
    Mat4::from_rows([
        Vec4::new(m.rows[0].x, m.rows[1].x, m.rows[2].x, m.rows[3].x),
        Vec4::new(m.rows[0].y, m.rows[1].y, m.rows[2].y, m.rows[3].y),
        Vec4::new(m.rows[0].z, m.rows[1].z, m.rows[2].z, m.rows[3].z),
        Vec4::new(m.rows[0].w, m.rows[1].w, m.rows[2].w, m.rows[3].w),
    ])
}

/// Matrix product `a · b` matching `Mat4::transform_point` (`(a · b) · v = a · (b · v)`).
pub fn mat4_mul(a: Mat4, b: Mat4) -> Mat4 {
    let bt = mat4_transpose(b);
    let mut rows = [Vec4::default(); 4];
    for r in 0..4 {
        let ar = a.rows[r];
        rows[r] = Vec4::new(
            vec4_dot(ar, bt.rows[0]),
            vec4_dot(ar, bt.rows[1]),
            vec4_dot(ar, bt.rows[2]),
            vec4_dot(ar, bt.rows[3]),
        );
    }
    Mat4::from_rows(rows)
}

/// Invert a 4×4 matrix using `f64` Gaussian elimination with partial pivoting.
/// Rejects singular or non-finite matrices loudly.
pub fn mat4_inverse(m: Mat4) -> Result<Mat4, InterpolationError> {
    validate_mat4_finite(m)?;
    let mut aug = [[0.0f64; 8]; 4];
    for r in 0..4 {
        aug[r][0] = f64::from(m.rows[r].x);
        aug[r][1] = f64::from(m.rows[r].y);
        aug[r][2] = f64::from(m.rows[r].z);
        aug[r][3] = f64::from(m.rows[r].w);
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
            return Err(InterpolationError::SingularMatrix);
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

    let out = Mat4::from_rows([
        Vec4::new(
            aug[0][4] as f32,
            aug[0][5] as f32,
            aug[0][6] as f32,
            aug[0][7] as f32,
        ),
        Vec4::new(
            aug[1][4] as f32,
            aug[1][5] as f32,
            aug[1][6] as f32,
            aug[1][7] as f32,
        ),
        Vec4::new(
            aug[2][4] as f32,
            aug[2][5] as f32,
            aug[2][6] as f32,
            aug[2][7] as f32,
        ),
        Vec4::new(
            aug[3][4] as f32,
            aug[3][5] as f32,
            aug[3][6] as f32,
            aug[3][7] as f32,
        ),
    ]);
    validate_mat4_finite(out)?;
    Ok(out)
}

fn validate_mat4_finite(m: Mat4) -> Result<(), InterpolationError> {
    for row in m.rows {
        if !(row.x.is_finite() && row.y.is_finite() && row.z.is_finite() && row.w.is_finite()) {
            return Err(InterpolationError::NonFiniteValue { field: "mat4" });
        }
    }
    Ok(())
}

fn mat4_lerp_components(a: Mat4, b: Mat4, t: f32) -> Mat4 {
    let lerp = |x: f32, y: f32| x + (y - x) * t;
    let mut rows = [Vec4::default(); 4];
    for r in 0..4 {
        rows[r] = Vec4::new(
            lerp(a.rows[r].x, b.rows[r].x),
            lerp(a.rows[r].y, b.rows[r].y),
            lerp(a.rows[r].z, b.rows[r].z),
            lerp(a.rows[r].w, b.rows[r].w),
        );
    }
    Mat4::from_rows(rows)
}

fn vec3_len(v: Vec3) -> f32 {
    (f64::from(v.x) * f64::from(v.x)
        + f64::from(v.y) * f64::from(v.y)
        + f64::from(v.z) * f64::from(v.z))
    .sqrt() as f32
}

fn vec3_cross(a: Vec3, b: Vec3) -> Vec3 {
    Vec3::new(
        a.y * b.z - a.z * b.y,
        a.z * b.x - a.x * b.z,
        a.x * b.y - a.y * b.x,
    )
}

fn normalize_vec3(v: Vec3) -> Option<Vec3> {
    let len = vec3_len(v);
    if !len.is_finite() || len <= 1e-6 {
        return None;
    }
    Some(v.scale(1.0 / len))
}

fn vec3_lerp(a: Vec3, b: Vec3, t: f32) -> Vec3 {
    Vec3::new(
        a.x + (b.x - a.x) * t,
        a.y + (b.y - a.y) * t,
        a.z + (b.z - a.z) * t,
    )
}

fn vec4_dot(a: Vec4, b: Vec4) -> f32 {
    a.x * b.x + a.y * b.y + a.z * b.z + a.w * b.w
}

fn axis_scale_ratio_exceeded(a: f32, b: f32, max_ratio: f32) -> bool {
    let abs_a = a.abs();
    let abs_b = b.abs();
    if abs_a <= 1e-6 || abs_b <= 1e-6 {
        return true;
    }
    let ratio = if abs_a >= abs_b {
        abs_a / abs_b
    } else {
        abs_b / abs_a
    };
    ratio > max_ratio
}

fn scale_ratio_exceeded(a: Vec3, b: Vec3, max_ratio: f32) -> bool {
    axis_scale_ratio_exceeded(a.x, b.x, max_ratio)
        || axis_scale_ratio_exceeded(a.y, b.y, max_ratio)
        || axis_scale_ratio_exceeded(a.z, b.z, max_ratio)
}

fn mat4_translation(m: Mat4) -> Vec3 {
    Vec3::new(m.rows[0].w, m.rows[1].w, m.rows[2].w)
}

fn mat4_upper3x3_det(m: Mat4) -> f32 {
    let c0 = Vec3::new(m.rows[0].x, m.rows[1].x, m.rows[2].x);
    let c1 = Vec3::new(m.rows[0].y, m.rows[1].y, m.rows[2].y);
    let c2 = Vec3::new(m.rows[0].z, m.rows[1].z, m.rows[2].z);
    c0.dot(vec3_cross(c1, c2))
}

fn mat4_upper3x3_det_sign_flipped(prev: Mat4, curr: Mat4) -> bool {
    let d0 = mat4_upper3x3_det(prev);
    let d1 = mat4_upper3x3_det(curr);
    (d0 < 0.0 && d1 > 0.0) || (d0 > 0.0 && d1 < 0.0)
}

fn projection_changed_discontinuously(prev: Mat4, curr: Mat4, max_scale_ratio: f32) -> bool {
    // Detect perspective <-> orthographic switch (bottom row z/w structure flips).
    let prev_persp = prev.rows[3].z.abs() > 1e-4;
    let curr_persp = curr.rows[3].z.abs() > 1e-4;
    if prev_persp != curr_persp {
        return true;
    }
    let prev_ortho_w = prev.rows[3].w.abs() > 1e-4;
    let curr_ortho_w = curr.rows[3].w.abs() > 1e-4;
    if prev_ortho_w != curr_ortho_w {
        return true;
    }
    // Detect large sudden FOV/zoom/sign flip on projection diagonal x/y.
    if (prev.rows[0].x.is_sign_negative() != curr.rows[0].x.is_sign_negative()
        && prev.rows[0].x.abs() > 1e-4
        && curr.rows[0].x.abs() > 1e-4)
        || (prev.rows[1].y.is_sign_negative() != curr.rows[1].y.is_sign_negative()
            && prev.rows[1].y.abs() > 1e-4
            && curr.rows[1].y.abs() > 1e-4)
    {
        return true;
    }
    axis_scale_ratio_exceeded(prev.rows[0].x, curr.rows[0].x, max_scale_ratio)
        || axis_scale_ratio_exceeded(prev.rows[1].y, curr.rows[1].y, max_scale_ratio)
}

fn shortest_angle_delta(prev: f32, curr: f32) -> f32 {
    let tau = std::f32::consts::TAU;
    let pi = std::f32::consts::PI;
    (curr - prev + pi).rem_euclid(tau) - pi
}

fn lerp_angle_shortest_arc(prev: f32, curr: f32, t: f32) -> f32 {
    let tau = std::f32::consts::TAU;
    let pi = std::f32::consts::PI;
    let delta = shortest_angle_delta(prev, curr);
    (prev + delta * t + pi).rem_euclid(tau) - pi
}

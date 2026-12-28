//! Independent pure `f64` synthetic 3D oracle for Slice 1A verification.
//!
//! Clean-room & independence contract (`docs/RENDER-PORTING.md` "One vector
//! type per port" exception for independent test oracles, and spec §5.2):
//! - Uses raw `[f64; 3]`, `[f64; 4]`, and `[[f64; 4]; 4]` exclusively.
//! - NEVER calls `interpolation::{pose, matching, cadence, Transform3D, Quat,
//!   Mat4}` or `hle::gbi` to compute expected values.
//! - Provides independent S15.16 quantization/unpacking, analytic `sin/cos`
//!   axis-angle rotations, shortest-arc `f64` SLERP, perspective projection,
//!   flat-color software rasterization with depth & coverage masks, protected
//!   HUD mask checks, cut-corridor residual checks, integer-rational cadence
//!   truth, and SHA-256 golden manifests.

use sha2::{Digest, Sha256};

pub const ORACLE_VERSION: u32 = 1;

pub type Vec3d = [f64; 3];
pub type Vec4d = [f64; 4];
pub type Mat4d = [[f64; 4]; 4];
pub type Quatd = [f64; 4]; // (x, y, z, w)

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OracleViewport {
    pub sx: f64,
    pub sy: f64,
    pub sz: f64,
    pub tx: f64,
    pub ty: f64,
    pub tz: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OracleProjectedVertex {
    pub clip: Vec4d,
    pub ndc: Vec3d,
    pub screen_x: f64,
    pub screen_y: f64,
    pub screen_z: f64,
    pub normalized_z: f64,
    pub inv_w: f64,
}

pub const fn mat4_identity_d() -> Mat4d {
    [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

pub fn mat4_transpose_d(m: Mat4d) -> Mat4d {
    let mut out = [[0.0; 4]; 4];
    for r in 0..4 {
        for c in 0..4 {
            out[r][c] = m[c][r];
        }
    }
    out
}

pub fn mat4_mul_d(a: Mat4d, b: Mat4d) -> Mat4d {
    let mut out = [[0.0; 4]; 4];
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

pub fn mat4_mul_vec4_d(m: Mat4d, v: Vec4d) -> Vec4d {
    [
        m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2] + m[0][3] * v[3],
        m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2] + m[1][3] * v[3],
        m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2] + m[2][3] * v[3],
        m[3][0] * v[0] + m[3][1] * v[1] + m[3][2] * v[2] + m[3][3] * v[3],
    ]
}

pub fn mat4_inverse_d(m: Mat4d) -> Option<Mat4d> {
    let mut aug = [[0.0f64; 8]; 4];
    for r in 0..4 {
        aug[r][..4].copy_from_slice(&m[r]);
        aug[r][4 + r] = 1.0;
    }
    for col in 0..4 {
        let mut pivot_row = col;
        let mut best = aug[col][col].abs();
        for (r, row) in aug.iter().enumerate().skip(col + 1) {
            if row[col].abs() > best {
                best = row[col].abs();
                pivot_row = r;
            }
        }
        if !best.is_finite() || best < 1e-12 {
            return None;
        }
        aug.swap(col, pivot_row);
        let inv = 1.0 / aug[col][col];
        for v in &mut aug[col] {
            *v *= inv;
        }
        for r in 0..4 {
            if r == col {
                continue;
            }
            let f = aug[r][col];
            let p = aug[col];
            for (dst, src) in aug[r].iter_mut().zip(p) {
                *dst -= f * src;
            }
        }
    }
    let mut out = [[0.0; 4]; 4];
    for r in 0..4 {
        out[r].copy_from_slice(&aug[r][4..8]);
    }
    Some(out)
}

/// Column-vector perspective projection with explicit X/Y focal scales (`fx`, `fy`)
/// and OpenGL/N64 clip depth `[-1, +1]` (`w = -z_eye = depth > 0`).
///
/// For `320×240` (`sx = 160, sy = 120`) and focal length `160 px`, setting
/// `fx = 1.0`, `fy = 4.0 / 3.0` produces exact `x_screen = 160 + 160 * x / d`
/// and `y_screen = 120 - 160 * y / d`.
pub fn oracle_perspective_focal_d(fx: f64, fy: f64, near: f64, far: f64) -> Mat4d {
    let nf = 1.0 / (near - far);
    [
        [fx, 0.0, 0.0, 0.0],
        [0.0, fy, 0.0, 0.0],
        [0.0, 0.0, (far + near) * nf, 2.0 * far * near * nf],
        [0.0, 0.0, -1.0, 0.0],
    ]
}

pub fn oracle_quat_from_axis_angle_d(axis: Vec3d, angle_rad: f64) -> Quatd {
    let len = (axis[0] * axis[0] + axis[1] * axis[1] + axis[2] * axis[2]).sqrt();
    let (s, c) = (angle_rad * 0.5).sin_cos();
    [axis[0] / len * s, axis[1] / len * s, axis[2] / len * s, c]
}

pub fn oracle_quat_to_rot3_d(q: Quatd) -> [[f64; 3]; 3] {
    let [x, y, z, w] = q;
    let (xx, yy, zz) = (x * x, y * y, z * z);
    let (xy, xz, yz) = (x * y, x * z, y * z);
    let (wx, wy, wz) = (w * x, w * y, w * z);
    [
        [1.0 - 2.0 * (yy + zz), 2.0 * (xy - wz), 2.0 * (xz + wy)],
        [2.0 * (xy + wz), 1.0 - 2.0 * (xx + zz), 2.0 * (yz - wx)],
        [2.0 * (xz - wy), 2.0 * (yz + wx), 1.0 - 2.0 * (xx + yy)],
    ]
}

pub fn oracle_slerp_d(q0: Quatd, q1: Quatd, alpha: f64) -> Quatd {
    let mut dot = q0[0] * q1[0] + q0[1] * q1[1] + q0[2] * q1[2] + q0[3] * q1[3];
    let q1a = if dot < 0.0 {
        dot = -dot;
        [-q1[0], -q1[1], -q1[2], -q1[3]]
    } else {
        q1
    };
    let (w0, w1) = if dot > 0.999_999_5 {
        (1.0 - alpha, alpha)
    } else {
        let theta = dot.clamp(-1.0, 1.0).acos();
        let s = theta.sin();
        (((1.0 - alpha) * theta).sin() / s, (alpha * theta).sin() / s)
    };
    let r = [
        w0 * q0[0] + w1 * q1a[0],
        w0 * q0[1] + w1 * q1a[1],
        w0 * q0[2] + w1 * q1a[2],
        w0 * q0[3] + w1 * q1a[3],
    ];
    let inv = 1.0 / (r[0] * r[0] + r[1] * r[1] + r[2] * r[2] + r[3] * r[3]).sqrt();
    [r[0] * inv, r[1] * inv, r[2] * inv, r[3] * inv]
}

pub fn oracle_compose_trs_d(translation: Vec3d, rotation: Quatd, scale: Vec3d) -> Mat4d {
    let r = oracle_quat_to_rot3_d(rotation);
    [
        [r[0][0] * scale[0], r[0][1] * scale[1], r[0][2] * scale[2], translation[0]],
        [r[1][0] * scale[0], r[1][1] * scale[1], r[1][2] * scale[2], translation[1]],
        [r[2][0] * scale[0], r[2][1] * scale[1], r[2][2] * scale[2], translation[2]],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

/// Independent N64 S15.16 `Mtx` wire encoder (row-vector layout: transpose of
/// column-vector `m`).
pub fn oracle_encode_n64_mtx_bytes(col_mat: Mat4d) -> [u8; 64] {
    let row_mat = mat4_transpose_d(col_mat);
    let mut out = [0u8; 64];
    for (r, row) in row_mat.iter().enumerate() {
        for (c, &v) in row.iter().enumerate() {
            let fixed = (v * 65536.0).round() as i32;
            let hi = (fixed >> 16) as i16;
            let lo = (fixed & 0xffff) as u16;
            let idx = (r * 4 + c) * 2;
            out[idx..idx + 2].copy_from_slice(&hi.to_be_bytes());
            out[32 + idx..32 + idx + 2].copy_from_slice(&lo.to_be_bytes());
        }
    }
    out
}

/// Independent N64 S15.16 `Mtx` wire decoder directly into column-vector `f64`.
pub fn oracle_decode_n64_mtx_bytes_column_d(bytes: &[u8; 64]) -> Mat4d {
    let mut row_mat = [[0.0f64; 4]; 4];
    for (r, row) in row_mat.iter_mut().enumerate() {
        for (c, cell) in row.iter_mut().enumerate() {
            let idx = (r * 4 + c) * 2;
            let hi = i16::from_be_bytes([bytes[idx], bytes[idx + 1]]) as i32;
            let lo = u16::from_be_bytes([bytes[32 + idx], bytes[32 + idx + 1]]) as i32;
            let fixed = (hi << 16) | lo;
            *cell = (fixed as f64) / 65536.0;
        }
    }
    mat4_transpose_d(row_mat)
}

/// Independent analytic projection of a 3D point `p` through `mvp` and `vp`.
pub fn oracle_project_point_d(p: Vec3d, mvp: Mat4d, vp: OracleViewport) -> OracleProjectedVertex {
    let clip = mat4_mul_vec4_d(mvp, [p[0], p[1], p[2], 1.0]);
    let inv_w = 1.0 / clip[3];
    let ndc = [clip[0] * inv_w, clip[1] * inv_w, clip[2] * inv_w];
    OracleProjectedVertex {
        clip,
        ndc,
        screen_x: vp.tx + ndc[0] * vp.sx,
        screen_y: vp.ty - ndc[1] * vp.sy,
        screen_z: (vp.tz + ndc[2] * vp.sz) * 32.0,
        normalized_z: (ndc[2] + 1.0) * 0.5,
        inv_w,
    }
}

/// Independent pure `f64` flat-color software rasterizer for visual oracle
/// verification (centroid, silhouette coverage, 1-px edge band, depth order,
/// protected HUD masks, and cut-corridor residuals).
#[derive(Clone, Debug)]
pub struct OracleFramebuffer {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<[u8; 4]>,
    pub object_id: Vec<u16>,
    pub depth: Vec<f64>,
}

impl OracleFramebuffer {
    pub fn cleared(width: usize, height: usize, clear_rgba: [u8; 4]) -> Self {
        let n = width * height;
        Self {
            width,
            height,
            rgba: vec![clear_rgba; n],
            object_id: vec![0; n],
            depth: vec![f64::INFINITY; n],
        }
    }

    /// Rasterize one flat-colored triangle using pixel-center `(x + 0.5, y + 0.5)`
    /// half-space tests with standard Z-less compare.
    pub fn rasterize_triangle(
        &mut self,
        v0: OracleProjectedVertex,
        v1: OracleProjectedVertex,
        v2: OracleProjectedVertex,
        color: [u8; 4],
        object_id: u16,
    ) {
        let area = edge_fn(
            v0.screen_x,
            v0.screen_y,
            v1.screen_x,
            v1.screen_y,
            v2.screen_x,
            v2.screen_y,
        );
        if area.abs() <= 1e-12 {
            return;
        }
        let min_x = v0
            .screen_x
            .min(v1.screen_x)
            .min(v2.screen_x)
            .floor()
            .max(0.0) as usize;
        let max_x = v0
            .screen_x
            .max(v1.screen_x)
            .max(v2.screen_x)
            .ceil()
            .min(self.width as f64) as usize;
        let min_y = v0
            .screen_y
            .min(v1.screen_y)
            .min(v2.screen_y)
            .floor()
            .max(0.0) as usize;
        let max_y = v0
            .screen_y
            .max(v1.screen_y)
            .max(v2.screen_y)
            .ceil()
            .min(self.height as f64) as usize;

        for py in min_y..max_y {
            let cy = (py as f64) + 0.5;
            for px in min_x..max_x {
                let cx = (px as f64) + 0.5;
                let w0 = edge_fn(v1.screen_x, v1.screen_y, v2.screen_x, v2.screen_y, cx, cy);
                let w1 = edge_fn(v2.screen_x, v2.screen_y, v0.screen_x, v0.screen_y, cx, cy);
                let w2 = edge_fn(v0.screen_x, v0.screen_y, v1.screen_x, v1.screen_y, cx, cy);
                let inside = if area > 0.0 {
                    w0 >= -1e-9 && w1 >= -1e-9 && w2 >= -1e-9
                } else {
                    w0 <= 1e-9 && w1 <= 1e-9 && w2 <= 1e-9
                };
                if inside {
                    let b0 = w0 / area;
                    let b1 = w1 / area;
                    let b2 = w2 / area;
                    let z = b0 * v0.normalized_z + b1 * v1.normalized_z + b2 * v2.normalized_z;
                    let idx = py * self.width + px;
                    if z < self.depth[idx] {
                        self.depth[idx] = z;
                        self.rgba[idx] = color;
                        self.object_id[idx] = object_id;
                    }
                }
            }
        }
    }

    /// Paint a protected opaque HUD rectangle (bypasses Z-buffer, writes exact
    /// RGBA and marks `object_id = hud_id`).
    pub fn paint_hud_rect(
        &mut self,
        ulx: usize,
        uly: usize,
        lrx: usize,
        lry: usize,
        color: [u8; 4],
        hud_id: u16,
    ) {
        for py in uly.min(self.height)..lry.min(self.height) {
            for px in ulx.min(self.width)..lrx.min(self.width) {
                let idx = py * self.width + px;
                self.rgba[idx] = color;
                self.object_id[idx] = hud_id;
            }
        }
    }

    /// Compute pixel-center centroid of all pixels matching `target_id`.
    pub fn centroid_of_object(&self, target_id: u16) -> Option<(f64, f64, usize)> {
        let mut sx = 0.0;
        let mut sy = 0.0;
        let mut count = 0usize;
        for py in 0..self.height {
            for px in 0..self.width {
                if self.object_id[py * self.width + px] == target_id {
                    sx += (px as f64) + 0.5;
                    sy += (py as f64) + 0.5;
                    count += 1;
                }
            }
        }
        if count == 0 {
            None
        } else {
            Some((sx / (count as f64), sy / (count as f64), count))
        }
    }

    /// Compute pixel-center centroid of all pixels with exact `target_rgba`.
    pub fn centroid_of_color(&self, target_rgba: [u8; 4]) -> Option<(f64, f64, usize)> {
        let mut sx = 0.0;
        let mut sy = 0.0;
        let mut count = 0usize;
        for py in 0..self.height {
            for px in 0..self.width {
                if self.rgba[py * self.width + px] == target_rgba {
                    sx += (px as f64) + 0.5;
                    sy += (py as f64) + 0.5;
                    count += 1;
                }
            }
        }
        if count == 0 {
            None
        } else {
            Some((sx / (count as f64), sy / (count as f64), count))
        }
    }

    /// Build a boolean mask of pixels strictly inside a region (not within
    /// `band_px` Chebyshev distance of any boundary where `object_id` changes).
    pub fn interior_mask(&self, band_px: usize) -> Vec<bool> {
        let mut mask = vec![true; self.width * self.height];
        for py in 0..self.height {
            for px in 0..self.width {
                let id = self.object_id[py * self.width + px];
                let mut is_edge = false;
                let y0 = py.saturating_sub(band_px);
                let y1 = (py + band_px).min(self.height.saturating_sub(1));
                let x0 = px.saturating_sub(band_px);
                let x1 = (px + band_px).min(self.width.saturating_sub(1));
                'outer: for ny in y0..=y1 {
                    for nx in x0..=x1 {
                        if self.object_id[ny * self.width + nx] != id {
                            is_edge = true;
                            break 'outer;
                        }
                    }
                }
                mask[py * self.width + px] = !is_edge;
            }
        }
        mask
    }

    /// Dilate the non-background silhouette (`object_id != 0`) by `radius_px`.
    pub fn dilated_foreground_mask(&self, radius_px: usize) -> Vec<bool> {
        let mut mask = vec![false; self.width * self.height];
        for py in 0..self.height {
            for px in 0..self.width {
                if self.object_id[py * self.width + px] != 0 {
                    let y0 = py.saturating_sub(radius_px);
                    let y1 = (py + radius_px).min(self.height.saturating_sub(1));
                    let x0 = px.saturating_sub(radius_px);
                    let x1 = (px + radius_px).min(self.width.saturating_sub(1));
                    for ny in y0..=y1 {
                        for nx in x0..=x1 {
                            mask[ny * self.width + nx] = true;
                        }
                    }
                }
            }
        }
        mask
    }

    /// Compare candidate RGBA image against this truth framebuffer:
    /// - Exact flat interior color outside a 1-pixel edge band.
    /// - Zero foreground coverage outside the 1-pixel dilated truth mask.
    pub fn verify_candidate_against_truth(
        &self,
        candidate_rgba: &[[u8; 4]],
        clear_rgba: [u8; 4],
    ) -> Result<(), String> {
        if candidate_rgba.len() != self.rgba.len() {
            return Err(format!(
                "framebuffer size mismatch: candidate {} vs truth {}",
                candidate_rgba.len(),
                self.rgba.len()
            ));
        }
        let interior = self.interior_mask(1);
        let dilated = self.dilated_foreground_mask(1);
        for (idx, (&cand, &truth)) in candidate_rgba.iter().zip(self.rgba.iter()).enumerate() {
            if interior[idx] && cand != truth {
                let x = idx % self.width;
                let y = idx / self.width;
                return Err(format!(
                    "interior mismatch at ({x}, {y}): candidate {cand:?} != truth {truth:?}"
                ));
            }
            if !dilated[idx] && cand != clear_rgba {
                let x = idx % self.width;
                let y = idx / self.width;
                return Err(format!(
                    "unexpected coverage outside dilated truth mask at ({x}, {y}): {cand:?}"
                ));
            }
        }
        Ok(())
    }

    /// Verify zero byte differences under a protected HUD coverage mask.
    pub fn verify_protected_mask(
        candidate_rgba: &[[u8; 4]],
        curr_rgba: &[[u8; 4]],
        protected_mask: &[bool],
    ) -> Result<(), String> {
        for (idx, &is_protected) in protected_mask.iter().enumerate() {
            if is_protected && candidate_rgba[idx] != curr_rgba[idx] {
                return Err(format!(
                    "protected HUD pixel {idx} diverged: candidate {:?} != curr {:?}",
                    candidate_rgba[idx], curr_rgba[idx]
                ));
            }
        }
        Ok(())
    }

    /// Count residual pixels outside `curr`'s expected silhouettes (e.g. ghost
    /// pixels smearing across the empty corridor between old and new poses at a
    /// camera cut).
    pub fn count_cut_corridor_residuals(
        candidate_rgba: &[[u8; 4]],
        curr_truth: &Self,
        clear_rgba: [u8; 4],
    ) -> usize {
        let allowed = curr_truth.dilated_foreground_mask(0);
        candidate_rgba
            .iter()
            .enumerate()
            .filter(|&(idx, &px)| !allowed[idx] && px != clear_rgba)
            .count()
    }

    /// Portable SHA-256 digest of flat-color interior pixels outside a 1-px edge
    /// band, pinned in golden oracle manifests.
    pub fn interior_sha256_hex(&self) -> String {
        let interior = self.interior_mask(1);
        let mut hasher = Sha256::new();
        hasher.update((self.width as u32).to_le_bytes());
        hasher.update((self.height as u32).to_le_bytes());
        for (idx, &px) in self.rgba.iter().enumerate() {
            if interior[idx] {
                hasher.update((idx as u32).to_le_bytes());
                hasher.update(px);
            }
        }
        let digest = hasher.finalize();
        let mut out = String::with_capacity(64);
        for b in digest {
            out.push_str(&format!("{b:02x}"));
        }
        out
    }
}

/// Golden manifest pinning script version, oracle version, seed, dimensions,
/// canonical vertex table hash, and portable flat-color interior hash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OracleManifest {
    pub script_version: u32,
    pub oracle_version: u32,
    pub seed: u64,
    pub width: u16,
    pub height: u16,
    pub canonical_vertices_sha256: String,
    pub interior_sha256: String,
}

impl OracleManifest {
    pub fn compute(
        script_version: u32,
        seed: u64,
        width: u16,
        height: u16,
        canonical_vertices: &[[i16; 3]],
        fb: &OracleFramebuffer,
    ) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(script_version.to_le_bytes());
        hasher.update(ORACLE_VERSION.to_le_bytes());
        hasher.update(seed.to_le_bytes());
        for v in canonical_vertices {
            for c in v {
                hasher.update(c.to_le_bytes());
            }
        }
        let digest = hasher.finalize();
        let mut v_hex = String::with_capacity(64);
        for b in digest {
            v_hex.push_str(&format!("{b:02x}"));
        }
        Self {
            script_version,
            oracle_version: ORACLE_VERSION,
            seed,
            width,
            height,
            canonical_vertices_sha256: v_hex,
            interior_sha256: fb.interior_sha256_hex(),
        }
    }
}

/// Independent integer-rational phase oracle for `intervals` consecutive source
/// intervals at `(host_hz, source_hz)`. Returns `(slot_index, num, den)` in
/// exact integer arithmetic without calling `SubframeScheduler` or
/// `HostPhasePacer`.
pub fn oracle_integer_rational_slots(
    host_hz: u64,
    source_hz: u64,
    intervals: u64,
) -> Vec<(u64, u64, u64)> {
    let mut out = Vec::new();
    if host_hz <= source_hz {
        for i in 0..intervals {
            out.push((i, 1, 1));
        }
        return out;
    }
    let mut phase = source_hz;
    let mut slot = 0u64;
    for _ in 0..intervals {
        while phase <= host_hz {
            let g = gcd_u64(phase, host_hz);
            out.push((slot, phase / g, host_hz / g));
            slot += 1;
            phase += source_hz;
        }
        phase -= host_hz;
    }
    out
}

fn edge_fn(ax: f64, ay: f64, bx: f64, by: f64, px: f64, py: f64) -> f64 {
    (bx - ax) * (py - ay) - (by - ay) * (px - ax)
}

fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

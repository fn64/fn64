//! Deterministic synthetic 3D scene scripts and F3DEX2 GBI display-list builder
//! for Slice 1A verification.
//!
//! Covers fixed seeds `0, 1, 17, 65537` and all discriminating fixtures from
//! §5.2:
//! - Perspective translation midpoint (`(-1, 4) -> (1, 8)`: 160 px true vs 150 px LERP).
//! - Rotating radius-1 arm (`0° -> 60°` at depth `4`: 40 px radius vs 34.641 px LERP).
//! - Camera-only yaw, translated camera + rotating object, orbit segment,
//!   asymmetric triangles, partially occluded markers at distinct depths, and
//!   changing opaque HUD overlay suffix.

use std::sync::Arc;

use fn64_render_ir::{Mat4, Vec4};
use fn64_runtime::{RdramAddr, RdramViewMut};

use crate::hle::KnownGraphicsUcode;
use crate::{ImageFormat, PixelSize};

use super::oracle::{
    mat4_identity_d, mat4_inverse_d, mat4_mul_d, oracle_compose_trs_d,
    oracle_decode_n64_mtx_bytes_column_d, oracle_encode_n64_mtx_bytes,
    oracle_perspective_focal_d, oracle_project_point_d, oracle_quat_from_axis_angle_d,
    oracle_slerp_d, Mat4d, OracleFramebuffer, OracleProjectedVertex, OracleViewport, Quatd, Vec3d,
};
use crate::interpolation::scene::{
    CameraKey, CapturedDrawRecord, DepthRegime, DrawSurfaceFlags, DrawTransformId, FramePassFlags,
    FrameSnapshot, LocalVertex, MatrixStackRole, OverlayRevision, ProjectionKind, RawS15_16Matrix,
    RetraceOrdinal, SceneEpoch, ScissorRect, TaskSeq, TransformFactorization, TriangleWinding,
    ViewId, ViewportBounds,
};
use crate::interpolation::{ViStandard, ViSwapCount};

pub const SCENE_FORMAT_VERSION: u32 = 1;
pub const ORACLE_SEEDS: [u64; 4] = [0, 1, 17, 65537];

/// Declarative pose endpoint (world-space camera or local object TRS).
#[derive(Clone, Copy, Debug)]
pub struct ScriptPose {
    pub translation: Vec3d,
    pub rotation: Quatd,
    pub scale: Vec3d,
}

impl ScriptPose {
    pub const fn identity() -> Self {
        Self {
            translation: [0.0, 0.0, 0.0],
            rotation: [0.0, 0.0, 0.0, 1.0],
            scale: [1.0, 1.0, 1.0],
        }
    }

    pub fn to_mat4_d(self) -> Mat4d {
        oracle_compose_trs_d(self.translation, self.rotation, self.scale)
    }

    pub fn interpolate_d(self, other: Self, alpha: f64) -> Self {
        Self {
            translation: [
                self.translation[0] + (other.translation[0] - self.translation[0]) * alpha,
                self.translation[1] + (other.translation[1] - self.translation[1]) * alpha,
                self.translation[2] + (other.translation[2] - self.translation[2]) * alpha,
            ],
            rotation: oracle_slerp_d(self.rotation, other.rotation, alpha),
            scale: [
                self.scale[0] + (other.scale[0] - self.scale[0]) * alpha,
                self.scale[1] + (other.scale[1] - self.scale[1]) * alpha,
                self.scale[2] + (other.scale[2] - self.scale[2]) * alpha,
            ],
        }
    }
}

/// Declarative 3D rigid mesh object in a synthetic scene script.
#[derive(Clone, Debug)]
pub struct ScriptObject {
    pub object_id: u16,
    pub call_site_hash: u64,
    pub material_hash: u64,
    pub color_rgba: [u8; 4],
    pub local_vertices: Vec<LocalVertex>,
    pub local_triangles: Vec<[u16; 3]>,
    pub prev_pose: ScriptPose,
    pub curr_pose: ScriptPose,
}

/// Declarative two-endpoint synthetic 3D scene script.
#[derive(Clone, Debug)]
pub struct SyntheticSceneScript {
    pub name: &'static str,
    pub seed: u64,
    pub width: u16,
    pub height: u16,
    pub projection_d: Mat4d,
    pub viewport: ViewportBounds,
    pub prev_camera_pose: ScriptPose,
    pub curr_camera_pose: ScriptPose,
    pub objects: Vec<ScriptObject>,
    pub hud_prev_rect: Option<(usize, usize, usize, usize, [u8; 4])>,
    pub hud_curr_rect: Option<(usize, usize, usize, usize, [u8; 4])>,
    pub clear_rgba: [u8; 4],
}

impl SyntheticSceneScript {
    pub fn oracle_viewport(&self) -> OracleViewport {
        OracleViewport {
            sx: self.viewport.sx_f64(),
            sy: self.viewport.sy_f64(),
            sz: self.viewport.sz_f64(),
            tx: self.viewport.tx_f64(),
            ty: self.viewport.ty_f64(),
            tz: self.viewport.tz_f64(),
        }
    }

    /// Evaluate independent `f64` oracle projected vertices for every object at
    /// `alpha in [0, 1]`.
    pub fn oracle_project_all(&self, alpha: f64) -> Vec<Vec<OracleProjectedVertex>> {
        let cam_pose = self.prev_camera_pose.interpolate_d(self.curr_camera_pose, alpha);
        let view_d = mat4_inverse_d(cam_pose.to_mat4_d()).expect("invertible camera pose");
        let vp = self.oracle_viewport();
        self.objects
            .iter()
            .map(|obj| {
                let model_pose = obj.prev_pose.interpolate_d(obj.curr_pose, alpha);
                let mvp = mat4_mul_d(self.projection_d, mat4_mul_d(view_d, model_pose.to_mat4_d()));
                obj.local_vertices
                    .iter()
                    .map(|v| {
                        oracle_project_point_d(
                            [
                                f64::from(v.position[0]),
                                f64::from(v.position[1]),
                                f64::from(v.position[2]),
                            ],
                            mvp,
                            vp,
                        )
                    })
                    .collect()
            })
            .collect()
    }

    /// Render the independent `f64` oracle framebuffer at `alpha` (with current
    /// HUD overlay when `use_curr_hud` is true).
    pub fn oracle_render_framebuffer(&self, alpha: f64, use_curr_hud: bool) -> OracleFramebuffer {
        let mut fb = OracleFramebuffer::cleared(
            usize::from(self.width),
            usize::from(self.height),
            self.clear_rgba,
        );
        let projected_objs = self.oracle_project_all(alpha);
        for (obj, verts) in self.objects.iter().zip(projected_objs.iter()) {
            for &[i0, i1, i2] in &obj.local_triangles {
                fb.rasterize_triangle(
                    verts[usize::from(i0)],
                    verts[usize::from(i1)],
                    verts[usize::from(i2)],
                    obj.color_rgba,
                    obj.object_id,
                );
            }
        }
        let hud = if use_curr_hud {
            self.hud_curr_rect
        } else {
            self.hud_prev_rect
        };
        if let Some((ulx, uly, lrx, lry, color)) = hud {
            fb.paint_hud_rect(ulx, uly, lrx, lry, color, 0xffff);
        }
        fb
    }

    /// Build a `(prev, curr)` pair of planner [`FrameSnapshot`]s using exact
    /// S15.16-quantized N64 matrices (matching what real F3DEX2 lowering reads).
    pub fn build_snapshot_pair(
        &self,
        retrace_prev: u64,
        retrace_curr: u64,
        ts_prev_ns: u64,
        ts_curr_ns: u64,
        quantize_s15_16: bool,
    ) -> (Arc<FrameSnapshot>, Arc<FrameSnapshot>) {
        let prev = self.build_snapshot_at_endpoint(
            false,
            TaskSeq::new(1),
            RetraceOrdinal::new(retrace_prev),
            ts_prev_ns,
            ViSwapCount::new(1),
            OverlayRevision::new(1),
            0x0010_0000,
            quantize_s15_16,
        );
        let curr = self.build_snapshot_at_endpoint(
            true,
            TaskSeq::new(2),
            RetraceOrdinal::new(retrace_curr),
            ts_curr_ns,
            ViSwapCount::new(2),
            OverlayRevision::new(2),
            0x0014_0000, // rotating physical color buffer!
            quantize_s15_16,
        );
        (Arc::new(prev), Arc::new(curr))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn build_snapshot_at_endpoint(
        &self,
        is_curr: bool,
        task_seq: TaskSeq,
        retrace_ordinal: RetraceOrdinal,
        emulated_timestamp_ns: u64,
        vi_swap_count: ViSwapCount,
        overlay_rev: OverlayRevision,
        physical_color_addr: u32,
        quantize_s15_16: bool,
    ) -> FrameSnapshot {
        let proj_d = maybe_quantize(self.projection_d, quantize_s15_16);
        let cam_pose = if is_curr {
            self.curr_camera_pose
        } else {
            self.prev_camera_pose
        };
        let view_d = maybe_quantize(
            mat4_inverse_d(cam_pose.to_mat4_d()).expect("invertible camera pose"),
            quantize_s15_16,
        );
        let proj_ir = mat4d_to_ir(proj_d);
        let view_ir = mat4d_to_ir(view_d);

        let mut draws = Vec::with_capacity(self.objects.len() + 1);
        for (idx, obj) in self.objects.iter().enumerate() {
            let model_pose = if is_curr {
                obj.curr_pose
            } else {
                obj.prev_pose
            };
            let model_d = maybe_quantize(model_pose.to_mat4_d(), quantize_s15_16);
            let model_ir = mat4d_to_ir(model_d);
            let mvp_ir = mat4d_to_ir(mat4_mul_d(proj_d, mat4_mul_d(view_d, model_d)));
            let id = DrawTransformId::from_geometry(
                obj.call_site_hash,
                MatrixStackRole::ModelFromView,
                &obj.local_vertices,
                &obj.local_triangles,
                TriangleWinding::Ccw,
                obj.material_hash,
                1,
            );
            draws.push(CapturedDrawRecord {
                id,
                draw_order: idx as u32,
                parent_id: None,
                transform: TransformFactorization::Separated {
                    projection: proj_ir,
                    view: view_ir,
                    model: model_ir,
                    captured_mvp: Some(mvp_ir),
                },
                raw_matrix_bits: Some(RawS15_16Matrix::from_column_mat4(model_ir)),
                local_vertices: obj.local_vertices.clone(),
                local_triangles: obj.local_triangles.clone(),
                surface: DrawSurfaceFlags::v1_safe_opaque(),
                is_protected_overlay: false,
            });
        }

        let has_hud = if is_curr {
            self.hud_curr_rect.is_some()
        } else {
            self.hud_prev_rect.is_some()
        };
        if has_hud {
            let hud_id = DrawTransformId::from_geometry(
                0xdead_beef_0000_0001,
                MatrixStackRole::OrthographicOverlay,
                &[],
                &[],
                TriangleWinding::DoubleSided,
                0xfeed_face,
                1,
            );
            draws.push(CapturedDrawRecord {
                id: hud_id,
                draw_order: self.objects.len() as u32,
                parent_id: None,
                transform: TransformFactorization::OpaqueProjective,
                raw_matrix_bits: None,
                local_vertices: Vec::new(),
                local_triangles: Vec::new(),
                surface: DrawSurfaceFlags::v1_safe_opaque(),
                is_protected_overlay: true,
            });
        }

        FrameSnapshot {
            task_seq,
            epoch: SceneEpoch::new(1),
            retrace_ordinal,
            emulated_timestamp_ns,
            vi_swap_count,
            vi_standard: ViStandard::Ntsc60,
            overlay_rev,
            camera_key: CameraKey {
                ucode_family: KnownGraphicsUcode::F3dEx2,
                view_id: ViewId::PRIMARY,
                width: self.width,
                height: self.height,
                image_format: ImageFormat::Rgba,
                pixel_size: PixelSize::Bits16,
                viewport: self.viewport,
                scissor: ScissorRect::from_pixels(0, 0, self.width, self.height),
                projection_kind: ProjectionKind::Perspective,
                depth_regime: DepthRegime::FreshClearedZBuffer {
                    clear_value: 0xfffc,
                },
                pass_clear_signature: 0x1122_3344_5566_7788,
            },
            physical_color_addr,
            camera_view: Some(view_ir),
            camera_projection: proj_ir,
            draws,
            overlay_draws_count: u32::from(has_hud),
            flags: FramePassFlags::v1_clean(),
            estimated_metadata_bytes: 4096,
        }
    }
}

/// Discriminating translation midpoint scene (§5.2):
/// Focal length 160 px, center `(160, 120)`, marker moves from `(x, d) = (-1, 4)`
/// to `(1, 8)` (encoded with integer local vertex coords scaled by `1/16` in the
/// model matrix so small symmetric quad markers have exact integer `Vtx_t`).
/// Endpoints land at `x = 120` and `x = 180` px; true 3D midpoint at `alpha = 0.5`
/// is **160.0 px**, while screen LERP gives **150.0 px**.
pub fn scene_discriminating_translation_midpoint(seed: u64) -> SyntheticSceneScript {
    let proj = oracle_perspective_focal_d(1.0, 4.0 / 3.0, 1.0, 64.0);
    // Symmetric diamond marker centered at local origin (radius 4 in local units;
    // scaled by 1/16 -> 0.25 world units -> ~10 px at depth 4, ~5 px at depth 8).
    let color = [0, 255, 0, 255];
    let verts = vec![
        LocalVertex { position: [0, 4, 0], st: [0, 0], rgba_or_normal: color },
        LocalVertex { position: [-4, 0, 0], st: [0, 0], rgba_or_normal: color },
        LocalVertex { position: [0, -4, 0], st: [0, 0], rgba_or_normal: color },
        LocalVertex { position: [4, 0, 0], st: [0, 0], rgba_or_normal: color },
    ];
    let tris = vec![[0, 1, 2], [0, 2, 3]];
    let s = 1.0 / 16.0;
    SyntheticSceneScript {
        name: "discriminating_translation_midpoint",
        seed,
        width: 320,
        height: 240,
        projection_d: proj,
        viewport: ViewportBounds::from_pixels(160, 120, 160, 120),
        prev_camera_pose: ScriptPose::identity(),
        curr_camera_pose: ScriptPose::identity(),
        objects: vec![ScriptObject {
            object_id: 1,
            call_site_hash: 0xa001 ^ seed,
            material_hash: 0xb001,
            color_rgba: color,
            local_vertices: verts,
            local_triangles: tris,
            prev_pose: ScriptPose {
                translation: [-1.0, 0.0, -4.0],
                rotation: [0.0, 0.0, 0.0, 1.0],
                scale: [s, s, s],
            },
            curr_pose: ScriptPose {
                translation: [1.0, 0.0, -8.0],
                rotation: [0.0, 0.0, 0.0, 1.0],
                scale: [s, s, s],
            },
        }],
        hud_prev_rect: Some((8, 8, 40, 24, [255, 0, 0, 255])),
        hud_curr_rect: Some((8, 8, 40, 24, [255, 255, 0, 255])),
        clear_rgba: [0, 0, 0, 255],
    }
}

/// Discriminating rotation midpoint scene (§5.2):
/// Radius-1 arm rotating `0° -> 60°` about Z at depth `4`. Projected radius
/// stays **40.0 px** at `alpha = 0.5`, whereas endpoint coordinate LERP shrinks
/// it to **34.641 px** (`40 * cos(30°)`).
pub fn scene_discriminating_rotation_arm(seed: u64) -> SyntheticSceneScript {
    let proj = oracle_perspective_focal_d(1.0, 4.0 / 3.0, 1.0, 64.0);
    let color = [0, 200, 255, 255];
    // Tip marker centered at local `(16, 0, 0)` with scale `1/16` -> radius `1.0`
    // in world space! Vertex 0 is exact tip `(16, 0, 0)` so tip radius is exact.
    let verts = vec![
        LocalVertex { position: [16, 0, 0], st: [0, 0], rgba_or_normal: color },
        LocalVertex { position: [12, 2, 0], st: [0, 0], rgba_or_normal: color },
        LocalVertex { position: [12, -2, 0], st: [0, 0], rgba_or_normal: color },
    ];
    let tris = vec![[0, 1, 2]];
    let s = 1.0 / 16.0;
    SyntheticSceneScript {
        name: "discriminating_rotation_arm",
        seed,
        width: 320,
        height: 240,
        projection_d: proj,
        viewport: ViewportBounds::from_pixels(160, 120, 160, 120),
        prev_camera_pose: ScriptPose::identity(),
        curr_camera_pose: ScriptPose::identity(),
        objects: vec![ScriptObject {
            object_id: 2,
            call_site_hash: 0xa002 ^ seed,
            material_hash: 0xb002,
            color_rgba: color,
            local_vertices: verts,
            local_triangles: tris,
            prev_pose: ScriptPose {
                translation: [0.0, 0.0, -4.0],
                rotation: oracle_quat_from_axis_angle_d([0.0, 0.0, 1.0], 0.0),
                scale: [s, s, s],
            },
            curr_pose: ScriptPose {
                translation: [0.0, 0.0, -4.0],
                rotation: oracle_quat_from_axis_angle_d([0.0, 0.0, 1.0], 60.0_f64.to_radians()),
                scale: [s, s, s],
            },
        }],
        hud_prev_rect: None,
        hud_curr_rect: None,
        clear_rgba: [0, 0, 0, 255],
    }
}

/// Camera-only yaw scene: stationary world object, camera yaws `0° -> 12°`.
pub fn scene_camera_only_yaw(seed: u64) -> SyntheticSceneScript {
    let proj = oracle_perspective_focal_d(1.0, 4.0 / 3.0, 1.0, 64.0);
    let color = [255, 128, 0, 255];
    let verts = vec![
        LocalVertex { position: [0, 8, 0], st: [0, 0], rgba_or_normal: color },
        LocalVertex { position: [-6, -5, 0], st: [0, 0], rgba_or_normal: color },
        LocalVertex { position: [9, -3, 0], st: [0, 0], rgba_or_normal: color },
    ];
    let s = 1.0 / 16.0;
    SyntheticSceneScript {
        name: "camera_only_yaw",
        seed,
        width: 320,
        height: 240,
        projection_d: proj,
        viewport: ViewportBounds::from_pixels(160, 120, 160, 120),
        prev_camera_pose: ScriptPose::identity(),
        curr_camera_pose: ScriptPose {
            translation: [0.0, 0.0, 0.0],
            rotation: oracle_quat_from_axis_angle_d([0.0, 1.0, 0.0], 12.0_f64.to_radians()),
            scale: [1.0, 1.0, 1.0],
        },
        objects: vec![ScriptObject {
            object_id: 3,
            call_site_hash: 0xa003 ^ seed,
            material_hash: 0xb003,
            color_rgba: color,
            local_vertices: verts,
            local_triangles: vec![[0, 1, 2]],
            prev_pose: ScriptPose {
                translation: [0.0, 0.0, -6.0],
                rotation: [0.0, 0.0, 0.0, 1.0],
                scale: [s, s, s],
            },
            curr_pose: ScriptPose {
                translation: [0.0, 0.0, -6.0],
                rotation: [0.0, 0.0, 0.0, 1.0],
                scale: [s, s, s],
            },
        }],
        hud_prev_rect: None,
        hud_curr_rect: None,
        clear_rgba: [0, 0, 0, 255],
    }
}

/// Translated camera + rotating object + partially occluded far marker at a
/// distinct depth (tests independent camera/model factorization and Z order).
pub fn scene_translated_camera_and_occluded_markers(seed: u64) -> SyntheticSceneScript {
    let proj = oracle_perspective_focal_d(1.0, 4.0 / 3.0, 1.0, 64.0);
    let near_color = [0, 255, 64, 255];
    let far_color = [255, 40, 40, 255];
    let s = 1.0 / 16.0;
    let near_verts = vec![
        LocalVertex { position: [0, 10, 0], st: [0, 0], rgba_or_normal: near_color },
        LocalVertex { position: [-8, -6, 0], st: [0, 0], rgba_or_normal: near_color },
        LocalVertex { position: [10, -4, 0], st: [0, 0], rgba_or_normal: near_color },
    ];
    let far_verts = vec![
        LocalVertex { position: [0, 16, 0], st: [0, 0], rgba_or_normal: far_color },
        LocalVertex { position: [-14, -12, 0], st: [0, 0], rgba_or_normal: far_color },
        LocalVertex { position: [14, -12, 0], st: [0, 0], rgba_or_normal: far_color },
    ];
    SyntheticSceneScript {
        name: "translated_camera_and_occluded_markers",
        seed,
        width: 320,
        height: 240,
        projection_d: proj,
        viewport: ViewportBounds::from_pixels(160, 120, 160, 120),
        prev_camera_pose: ScriptPose {
            translation: [0.0, 0.0, 0.0],
            rotation: [0.0, 0.0, 0.0, 1.0],
            scale: [1.0, 1.0, 1.0],
        },
        curr_camera_pose: ScriptPose {
            translation: [0.5, 0.25, 0.0],
            rotation: oracle_quat_from_axis_angle_d([0.0, 1.0, 0.0], 6.0_f64.to_radians()),
            scale: [1.0, 1.0, 1.0],
        },
        objects: vec![
            ScriptObject {
                object_id: 10,
                call_site_hash: 0xa010 ^ seed,
                material_hash: 0xb010,
                color_rgba: near_color,
                local_vertices: near_verts,
                local_triangles: vec![[0, 1, 2]],
                prev_pose: ScriptPose {
                    translation: [0.0, 0.0, -5.0],
                    rotation: oracle_quat_from_axis_angle_d([0.0, 0.0, 1.0], 0.0),
                    scale: [s, s, s],
                },
                curr_pose: ScriptPose {
                    translation: [0.25, 0.0, -5.0],
                    rotation: oracle_quat_from_axis_angle_d(
                        [0.0, 0.0, 1.0],
                        30.0_f64.to_radians(),
                    ),
                    scale: [s, s, s],
                },
            },
            ScriptObject {
                object_id: 11,
                call_site_hash: 0xa011 ^ seed,
                material_hash: 0xb011,
                color_rgba: far_color,
                local_vertices: far_verts,
                local_triangles: vec![[0, 1, 2]],
                prev_pose: ScriptPose {
                    translation: [0.0, 0.0, -9.0],
                    rotation: [0.0, 0.0, 0.0, 1.0],
                    scale: [s, s, s],
                },
                curr_pose: ScriptPose {
                    translation: [0.0, 0.0, -9.0],
                    rotation: [0.0, 0.0, 0.0, 1.0],
                    scale: [s, s, s],
                },
            },
        ],
        hud_prev_rect: Some((12, 12, 52, 28, [255, 255, 255, 255])),
        hud_curr_rect: Some((12, 12, 52, 28, [255, 0, 255, 255])),
        clear_rgba: [0, 0, 0, 255],
    }
}

/// Orbit segment: camera orbits around origin at radius 6 from `0°` to `10°`
/// using specified endpoint poses (V1 linear camera center + spherical
/// orientation; chord length ~1.046 <= 0.25 * 6.0 median depth).
pub fn scene_orbit_segment(seed: u64) -> SyntheticSceneScript {
    let proj = oracle_perspective_focal_d(1.0, 4.0 / 3.0, 1.0, 64.0);
    let color = [64, 160, 255, 255];
    let s = 1.0 / 16.0;
    let theta = 10.0_f64.to_radians();
    let r = 6.0;
    SyntheticSceneScript {
        name: "orbit_segment",
        seed,
        width: 320,
        height: 240,
        projection_d: proj,
        viewport: ViewportBounds::from_pixels(160, 120, 160, 120),
        prev_camera_pose: ScriptPose {
            translation: [0.0, 0.0, r],
            rotation: oracle_quat_from_axis_angle_d([0.0, 1.0, 0.0], 0.0),
            scale: [1.0, 1.0, 1.0],
        },
        curr_camera_pose: ScriptPose {
            translation: [r * theta.sin(), 0.0, r * theta.cos()],
            rotation: oracle_quat_from_axis_angle_d([0.0, 1.0, 0.0], theta),
            scale: [1.0, 1.0, 1.0],
        },
        objects: vec![ScriptObject {
            object_id: 20,
            call_site_hash: 0xa020 ^ seed,
            material_hash: 0xb020,
            color_rgba: color,
            local_vertices: vec![
                LocalVertex { position: [0, 10, 0], st: [0, 0], rgba_or_normal: color },
                LocalVertex { position: [-8, -8, 4], st: [0, 0], rgba_or_normal: color },
                LocalVertex { position: [8, -8, -4], st: [0, 0], rgba_or_normal: color },
            ],
            local_triangles: vec![[0, 1, 2]],
            prev_pose: ScriptPose {
                translation: [0.0, 0.0, 0.0],
                rotation: [0.0, 0.0, 0.0, 1.0],
                scale: [s, s, s],
            },
            curr_pose: ScriptPose {
                translation: [0.0, 0.0, 0.0],
                rotation: [0.0, 0.0, 0.0, 1.0],
                scale: [s, s, s],
            },
        }],
        hud_prev_rect: None,
        hud_curr_rect: None,
        clear_rgba: [0, 0, 0, 255],
    }
}

/// Deterministic F3DEX2 display list layout in RDRAM for executing any
/// [`SyntheticSceneScript`] at any `alpha in [0, 1]` through real `WgpuBackend`
/// HLE lowering & execution.
#[derive(Clone, Copy, Debug)]
pub struct SyntheticF3dex2Layout {
    pub dl_addr: u32,
    pub fb_addr: u32,
    pub z_addr: u32,
    pub vp_addr: u32,
    pub mtx_base: u32,
    pub vtx_base: u32,
}

impl Default for SyntheticF3dex2Layout {
    fn default() -> Self {
        Self {
            dl_addr: 0x0000_2000,
            fb_addr: 0x0001_0000,
            z_addr: 0x0004_0000,
            vp_addr: 0x0007_0000,
            mtx_base: 0x0007_0100,
            vtx_base: 0x0007_1000,
        }
    }
}

/// Write a real aligned big-endian F3DEX2 display list into `rdram` for `script`
/// evaluated at `alpha`, with Z-buffer clear, color clear, `G_MTX` projection
/// and pushed/popped modelview matrices, `G_MOVEMEM(VIEWPORT)`, `G_VTX`,
/// `G_TRI1`, optional opaque HUD `G_FILLRECT` suffix, `G_RDPFULLSYNC`, and
/// `G_ENDDL`.
pub fn write_synthetic_f3dex2_scene_to_rdram(
    rdram: &mut [u8],
    script: &SyntheticSceneScript,
    alpha: f64,
    use_curr_hud: bool,
    layout: SyntheticF3dex2Layout,
) {
    let mut view = RdramViewMut::from_storage(rdram);
    let w = u32::from(script.width);
    let h = u32::from(script.height);

    // 1. Write Vp_t (16 bytes: sx, sy, sz, 0, tx, ty, tz, 0).
    let vp_vals: [i16; 8] = [
        script.viewport.sx_q2,
        script.viewport.sy_q2,
        script.viewport.sz,
        0,
        script.viewport.tx_q2,
        script.viewport.ty_q2,
        script.viewport.tz,
        0,
    ];
    let mut vp_bytes = [0u8; 16];
    for (i, v) in vp_vals.iter().enumerate() {
        vp_bytes[i * 2..i * 2 + 2].copy_from_slice(&v.to_be_bytes());
    }
    view.write_logical_bytes(RdramAddr::from_offset(layout.vp_addr), &vp_bytes);

    // 2. Write Projection and View matrices (64 bytes each, 8-byte aligned).
    let proj_addr = layout.mtx_base;
    let view_addr = layout.mtx_base + 64;
    let proj_bytes = oracle_encode_n64_mtx_bytes(script.projection_d);
    view.write_logical_bytes(RdramAddr::from_offset(proj_addr), &proj_bytes);

    let cam_pose = script
        .prev_camera_pose
        .interpolate_d(script.curr_camera_pose, alpha);
    let view_d = mat4_inverse_d(cam_pose.to_mat4_d()).expect("invertible camera pose");
    let view_bytes = oracle_encode_n64_mtx_bytes(view_d);
    view.write_logical_bytes(RdramAddr::from_offset(view_addr), &view_bytes);

    // 3. Write per-object Model matrices and Vtx_t buffers.
    let mut obj_addrs = Vec::with_capacity(script.objects.len());
    let mut next_mtx = view_addr + 64;
    let mut next_vtx = layout.vtx_base;
    for obj in &script.objects {
        let model_pose = obj.prev_pose.interpolate_d(obj.curr_pose, alpha);
        let model_bytes = oracle_encode_n64_mtx_bytes(model_pose.to_mat4_d());
        view.write_logical_bytes(RdramAddr::from_offset(next_mtx), &model_bytes);

        let vtx_start = next_vtx;
        for v in &obj.local_vertices {
            let mut buf = [0u8; 16];
            buf[0..2].copy_from_slice(&v.position[0].to_be_bytes());
            buf[2..4].copy_from_slice(&v.position[1].to_be_bytes());
            buf[4..6].copy_from_slice(&v.position[2].to_be_bytes());
            buf[8..10].copy_from_slice(&v.st[0].to_be_bytes());
            buf[10..12].copy_from_slice(&v.st[1].to_be_bytes());
            buf[12..16].copy_from_slice(&v.rgba_or_normal);
            view.write_logical_bytes(RdramAddr::from_offset(next_vtx), &buf);
            next_vtx += 16;
        }
        obj_addrs.push((next_mtx, vtx_start));
        next_mtx += 64;
    }

    // 4. Assemble F3DEX2 display list words.
    let clear16 = rgba8_to_rgba5551(script.clear_rgba);
    let clear32 = (u32::from(clear16) << 16) | u32::from(clear16);
    let mut dl: Vec<(u32, u32)> = vec![
        // Clear Z-buffer via FillRectangle to max far depth (0xfffc_fffc).
        ((0xffu32 << 24) | (2 << 19) | ((w - 1) & 0x3ff), layout.z_addr),
        (0xedu32 << 24, ((w * 4) << 12) | (h * 4)),
        // F3DEX2 G_SETOTHERMODE_H: CycleType::Fill (3 << 20), sft=10, len-1=1.
        ((0xe3u32 << 24) | (10 << 8) | 1, 3u32 << 20),
        (0xf7u32 << 24, 0xfffc_fffc),
        (
            (0xf6u32 << 24) | (((w - 1) * 4) << 12) | ((h - 1) * 4),
            0,
        ),
        // Clear color buffer to clear_rgba (RGBA16).
        ((0xffu32 << 24) | (2 << 19) | ((w - 1) & 0x3ff), layout.fb_addr),
        (0xf7u32 << 24, clear32),
        (
            (0xf6u32 << 24) | (((w - 1) * 4) << 12) | ((h - 1) * 4),
            0,
        ),
        // Bind Z-image, load projection & view, viewport, geometry mode, 1-cycle shade+Z.
        (0xfeu32 << 24, layout.z_addr),
        // F3DEX2 G_MTX flags are XORed with 0x01 for PUSH (0x00=PUSH, 0x01=NOPUSH).
        ((0xdau32 << 24) | (0x04 | 0x02 | 0x01), proj_addr), // PROJ | LOAD | NOPUSH
        ((0xdau32 << 24) | (0x02 | 0x01), view_addr),        // MV | LOAD | NOPUSH
        ((0xdcu32 << 24) | (1 << 19) | 0x08, layout.vp_addr), // G_MV_VIEWPORT
        // G_GEOMETRYMODE: ZBUFFER (0x1) | SHADE (0x4) | SHADING_SMOOTH (0x20_0000)
        (0xd900_0000, 0x0020_0005),
        // G_SETCOMBINE: 1-cycle SHADE
        (
            (0xfcu32 << 24) | (15u32 << 5) | 31u32,
            (15u32 << 24) | (7u32 << 21) | (7u32 << 18) | (7u32 << 12) | (4u32 << 6) | 4u32,
        ),
        // G_SETOTHERMODE: 1-cycle, Z_CMP (0x10) | Z_UPD (0x20) | CVG_DST_FULL (2 << 8)
        ((0xefu32 << 24) | (3u32 << 4), 0x0010 | 0x0020 | (2u32 << 8)),
    ];

    for (obj, &(mtx_addr, vtx_addr)) in script.objects.iter().zip(obj_addrs.iter()) {
        // Push + multiply model matrix onto view stack (G_MTX_MODELVIEW | G_MTX_MUL | G_MTX_PUSH = 0x00).
        dl.push((0xdau32 << 24, mtx_addr));
        let n = obj.local_vertices.len() as u32;
        // F3DEX2 G_VTX: n << 12 | ((v0 + n) * 2)
        dl.push(((0x01u32 << 24) | (n << 12) | (n * 2), vtx_addr));
        for &[i0, i1, i2] in &obj.local_triangles {
            // F3DEX2 G_TRI1 (0x05): indices multiplied by 2.
            let w0 = (0x05u32 << 24)
                | ((u32::from(i0) * 2) << 16)
                | ((u32::from(i1) * 2) << 8)
                | (u32::from(i2) * 2);
            dl.push((w0, 0));
        }
        // F3DEX2 G_POPMTX (0xd8): pop 1 matrix (w1 = 64).
        dl.push(((0xd8u32 << 24) | 0x0038_0002, 64));
    }

    // Optional protected opaque HUD FillRectangle suffix.
    let hud = if use_curr_hud {
        script.hud_curr_rect
    } else {
        script.hud_prev_rect
    };
    if let Some((ulx, uly, lrx, lry, color)) = hud {
        let hud16 = rgba8_to_rgba5551(color);
        let hud32 = (u32::from(hud16) << 16) | u32::from(hud16);
        // Full G_SETOTHERMODE to CycleType::Fill with clean other_mode_l = 0.
        dl.push(((0xefu32 << 24) | (3u32 << 20), 0));
        dl.push((0xf7u32 << 24, hud32));
        let lrx_inc = (lrx.saturating_sub(1)) as u32;
        let lry_inc = (lry.saturating_sub(1)) as u32;
        dl.push((
            (0xf6u32 << 24) | ((lrx_inc * 4) << 12) | (lry_inc * 4),
            (((ulx as u32) * 4) << 12) | ((uly as u32) * 4),
        ));
    }

    dl.push((0xe9u32 << 24, 0)); // G_RDPFULLSYNC
    dl.push((0xdfu32 << 24, 0)); // F3DEX2 G_ENDDL

    let mut off = layout.dl_addr;
    for (w0, w1) in dl {
        view.write_u32(RdramAddr::from_offset(off), w0);
        view.write_u32(RdramAddr::from_offset(off + 4), w1);
        off += 8;
    }
}

pub fn rgba8_to_rgba5551(rgba: [u8; 4]) -> u16 {
    let r = u16::from(rgba[0] >> 3);
    let g = u16::from(rgba[1] >> 3);
    let b = u16::from(rgba[2] >> 3);
    let a = u16::from(rgba[3] >= 128);
    (r << 11) | (g << 6) | (b << 1) | a
}

fn maybe_quantize(m: Mat4d, quantize: bool) -> Mat4d {
    if quantize {
        let bytes = oracle_encode_n64_mtx_bytes(m);
        oracle_decode_n64_mtx_bytes_column_d(&bytes)
    } else {
        m
    }
}

pub fn mat4d_to_ir(m: Mat4d) -> Mat4 {
    Mat4::from_rows([
        Vec4::new(m[0][0] as f32, m[0][1] as f32, m[0][2] as f32, m[0][3] as f32),
        Vec4::new(m[1][0] as f32, m[1][1] as f32, m[1][2] as f32, m[1][3] as f32),
        Vec4::new(m[2][0] as f32, m[2][1] as f32, m[2][2] as f32, m[2][3] as f32),
        Vec4::new(m[3][0] as f32, m[3][1] as f32, m[3][2] as f32, m[3][3] as f32),
    ])
}

/// Helper to build a simple valid combined-MV matrix pair when testing
/// `CombinedMv` mode specifically.
pub fn identity_mat4_ir() -> Mat4 {
    mat4d_to_ir(mat4_identity_d())
}

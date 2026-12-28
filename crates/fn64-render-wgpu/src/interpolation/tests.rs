mod guards;
pub(crate) mod oracle;
pub(crate) mod scenes;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use fn64_render_ir::{Mat4, Vec3, Vec4};

use super::*;
use crate::production::PresentationGeometryControl;
use crate::state::CoverageDestination;
use crate::targets::{
    RasterVertex, ResolvedFragmentBlendParams, TriangleFixture, TriangleRasterParams,
    TriangleTargetExtent,
};
use crate::tmem::TileBindingParams;
use crate::{AlphaCompare, Color4, CombineParams, PhysicalTmemState, PrimColor};

const EPS: f32 = 1e-4;

fn approx_f32(a: f32, b: f32, tol: f32) {
    assert!(
        (a - b).abs() <= tol,
        "expected {a} ~= {b} within {tol} (diff = {})",
        (a - b).abs()
    );
}

fn approx_vec3(a: Vec3, b: Vec3, tol: f32) {
    approx_f32(a.x, b.x, tol);
    approx_f32(a.y, b.y, tol);
    approx_f32(a.z, b.z, tol);
}

fn approx_mat4(a: Mat4, b: Mat4, tol: f32) {
    for r in 0..4 {
        approx_f32(a.rows[r].x, b.rows[r].x, tol);
        approx_f32(a.rows[r].y, b.rows[r].y, tol);
        approx_f32(a.rows[r].z, b.rows[r].z, tol);
        approx_f32(a.rows[r].w, b.rows[r].w, tol);
    }
}

fn perspective_mat4(fov_y_rad: f32, aspect: f32, near: f32, far: f32) -> Mat4 {
    let f = 1.0 / (fov_y_rad * 0.5).tan();
    let nf = 1.0 / (near - far);
    Mat4::from_rows([
        Vec4::new(f / aspect, 0.0, 0.0, 0.0),
        Vec4::new(0.0, f, 0.0, 0.0),
        Vec4::new(0.0, 0.0, (far + near) * nf, 2.0 * far * near * nf),
        Vec4::new(0.0, 0.0, -1.0, 0.0),
    ])
}

fn encode_n64_mtx_row_vector(m: Mat4) -> [u8; 64] {
    let mut out = [0u8; 64];
    for (r, row) in m.rows.iter().enumerate() {
        let cols = [row.x, row.y, row.z, row.w];
        for (c, v) in cols.into_iter().enumerate() {
            let fixed = (v * 65536.0).round() as i32;
            let int_part = (fixed >> 16) as i16;
            let frac_part = (fixed & 0xFFFF) as u16;
            let idx = (r * 4 + c) * 2;
            out[idx..idx + 2].copy_from_slice(&int_part.to_be_bytes());
            out[32 + idx..32 + idx + 2].copy_from_slice(&frac_part.to_be_bytes());
        }
    }
    out
}

#[test]
fn frame_rate_target_defaults_and_integer_ratio_subframes() {
    assert_eq!(FrameRateTarget::default(), FrameRateTarget::Native);
    assert_eq!(FrameRateTarget::Native.target_hz(), None);
    assert!(!FrameRateTarget::Native.is_interpolated());
    assert_eq!(FrameRateTarget::Native.nominal_frame_interval(), None);
    assert_eq!(FrameRateTarget::Native.cycle_next(), FrameRateTarget::Hz30);

    assert_eq!(FrameRateTarget::Hz30.target_hz(), Some(30));
    assert!(FrameRateTarget::Hz30.is_interpolated());
    assert_eq!(
        FrameRateTarget::Hz30.nominal_frame_interval(),
        Some(Duration::from_nanos(33_333_333))
    );
    assert_eq!(FrameRateTarget::Hz30.cycle_next(), FrameRateTarget::Hz60);

    assert_eq!(FrameRateTarget::Hz60.target_hz(), Some(60));
    assert!(FrameRateTarget::Hz60.is_interpolated());
    assert_eq!(
        FrameRateTarget::Hz60.nominal_frame_interval(),
        Some(Duration::from_nanos(16_666_667))
    );
    assert_eq!(FrameRateTarget::Hz60.cycle_next(), FrameRateTarget::Hz120);

    assert_eq!(FrameRateTarget::Hz120.target_hz(), Some(120));
    assert!(FrameRateTarget::Hz120.is_interpolated());
    assert_eq!(
        FrameRateTarget::Hz120.nominal_frame_interval(),
        Some(Duration::from_nanos(8_333_333))
    );
    assert_eq!(FrameRateTarget::Hz120.cycle_next(), FrameRateTarget::Native);

    assert_eq!(
        FrameRateTarget::Hz60.subframe_alphas(0),
        Err(InterpolationError::ZeroTickRate)
    );

    let raw = |v: Vec<InterpolationAlpha>| v.into_iter().map(|a| a.get()).collect::<Vec<_>>();
    assert_eq!(
        raw(FrameRateTarget::Native.subframe_alphas(30).unwrap()),
        vec![1.0]
    );
    assert_eq!(
        raw(FrameRateTarget::Hz60.subframe_alphas(60).unwrap()),
        vec![1.0]
    );
    assert_eq!(
        raw(FrameRateTarget::Hz60.subframe_alphas(30).unwrap()),
        vec![0.5, 1.0]
    );
    assert_eq!(
        raw(FrameRateTarget::Hz120.subframe_alphas(30).unwrap()),
        vec![0.25, 0.5, 0.75, 1.0]
    );
    assert_eq!(
        raw(FrameRateTarget::Hz120.subframe_alphas(60).unwrap()),
        vec![0.5, 1.0]
    );

    let oot_60 = raw(FrameRateTarget::Hz60.subframe_alphas(20).unwrap());
    assert_eq!(oot_60.len(), 3);
    approx_f32(oot_60[0], 1.0 / 3.0, 1e-6);
    approx_f32(oot_60[1], 2.0 / 3.0, 1e-6);
    assert_eq!(oot_60[2], 1.0);

    let oot_120 = raw(FrameRateTarget::Hz120.subframe_alphas(20).unwrap());
    assert_eq!(oot_120.len(), 6);
    for (i, &a) in oot_120.iter().enumerate() {
        approx_f32(a, (i + 1) as f32 / 6.0, 1e-6);
    }
    assert_eq!(*oot_120.last().unwrap(), 1.0);
}

#[test]
fn subframe_scheduler_preserves_exact_rational_rate_for_pal_50hz_and_25hz_without_drift() {
    // PAL 50 Hz -> 60 Hz: 5 guest ticks must yield exactly 6 presentation
    // sub-frames, and 1,000 guest ticks (20 s) must yield exactly 1,200.
    let mut pal50_to_60 = SubframeScheduler::try_new(FrameRateTarget::Hz60, 50).unwrap();
    let mut total = 0usize;
    for _ in 0..1_000 {
        let alphas = pal50_to_60.next_guest_tick();
        assert!(!alphas.is_empty());
        for w in alphas.windows(2) {
            assert!(
                w[0].get() < w[1].get(),
                "alphas must be strictly increasing"
            );
        }
        total += alphas.len();
    }
    assert_eq!(total, 1_200);

    // PAL 25 Hz -> 120 Hz: 5 guest ticks (0.2 s) yield 24 frames; 1,000 ticks -> 4,800.
    let mut pal25_to_120 = SubframeScheduler::try_new(FrameRateTarget::Hz120, 25).unwrap();
    let total_120: usize = (0..1_000)
        .map(|_| pal25_to_120.next_guest_tick().len())
        .sum();
    assert_eq!(total_120, 4_800);
}

#[test]
fn quaternion_shepperd_branches_round_trip_and_slerp_takes_shortest_arc() {
    let cases = [
        // trace > 0 branch
        (Vec3::new(0.0, 1.0, 0.0), 0.4),
        // exact 180 deg around X -> m00 largest
        (Vec3::new(1.0, 0.0, 0.0), std::f32::consts::PI),
        // exact 180 deg around Y -> m11 largest
        (Vec3::new(0.0, 1.0, 0.0), std::f32::consts::PI),
        // exact 180 deg around Z -> m22 largest
        (Vec3::new(0.0, 0.0, 1.0), std::f32::consts::PI),
        // oblique compound angle
        (Vec3::new(1.0, -2.0, 3.0), 2.1),
    ];
    for (axis, angle) in cases {
        let q = Quat::from_axis_angle(axis, angle).unwrap();
        let rot = q.to_rotation_matrix();
        let recovered = Quat::from_rotation_matrix(rot).unwrap();
        let rot2 = recovered.to_rotation_matrix();
        for r in 0..3 {
            for c in 0..3 {
                approx_f32(rot[r][c], rot2[r][c], 1e-5);
            }
        }
    }

    // Shortest-arc hemisphere check: q1 and -q1 represent the same rotation;
    // interpolating from 0 deg to negated 60 deg must still pass through 30 deg
    // (not spin 300 deg the long way around).
    let q0 = Quat::IDENTITY;
    let q60 = Quat::from_axis_angle(Vec3::new(0.0, 1.0, 0.0), 60f32.to_radians()).unwrap();
    let q60_neg = Quat {
        x: -q60.x,
        y: -q60.y,
        z: -q60.z,
        w: -q60.w,
    };
    let mid = q0.slerp(q60_neg, InterpolationAlpha::try_new(0.5).unwrap());
    let expected_30 = Quat::from_axis_angle(Vec3::new(0.0, 1.0, 0.0), 30f32.to_radians()).unwrap();
    approx_f32(mid.angular_distance_rad(expected_30), 0.0, 1e-5);

    // Near-identical NLERP fallback path (`dot > 0.9995`).
    let q_tiny = Quat::from_axis_angle(Vec3::new(0.0, 0.0, 1.0), 0.01).unwrap();
    let mid_tiny = q0.slerp(q_tiny, InterpolationAlpha::try_new(0.5).unwrap());
    let expected_tiny = Quat::from_axis_angle(Vec3::new(0.0, 0.0, 1.0), 0.005).unwrap();
    approx_f32(mid_tiny.angular_distance_rad(expected_tiny), 0.0, 1e-5);
}

#[test]
fn transform3d_round_trips_mirrored_negative_scale_and_rejects_bad_matrices() {
    let original = Transform3D {
        translation: Vec3::new(12.5, -4.0, 88.25),
        rotation: Quat::from_axis_angle(Vec3::new(0.3, 0.9, -0.2), 1.1).unwrap(),
        scale: Vec3::new(-1.5, 2.0, 0.75),
    };
    let mat = original.to_mat4();
    let decoded = Transform3D::from_mat4(mat).unwrap();
    approx_vec3(decoded.translation, original.translation, EPS);
    // Recomposition must match the exact mirrored matrix including reflection.
    approx_mat4(decoded.to_mat4(), mat, EPS);

    // Reject singular (zero scale), non-affine (projective), sheared, and NaN matrices.
    let mut zero_scale = mat4_identity();
    zero_scale.rows[1].y = 0.0;
    assert_eq!(
        Transform3D::from_mat4(zero_scale),
        Err(InterpolationError::SingularMatrix)
    );

    let proj = perspective_mat4(60f32.to_radians(), 4.0 / 3.0, 1.0, 1000.0);
    assert!(matches!(
        Transform3D::from_mat4(proj),
        Err(InterpolationError::NonAffineMatrix { .. })
    ));

    let sheared = Mat4::from_rows([
        Vec4::new(1.0, 0.5, 0.0, 0.0),
        Vec4::new(0.0, 1.0, 0.0, 0.0),
        Vec4::new(0.0, 0.0, 1.0, 0.0),
        Vec4::new(0.0, 0.0, 0.0, 1.0),
    ]);
    assert!(matches!(
        Transform3D::from_mat4(sheared),
        Err(InterpolationError::ShearedMatrix { .. })
    ));

    let mut nan_mat = mat4_identity();
    nan_mat.rows[0].w = f32::NAN;
    assert_eq!(
        Transform3D::from_mat4(nan_mat),
        Err(InterpolationError::NonFiniteValue { field: "mat4" })
    );
}

#[test]
fn camera_model_and_hud_interpolation_smoothly_interpolates_at_60hz_and_120hz() {
    let policy = TransformInterpolationPolicy::default();
    let mut interp = TransformInterpolator::try_new(FrameRateTarget::Hz120, 30, policy).unwrap();

    let cam0 = CameraTransform {
        view: Transform3D {
            translation: Vec3::new(0.0, 10.0, -50.0),
            rotation: Quat::IDENTITY,
            scale: Vec3::splat(1.0),
        }
        .to_mat4(),
        projection: perspective_mat4(60f32.to_radians(), 16.0 / 9.0, 1.0, 1000.0),
        cut: false,
    };
    let cam1 = CameraTransform {
        view: Transform3D {
            translation: Vec3::new(40.0, 10.0, -50.0),
            rotation: Quat::from_axis_angle(Vec3::new(0.0, 1.0, 0.0), 40f32.to_radians()).unwrap(),
            scale: Vec3::splat(1.0),
        }
        .to_mat4(),
        projection: perspective_mat4(48f32.to_radians(), 16.0 / 9.0, 1.0, 1000.0),
        cut: false,
    };

    let actor_a = EntityId::new(0x8010_0000);
    let actor_spawned = EntityId::new(0x8010_0100);
    let actor_despawned = EntityId::new(0x8010_0200);
    let hud_clock = HudElementId::new(1);

    let tick0 = GuestTransformSnapshot {
        tick_ordinal: 1,
        camera: Some(cam0),
        models: vec![
            ModelTransform {
                id: actor_a,
                matrix: Transform3D {
                    translation: Vec3::new(0.0, 0.0, 0.0),
                    rotation: Quat::IDENTITY,
                    scale: Vec3::splat(1.0),
                }
                .to_mat4(),
                discontinuous: false,
            },
            ModelTransform {
                id: actor_despawned,
                matrix: mat4_identity(),
                discontinuous: false,
            },
        ],
        hud: vec![HudTransform {
            id: hud_clock,
            position: [100.0, 20.0],
            scale: [1.0, 1.0],
            rotation_rad: 170f32.to_radians(),
            opacity: 0.2,
            discontinuous: false,
        }],
    };
    let tick1 = GuestTransformSnapshot {
        tick_ordinal: 2,
        camera: Some(cam1),
        models: vec![
            ModelTransform {
                id: actor_a,
                matrix: Transform3D {
                    translation: Vec3::new(8.0, 4.0, -12.0),
                    rotation: Quat::from_axis_angle(Vec3::new(0.0, 1.0, 0.0), 80f32.to_radians())
                        .unwrap(),
                    scale: Vec3::new(1.0, 2.0, 1.0),
                }
                .to_mat4(),
                discontinuous: false,
            },
            ModelTransform {
                id: actor_spawned,
                matrix: Transform3D {
                    translation: Vec3::new(99.0, 0.0, 0.0),
                    rotation: Quat::IDENTITY,
                    scale: Vec3::splat(1.0),
                }
                .to_mat4(),
                discontinuous: false,
            },
        ],
        hud: vec![HudTransform {
            id: hud_clock,
            position: [140.0, 36.0],
            scale: [2.0, 1.0],
            // Crosses +180/-180 wrap boundary (+20 deg total arc).
            rotation_rad: -170f32.to_radians(),
            opacity: 1.0,
            discontinuous: false,
        }],
    };

    // First tick emits single alpha = 1.0 (no duplicate frames without predecessor).
    let a0 = interp.push_guest_tick(tick0).unwrap();
    assert_eq!(a0, vec![InterpolationAlpha::ONE]);

    // Second tick at 30 Hz -> 120 Hz emits [0.25, 0.5, 0.75, 1.0].
    let a1 = interp.push_guest_tick(tick1).unwrap();
    assert_eq!(a1.len(), 4);
    let frames = interp.evaluate_subframes(&a1).unwrap();
    assert_eq!(frames.len(), 4);

    for (idx, frame) in frames.iter().enumerate() {
        let t = (idx + 1) as f32 * 0.25;
        assert_eq!(frame.tick_ordinal, 2);
        assert_eq!(frame.target, FrameRateTarget::Hz120);
        assert!(!frame.camera_snapped);
        // Spawned entity snaps; existing actor_a interpolates; despawned actor is absent.
        assert_eq!(frame.snapped_model_count, 1);
        assert_eq!(frame.snapped_hud_count, 0);
        assert!(frame.model(actor_despawned).is_none());

        let cam_trs = Transform3D::from_mat4(frame.camera.unwrap().view).unwrap();
        approx_vec3(cam_trs.translation, Vec3::new(40.0 * t, 10.0, -50.0), EPS);
        let expected_cam_rot =
            Quat::from_axis_angle(Vec3::new(0.0, 1.0, 0.0), (40.0 * t).to_radians()).unwrap();
        approx_f32(
            cam_trs.rotation.angular_distance_rad(expected_cam_rot),
            0.0,
            EPS,
        );

        let m_a = Transform3D::from_mat4(frame.model(actor_a).unwrap().matrix).unwrap();
        approx_vec3(m_a.translation, Vec3::new(8.0 * t, 4.0 * t, -12.0 * t), EPS);
        approx_vec3(m_a.scale, Vec3::new(1.0, 1.0 + t, 1.0), EPS);

        let m_spawned = Transform3D::from_mat4(frame.model(actor_spawned).unwrap().matrix).unwrap();
        approx_vec3(m_spawned.translation, Vec3::new(99.0, 0.0, 0.0), EPS);

        let hud = frame.hud_element(hud_clock).unwrap();
        approx_f32(hud.position[0], 100.0 + 40.0 * t, EPS);
        approx_f32(hud.position[1], 20.0 + 16.0 * t, EPS);
        approx_f32(hud.scale[0], 1.0 + t, EPS);
        approx_f32(hud.opacity, 0.2 + 0.8 * t, EPS);
        // Shortest arc from 170 deg to -170 deg moves through 180 deg (+20 * t).
        let expected_rad = (170.0 + 20.0 * t).to_radians();
        let angle_err = ((hud.rotation_rad - expected_rad + std::f32::consts::PI)
            .rem_euclid(std::f32::consts::TAU)
            - std::f32::consts::PI)
            .abs();
        approx_f32(angle_err, 0.0, 1e-4);
    }

    // Switching to Native snaps immediately to curr with alpha = 1.0 and
    // does not report Native passthrough frames as discontinuity snaps.
    interp.set_target(FrameRateTarget::Native);
    let native_frame = interp
        .evaluate(InterpolationAlpha::try_new(0.25).unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(native_frame.alpha, InterpolationAlpha::ONE);
    assert!(!native_frame.camera_snapped);
    assert_eq!(native_frame.snapped_model_count, 0);
    assert_eq!(native_frame.snapped_hud_count, 0);
    approx_mat4(native_frame.camera.unwrap().view, cam1.view, 1e-6);
}

#[test]
fn discontinuity_detection_snaps_camera_cuts_entity_teleports_and_hud_jumps() {
    let policy = TransformInterpolationPolicy {
        max_camera_translation_step: 50.0,
        max_model_translation_step: 50.0,
        max_hud_translation_step_px: 40.0,
        ..TransformInterpolationPolicy::default()
    };
    let mut interp = TransformInterpolator::try_new(FrameRateTarget::Hz60, 30, policy).unwrap();

    let e1 = EntityId::new(1);
    let e2 = EntityId::new(2);
    let h1 = HudElementId::new(10);

    let mk_mat = |x: f32| {
        Transform3D {
            translation: Vec3::new(x, 0.0, 0.0),
            rotation: Quat::IDENTITY,
            scale: Vec3::splat(1.0),
        }
        .to_mat4()
    };

    interp
        .push_guest_tick(GuestTransformSnapshot {
            tick_ordinal: 1,
            camera: Some(CameraTransform {
                view: mk_mat(0.0),
                projection: mat4_identity(),
                cut: false,
            }),
            models: vec![
                ModelTransform {
                    id: e1,
                    matrix: mk_mat(0.0),
                    discontinuous: false,
                },
                ModelTransform {
                    id: e2,
                    matrix: mk_mat(0.0),
                    discontinuous: false,
                },
            ],
            hud: vec![HudTransform {
                id: h1,
                position: [10.0, 10.0],
                scale: [1.0, 1.0],
                rotation_rad: 0.0,
                opacity: 1.0,
                discontinuous: false,
            }],
        })
        .unwrap();

    interp
        .push_guest_tick(GuestTransformSnapshot {
            tick_ordinal: 2,
            camera: Some(CameraTransform {
                // Exceeds max_camera_translation_step (50.0) -> auto camera cut!
                view: mk_mat(250.0),
                projection: mat4_identity(),
                cut: false,
            }),
            models: vec![
                ModelTransform {
                    id: e1,
                    // Explicit discontinuous flag -> snap even for small move.
                    matrix: mk_mat(5.0),
                    discontinuous: true,
                },
                ModelTransform {
                    id: e2,
                    // Normal small move -> smoothly interpolated.
                    matrix: mk_mat(10.0),
                    discontinuous: false,
                },
            ],
            hud: vec![HudTransform {
                id: h1,
                // Exceeds max_hud_translation_step_px (40.0) -> snap!
                position: [200.0, 10.0],
                scale: [1.0, 1.0],
                rotation_rad: 0.0,
                opacity: 1.0,
                discontinuous: false,
            }],
        })
        .unwrap();

    let mid = interp
        .evaluate(InterpolationAlpha::try_new(0.5).unwrap())
        .unwrap()
        .unwrap();
    assert!(mid.camera_snapped);
    approx_f32(mid.camera.unwrap().view.rows[0].w, 250.0, EPS);
    assert_eq!(mid.snapped_model_count, 1);
    approx_f32(mid.model(e1).unwrap().matrix.rows[0].w, 5.0, EPS);
    approx_f32(mid.model(e2).unwrap().matrix.rows[0].w, 5.0, EPS);
    assert_eq!(mid.snapped_hud_count, 1);
    approx_f32(mid.hud_element(h1).unwrap().position[0], 200.0, EPS);
}

#[test]
fn camera_parity_flip_projection_switch_sheared_jump_and_hud_spin_snap_cleanly() {
    let policy = TransformInterpolationPolicy {
        max_camera_translation_step: 50.0,
        max_model_translation_step: 50.0,
        max_hud_rotation_step_rad: 90f32.to_radians(),
        allow_non_trs_matrix_lerp: true,
        ..TransformInterpolationPolicy::default()
    };
    let half = InterpolationAlpha::try_new(0.5).unwrap();

    // 1. Camera view mirror parity flip (sx: -1 -> +1) must snap instead of passing through singular sx = 0.
    let cam_neg = CameraTransform {
        view: Transform3D {
            translation: Vec3::new(0.0, 0.0, -10.0),
            rotation: Quat::IDENTITY,
            scale: Vec3::new(-1.0, 1.0, 1.0),
        }
        .to_mat4(),
        projection: mat4_identity(),
        cut: false,
    };
    let cam_pos = CameraTransform {
        view: Transform3D {
            translation: Vec3::new(0.0, 0.0, -10.0),
            rotation: Quat::IDENTITY,
            scale: Vec3::new(1.0, 1.0, 1.0),
        }
        .to_mat4(),
        projection: mat4_identity(),
        cut: false,
    };
    let (res_parity, snapped_parity) =
        CameraTransform::interpolate(&cam_neg, &cam_pos, half, &policy).unwrap();
    assert!(snapped_parity);
    approx_mat4(res_parity.view, cam_pos.view, 1e-6);

    // 2. Perspective <-> orthographic projection switch must snap even with cut = false.
    let cam_persp = CameraTransform {
        view: mat4_identity(),
        projection: perspective_mat4(60f32.to_radians(), 4.0 / 3.0, 1.0, 1000.0),
        cut: false,
    };
    let cam_ortho = CameraTransform {
        view: mat4_identity(),
        projection: mat4_identity(),
        cut: false,
    };
    let (res_proj, snapped_proj) =
        CameraTransform::interpolate(&cam_persp, &cam_ortho, half, &policy).unwrap();
    assert!(snapped_proj);
    approx_mat4(res_proj.projection, cam_ortho.projection, 1e-6);

    // 3. Non-TRS sheared matrix fallback must still enforce translation jump detection.
    let sheared_a = Mat4::from_rows([
        Vec4::new(1.0, 0.5, 0.0, 0.0),
        Vec4::new(0.0, 1.0, 0.0, 0.0),
        Vec4::new(0.0, 0.0, 1.0, 0.0),
        Vec4::new(0.0, 0.0, 0.0, 1.0),
    ]);
    let sheared_b = Mat4::from_rows([
        Vec4::new(1.0, 0.5, 0.0, 200.0),
        Vec4::new(0.0, 1.0, 0.0, 0.0),
        Vec4::new(0.0, 0.0, 1.0, 0.0),
        Vec4::new(0.0, 0.0, 0.0, 1.0),
    ]);
    let (_, cam_sheared_snap) = CameraTransform::interpolate(
        &CameraTransform {
            view: sheared_a,
            projection: mat4_identity(),
            cut: false,
        },
        &CameraTransform {
            view: sheared_b,
            projection: mat4_identity(),
            cut: false,
        },
        half,
        &policy,
    )
    .unwrap();
    assert!(cam_sheared_snap);
    let (_, model_sheared_snap) = ModelTransform::interpolate(
        &ModelTransform {
            id: EntityId::new(1),
            matrix: sheared_a,
            discontinuous: false,
        },
        &ModelTransform {
            id: EntityId::new(1),
            matrix: sheared_b,
            discontinuous: false,
        },
        half,
        &policy,
    )
    .unwrap();
    assert!(model_sheared_snap);

    // 4. Large HUD rotation jump (> 90 deg) snaps cleanly.
    let h_prev = HudTransform {
        id: HudElementId::new(9),
        position: [20.0, 20.0],
        scale: [1.0, 1.0],
        rotation_rad: 0.0,
        opacity: 1.0,
        discontinuous: false,
    };
    let h_curr = HudTransform {
        rotation_rad: 150f32.to_radians(),
        ..h_prev
    };
    let (h_res, h_snap) = HudTransform::interpolate(&h_prev, &h_curr, half, &policy).unwrap();
    assert!(h_snap);
    approx_f32(h_res.rotation_rad, h_curr.rotation_rad, 1e-6);
}

#[test]
fn duplicate_ids_and_non_monotonic_ticks_are_rejected_loudly() {
    let mut interp = TransformInterpolator::try_new(
        FrameRateTarget::Hz60,
        30,
        TransformInterpolationPolicy::default(),
    )
    .unwrap();

    let dup_entity = GuestTransformSnapshot {
        tick_ordinal: 1,
        camera: None,
        models: vec![
            ModelTransform {
                id: EntityId::new(42),
                matrix: mat4_identity(),
                discontinuous: false,
            },
            ModelTransform {
                id: EntityId::new(42),
                matrix: mat4_identity(),
                discontinuous: false,
            },
        ],
        hud: Vec::new(),
    };
    assert_eq!(
        interp.push_guest_tick(dup_entity),
        Err(InterpolationError::DuplicateEntityId {
            id: EntityId::new(42)
        })
    );

    let dup_hud = GuestTransformSnapshot {
        tick_ordinal: 1,
        camera: None,
        models: Vec::new(),
        hud: vec![
            HudTransform {
                id: HudElementId::new(7),
                position: [0.0, 0.0],
                scale: [1.0, 1.0],
                rotation_rad: 0.0,
                opacity: 1.0,
                discontinuous: false,
            },
            HudTransform {
                id: HudElementId::new(7),
                position: [1.0, 1.0],
                scale: [1.0, 1.0],
                rotation_rad: 0.0,
                opacity: 1.0,
                discontinuous: false,
            },
        ],
    };
    assert_eq!(
        interp.push_guest_tick(dup_hud),
        Err(InterpolationError::DuplicateHudId {
            id: HudElementId::new(7)
        })
    );

    let valid = |tick| GuestTransformSnapshot {
        tick_ordinal: tick,
        camera: None,
        models: Vec::new(),
        hud: Vec::new(),
    };
    interp.push_guest_tick(valid(5)).unwrap();
    assert_eq!(
        interp.push_guest_tick(valid(5)),
        Err(InterpolationError::NonMonotonicTick {
            previous: 5,
            current: 5
        })
    );
    assert_eq!(
        interp.push_guest_tick(valid(4)),
        Err(InterpolationError::NonMonotonicTick {
            previous: 5,
            current: 4
        })
    );
}

#[test]
fn n64_fixed_point_mtx_and_rdram_readers_decode_exact_column_transforms() {
    // N64 row-vector matrix with translation in row 3: [12.5, -3.25, 0.125, 1.0].
    let row_vec = Mat4::from_rows([
        Vec4::new(1.0, 0.0, 0.0, 0.0),
        Vec4::new(0.0, 0.5, 0.0, 0.0),
        Vec4::new(0.0, 0.0, -2.0, 0.0),
        Vec4::new(12.5, -3.25, 0.125, 1.0),
    ]);
    let raw_be = encode_n64_mtx_row_vector(row_vec);
    approx_mat4(decode_n64_mtx_row_vector(&raw_be), row_vec, 1e-4);

    let col = decode_n64_mtx_as_column_transform(&raw_be);
    let trs = Transform3D::from_mat4(col).unwrap();
    approx_vec3(trs.translation, Vec3::new(12.5, -3.25, 0.125), 1e-4);

    // Store the same bytes through host-swizzled RdramViewMut and read back.
    let mut rdram = vec![0u8; 256];
    {
        let mut view = fn64_runtime::RdramViewMut::from_storage(&mut rdram);
        for (i, &b) in raw_be.iter().enumerate() {
            view.write_u8(fn64_runtime::RdramAddr::from_offset(64 + i as u32), b);
        }
    }
    let from_rdram = read_n64_mtx_from_rdram(&rdram, 64).unwrap();
    approx_mat4(from_rdram, col, 1e-6);

    assert!(matches!(
        read_n64_mtx_from_rdram(&rdram, 224),
        Err(InterpolationError::InvalidRdramSlice { .. })
    ));
    // Public libultra Mtx requires 8-byte alignment.
    assert!(matches!(
        read_n64_mtx_from_rdram(&rdram, 68),
        Err(InterpolationError::InvalidRdramSlice { .. })
    ));
}

#[test]
fn presentation_geometry_control_and_hook_lifecycle_stay_strictly_read_only() {
    struct LinearSlideHook {
        calls: Arc<AtomicU64>,
    }

    impl TransformInterpolationHook for LinearSlideHook {
        fn guest_tick_hz(&self) -> u32 {
            30
        }

        fn capture_transforms(
            &self,
            rdram: &[u8],
            tick_ordinal: u64,
        ) -> Option<GuestTransformSnapshot> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            // Read one f32 X offset from logical offset 0; pause when negative.
            let view = fn64_runtime::RdramView::from_storage(rdram);
            let x = f32::from_bits(view.read_u32(fn64_runtime::RdramAddr::from_offset(0)));
            if x < 0.0 {
                return None;
            }
            Some(GuestTransformSnapshot {
                tick_ordinal,
                camera: Some(CameraTransform {
                    view: Transform3D {
                        translation: Vec3::new(x, 0.0, 0.0),
                        rotation: Quat::IDENTITY,
                        scale: Vec3::splat(1.0),
                    }
                    .to_mat4(),
                    projection: mat4_identity(),
                    cut: false,
                }),
                models: Vec::new(),
                hud: vec![HudTransform {
                    id: HudElementId::new(1),
                    position: [x, 12.0],
                    scale: [1.0, 1.0],
                    rotation_rad: 0.0,
                    opacity: 1.0,
                    discontinuous: false,
                }],
            })
        }
    }

    let control = PresentationGeometryControl::default();
    assert_eq!(control.frame_rate_target(), FrameRateTarget::Native);
    control.set_frame_rate_target(FrameRateTarget::Hz60);
    assert_eq!(control.frame_rate_target(), FrameRateTarget::Hz60);
    assert_eq!(
        control.interpolation().frame_rate_target(),
        FrameRateTarget::Hz60
    );

    let calls = Arc::new(AtomicU64::new(0));
    control
        .set_interpolation_hook(Some(Arc::new(LinearSlideHook {
            calls: Arc::clone(&calls),
        })))
        .unwrap();
    assert!(control.interpolation().has_hook());

    let mut rdram = vec![0u8; 64];
    let write_x = |buf: &mut [u8], val: f32| {
        let mut view = fn64_runtime::RdramViewMut::from_storage(buf);
        view.write_u32(fn64_runtime::RdramAddr::from_offset(0), val.to_bits());
    };

    write_x(&mut rdram, 10.0);
    let snap_before = rdram.clone();
    let a1 = control.capture_guest_tick_transforms(&rdram, 1).unwrap();
    assert_eq!(rdram, snap_before, "hook must never mutate guest RDRAM");
    assert_eq!(a1, vec![InterpolationAlpha::ONE]);

    write_x(&mut rdram, 20.0);
    let a2 = control.capture_guest_tick_transforms(&rdram, 2).unwrap();
    assert_eq!(a2.len(), 2);
    let subs = control
        .interpolation()
        .evaluate_last_tick_subframes()
        .unwrap();
    assert_eq!(subs.len(), 2);
    approx_f32(subs[0].camera.unwrap().view.rows[0].w, 15.0, EPS);
    approx_f32(
        subs[0].hud_element(HudElementId::new(1)).unwrap().position[0],
        15.0,
        EPS,
    );
    approx_f32(subs[1].camera.unwrap().view.rows[0].w, 20.0, EPS);

    // Pausing (`capture_transforms -> None`) clears history so next active tick
    // does not smear from stale x=20.
    write_x(&mut rdram, -1.0);
    let paused = control.capture_guest_tick_transforms(&rdram, 3).unwrap();
    assert!(paused.is_empty());

    write_x(&mut rdram, 100.0);
    let resumed = control.capture_guest_tick_transforms(&rdram, 4).unwrap();
    assert_eq!(resumed, vec![InterpolationAlpha::ONE]);
    let resumed_frame = control
        .interpolation()
        .evaluate(InterpolationAlpha::try_new(0.5).unwrap())
        .unwrap()
        .unwrap();
    approx_f32(resumed_frame.camera.unwrap().view.rows[0].w, 100.0, EPS);

    let stats = control.interpolation().stats();
    assert_eq!(stats.guest_ticks_captured, 3);
    assert_eq!(stats.subframes_scheduled, 4);
    assert_eq!(calls.load(Ordering::Relaxed), 4);
}

#[test]
fn mid_capture_hook_swap_interleaving_discards_stale_capture_deterministically() {
    use std::sync::Barrier;

    struct BarrierHook {
        entered: Arc<Barrier>,
        release: Arc<Barrier>,
    }

    impl TransformInterpolationHook for BarrierHook {
        fn guest_tick_hz(&self) -> u32 {
            30
        }

        fn capture_transforms(
            &self,
            _rdram: &[u8],
            tick_ordinal: u64,
        ) -> Option<GuestTransformSnapshot> {
            self.entered.wait();
            self.release.wait();
            Some(GuestTransformSnapshot {
                tick_ordinal,
                camera: Some(CameraTransform::identity()),
                models: Vec::new(),
                hud: Vec::new(),
            })
        }
    }

    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let control = PresentationInterpolationControl::new();
    control.set_frame_rate_target(FrameRateTarget::Hz60);
    control
        .set_hook(Some(Arc::new(BarrierHook {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        })))
        .unwrap();

    let worker_control = control.clone();
    let capture_thread = std::thread::spawn(move || {
        let rdram = [0u8; 64];
        worker_control.capture_guest_tick(&rdram, 1).unwrap()
    });

    // Force the exact interleaving: swap out the hook while thread 1 is inside
    // `capture_transforms`, then release thread 1 to finish.
    entered.wait();
    control.set_hook(None).unwrap();
    release.wait();

    let alphas = capture_thread.join().unwrap();
    assert!(
        alphas.is_empty(),
        "stale capture completed after hook swap must be discarded"
    );
    assert_eq!(control.stats().guest_ticks_captured, 0);
    assert_eq!(control.evaluate(InterpolationAlpha::ONE).unwrap(), None);
}

#[test]
fn triangle_fixture_hud_pivot_and_screen_offset_helpers_match_vertex_shader_corners() {
    // Health-bar TextureRectangle on 320x240 covering guest pixels x=[40, 120], y=[20, 44]:
    // width=80 -> screen_scale_x = 80/320 = 0.25, cx=80 -> screen_offset_x = (80-160)/160 = -0.5.
    // height=24 -> screen_scale_y = 24/240 = 0.10, cy=32 -> screen_offset_y = (120-32)/120 = 88/120.
    let mut rect = TriangleFixture {
        vertices: [
            RasterVertex {
                position: [-1.0, 1.0, 0.0, 1.0],
                uv: [0.0, 0.0],
                color: [1.0; 4],
            },
            RasterVertex {
                position: [1.0, 1.0, 0.0, 1.0],
                uv: [1.0, 0.0],
                color: [1.0; 4],
            },
            RasterVertex {
                position: [-1.0, -1.0, 0.0, 1.0],
                uv: [0.0, 1.0],
                color: [1.0; 4],
            },
        ],
        raster_params: TriangleRasterParams {
            resolution: [320.0, 240.0],
            screen_scale: [0.25, 0.1],
            screen_offset: [-0.5, 88.0 / 120.0],
        },
        combine_params: CombineParams::from_wire(0, 0),
        extent: TriangleTargetExtent {
            width: 320,
            height: 240,
        },
        tmem: crate::project_committed_tmem(&PhysicalTmemState::try_new().unwrap()),
        tile_binding: TileBindingParams::unbound(),
        point_sampling: true,
        alpha_compare_mode: AlphaCompare::None,
        blend_color: Color4::from_wire(0),
        env_color: Color4::from_wire(0),
        prim_color: PrimColor::from_wire(0, 0),
        blend_params: ResolvedFragmentBlendParams::NO_OP,
        depth_compare_enabled: false,
        depth_update_enabled: false,
        coverage_destination: CoverageDestination::Full,
        image_read_enabled: false,
        force_blend: false,
        antialias_enabled: false,
        coverage_times_alpha: false,
        alpha_coverage_select: false,
        is_rect: true,
        sprite_filter: crate::PresentationSpriteFilter::Off,
    };

    // Anchor at top-left (40, 20): translate to (24, 8) and scale (1.5, 0.5)
    // around the top-left anchor so final guest rect is x=[24, 144], y=[8, 20].
    let hud_curr = HudTransform {
        id: HudElementId::new(1),
        position: [40.0, 20.0],
        scale: [1.0, 1.0],
        rotation_rad: 0.0,
        opacity: 1.0,
        discontinuous: false,
    };
    let hud_mid = HudTransform {
        position: [24.0, 8.0],
        scale: [1.5, 0.5],
        ..hud_curr
    };
    apply_hud_transform_delta_to_rect_fixture(&mut rect, &hud_curr, &hud_mid).unwrap();

    // Evaluate `triangle_pipeline_vertex.wgsl` for all four NDC corners {-1, +1}
    // and convert back to guest pixel coordinates.
    let corner_px = |ndc_corner: [f32; 2]| -> [f32; 2] {
        let out_x = ndc_corner[0] * rect.raster_params.screen_scale[0]
            + rect.raster_params.screen_offset[0];
        let out_y = ndc_corner[1] * rect.raster_params.screen_scale[1]
            + rect.raster_params.screen_offset[1];
        [(out_x + 1.0) * 160.0, (1.0 - out_y) * 120.0]
    };
    let tl = corner_px([-1.0, 1.0]);
    let br = corner_px([1.0, -1.0]);
    approx_f32(tl[0], 24.0, 1e-4);
    approx_f32(tl[1], 8.0, 1e-4);
    approx_f32(br[0], 144.0, 1e-4);
    approx_f32(br[1], 20.0, 1e-4);

    // RawTriangle screen offset helper accounts for non-unit screen_scale.
    let mut tri = rect;
    tri.is_rect = false;
    tri.raster_params.screen_scale = [0.5, 0.5];
    tri.raster_params.screen_offset = [0.0, 0.0];
    tri.vertices[0].position = [160.0, 120.0, 0.5, 1.0];
    tri.vertices[1].position = [180.0, 120.0, 0.5, 1.0];
    tri.vertices[2].position = [160.0, 140.0, 0.5, 1.0];
    apply_screen_offset_to_triangle_fixture(&mut tri, 10.0, -6.0).unwrap();
    // With screen_scale = 0.5, vertex shifts by +20/-12 so post-scale NDC shifts by +10/-6 guest px.
    approx_f32(tri.vertices[0].position[0], 180.0, 1e-4);
    approx_f32(tri.vertices[0].position[1], 108.0, 1e-4);

    // Mismatched fixture kinds fail loudly.
    assert!(matches!(
        apply_hud_transform_delta_to_rect_fixture(&mut tri, &hud_curr, &hud_mid),
        Err(InterpolationError::FixtureKindMismatch { .. })
    ));
}

#[cfg(feature = "host-gpu-tests")]
#[test]
fn required_host_gpu_interpolated_triangle_renders_smooth_midpoint_pixels() {
    use crate::targets::{
        GeometrySpanSeed, TrianglePipelineDeviceOutcome, UninitializedTrianglePipeline,
    };
    use crate::{ColorTargetExtent, ColorTargetFormat, ColorTargetKey, HeadlessBackend};

    let request = UninitializedTrianglePipeline::new(HeadlessBackend::AnyNative);
    let TrianglePipelineDeviceOutcome::Ready(mut pipeline) =
        pollster::block_on(request.request()).expect("request host GPU")
    else {
        panic!("host GPU required for host-gpu-tests");
    };

    let width = 32u32;
    let height = 16u32;
    let extent = TriangleTargetExtent { width, height };
    let key = ColorTargetKey::try_new(
        fn64_render_ir::PhysicalAddress::try_new(0x1000).unwrap(),
        ColorTargetExtent::try_new(width, height).unwrap(),
        ColorTargetFormat::Rgba16,
    )
    .unwrap();

    // Base quad triangle centered around x=4..12 (tick 0) moving to x=20..28 (tick 1)
    // via Presentation-only screen offset interpolation (60 Hz midpoint = x=12..20).
    let make_rect = |dx_px: f32| {
        // Two triangles covering [20..28, 4..12] at curr (tick 1), shifted by dx_px.
        let mut t0 = TriangleFixture {
            vertices: [
                RasterVertex {
                    position: [20.0, 4.0, 0.5, 1.0],
                    uv: [0.0, 0.0],
                    color: [1.0, 0.0, 0.0, 1.0],
                },
                RasterVertex {
                    position: [28.0, 4.0, 0.5, 1.0],
                    uv: [0.0, 0.0],
                    color: [1.0, 0.0, 0.0, 1.0],
                },
                RasterVertex {
                    position: [20.0, 12.0, 0.5, 1.0],
                    uv: [0.0, 0.0],
                    color: [1.0, 0.0, 0.0, 1.0],
                },
            ],
            raster_params: TriangleRasterParams {
                resolution: [width as f32, height as f32],
                screen_scale: [1.0, 1.0],
                screen_offset: [0.0, 0.0],
            },
            // One-cycle SHADE passthrough: (COMBINED - COMBINED) * COMBINED + SHADE
            // (second_cycle bit positions: color_d = 4 at high[8:6], alpha_d = 4 at high[2:0]).
            combine_params: CombineParams::from_wire(0, (4 << 6) | 4),
            extent,
            tmem: crate::project_committed_tmem(&PhysicalTmemState::try_new().unwrap()),
            tile_binding: TileBindingParams::unbound(),
            point_sampling: true,
            alpha_compare_mode: AlphaCompare::None,
            blend_color: Color4::from_wire(0),
            env_color: Color4::from_wire(0),
            prim_color: PrimColor::from_wire(0, 0),
            blend_params: ResolvedFragmentBlendParams::NO_OP,
            depth_compare_enabled: false,
            depth_update_enabled: false,
            coverage_destination: CoverageDestination::Full,
            image_read_enabled: false,
            force_blend: false,
            antialias_enabled: false,
            coverage_times_alpha: false,
            alpha_coverage_select: false,
            is_rect: false,
            sprite_filter: crate::PresentationSpriteFilter::Off,
        };
        let mut t1 = t0;
        t1.vertices[0].position = [28.0, 4.0, 0.5, 1.0];
        t1.vertices[1].position = [28.0, 12.0, 0.5, 1.0];
        t1.vertices[2].position = [20.0, 12.0, 0.5, 1.0];
        apply_screen_offset_to_triangle_fixture(&mut t0, dx_px, 0.0).unwrap();
        apply_screen_offset_to_triangle_fixture(&mut t1, dx_px, 0.0).unwrap();
        [t0, t1]
    };

    let render_centroid_x = |pipe: &mut crate::TrianglePipelineRenderer,
                             fixtures: &[TriangleFixture]| {
        pipe.begin_geometry_span(key, extent, GeometrySpanSeed::Uniform([0, 0, 0, 255]));
        let pitch = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let readback = pipe.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some("interp-test-readback"),
            size: u64::from(pitch) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let raster = pipe
            .draw_presentation_resident(fixtures, |encoder, color| {
                encoder.copy_texture_to_buffer(
                    color.as_image_copy(),
                    wgpu::TexelCopyBufferInfo {
                        buffer: &readback,
                        layout: wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(pitch),
                            rows_per_image: Some(height),
                        },
                    },
                    color.size(),
                );
            })
            .expect("presentation raster");
        assert_eq!(
            raster.status,
            crate::targets::PresentationStatusCheck::Checked(None)
        );
        pipe.reset_geometry_span();

        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        readback.slice(..).map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.try_send(r);
        });
        pipe.device()
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(pipe.poll_timeout()),
            })
            .unwrap();
        rx.recv().unwrap().unwrap();
        let bytes = readback.slice(..).get_mapped_range().unwrap();
        let mut sum_x = 0.0f64;
        let mut count = 0u64;
        for y in 0..height {
            let row = &bytes[(y * pitch) as usize..(y * pitch + width * 4) as usize];
            for x in 0..width {
                let r = row[(x * 4) as usize];
                if r > 128 {
                    sum_x += f64::from(x) + 0.5;
                    count += 1;
                }
            }
        }
        assert!(count > 0, "interpolated quad must rasterize visible pixels");
        (sum_x / count as f64) as f32
    };

    // Tick 0 at x=4..12 (dx=-16), 60Hz midpoint at x=12..20 (dx=-8), Tick 1 at x=20..28 (dx=0).
    let cx_prev = render_centroid_x(&mut pipeline, &make_rect(-16.0));
    let cx_mid = render_centroid_x(&mut pipeline, &make_rect(-8.0));
    let cx_curr = render_centroid_x(&mut pipeline, &make_rect(0.0));

    approx_f32(cx_prev, 8.0, 0.5);
    approx_f32(cx_mid, 16.0, 0.5);
    approx_f32(cx_curr, 24.0, 0.5);
    assert!(cx_prev < cx_mid && cx_mid < cx_curr);
}

#[test]
fn subframe_scheduler_handles_hz30_for_20hz_upsample_and_60hz_passthrough() {
    // 20 Hz -> 30 Hz: 2 guest ticks yield exactly 3 sub-frames (1.5x ratio).
    let mut sched = SubframeScheduler::try_new(FrameRateTarget::Hz30, 20).unwrap();
    let mut total = 0usize;
    for _ in 0..200 {
        total += sched.next_guest_tick().len();
    }
    assert_eq!(total, 300, "200 ticks at 20 Hz -> 30 Hz must yield exact 300 sub-frames");

    // 60 Hz -> 30 Hz: guest ticks never downsample; SubframeScheduler emits [1.0].
    let alphas = FrameRateTarget::Hz30.subframe_alphas(60).unwrap();
    assert_eq!(alphas, vec![InterpolationAlpha::ONE]);
}

#[test]
fn frame_rate_compatibility_classifies_supported_limited_and_warning_states() {
    use std::num::NonZeroU32;
    let hz20 = ObservedLogicCadence::try_new(20).unwrap();
    let hz30 = ObservedLogicCadence::try_new(30).unwrap();
    let hz60 = ObservedLogicCadence::try_new(60).unwrap();
    let m12 = NonZeroU32::new(12).unwrap();

    // Native target always reports NativeTargetSelected.
    assert_eq!(
        FrameRateCompatibility::classify(
            FrameRateTarget::Native,
            Some(hz30),
            SceneTransformPipeline::Hle3d {
                active_3d_matrices: m12,
                cpu_skinned_churn: VertexChurnPercent::ZERO,
                framebuffer_feedback: false,
                correspondence_unstable: false,
            },
            SubframeInterpolationState::Active,
        ),
        FrameRateCompatibility::LimitedToNativeMotion(
            NativeMotionLimitReason::NativeTargetSelected
        )
    );

    // Slice 1 honesty guard: while sub-frame interpolation is Inactive, even
    // HLE 3D at 30 Hz targeting 120 Hz must report LimitedToNativeMotion
    // (Hle3dReadyInterpolationInactive), never Supported.
    assert_eq!(
        FrameRateCompatibility::classify(
            FrameRateTarget::Hz120,
            Some(hz30),
            SceneTransformPipeline::Hle3d {
                active_3d_matrices: m12,
                cpu_skinned_churn: VertexChurnPercent::ZERO,
                framebuffer_feedback: false,
                correspondence_unstable: false,
            },
            SubframeInterpolationState::Inactive,
        ),
        FrameRateCompatibility::LimitedToNativeMotion(
            NativeMotionLimitReason::Hle3dReadyInterpolationInactive {
                observed: hz30,
                active_3d_matrices: m12,
            }
        )
    );

    // HLE 3D at 30 Hz targeting 120 Hz with Active sub-frame interpolation -> Supported.
    let supported = FrameRateCompatibility::classify(
        FrameRateTarget::Hz120,
        Some(hz30),
        SceneTransformPipeline::Hle3d {
            active_3d_matrices: m12,
            cpu_skinned_churn: VertexChurnPercent::ZERO,
            framebuffer_feedback: false,
            correspondence_unstable: false,
        },
        SubframeInterpolationState::Active,
    );
    assert_eq!(
        supported,
        FrameRateCompatibility::Supported {
            observed_logic: hz30,
            active_3d_matrices: m12,
        }
    );
    assert_eq!(supported.short_badge(), "Supported");

    // HLE 3D at 20 Hz targeting 30 Hz with Active interpolation -> Supported.
    assert!(matches!(
        FrameRateCompatibility::classify(
            FrameRateTarget::Hz30,
            Some(hz20),
            SceneTransformPipeline::Hle3d {
                active_3d_matrices: m12,
                cpu_skinned_churn: VertexChurnPercent::ZERO,
                framebuffer_feedback: false,
                correspondence_unstable: false,
            },
            SubframeInterpolationState::Active,
        ),
        FrameRateCompatibility::Supported { .. }
    ));

    // LLE/custom microcode & pure 2D -> LimitedToNativeMotion.
    assert_eq!(
        FrameRateCompatibility::classify(
            FrameRateTarget::Hz120,
            Some(hz30),
            SceneTransformPipeline::LleOrCustomMicrocode,
            SubframeInterpolationState::Active,
        ),
        FrameRateCompatibility::LimitedToNativeMotion(
            NativeMotionLimitReason::LleOrCustomMicrocode
        )
    );
    assert_eq!(
        FrameRateCompatibility::classify(
            FrameRateTarget::Hz120,
            Some(hz30),
            SceneTransformPipeline::HlePure2d,
            SubframeInterpolationState::Active,
        ),
        FrameRateCompatibility::LimitedToNativeMotion(NativeMotionLimitReason::Pure2dNo3dMatrices)
    );

    // Target == observed cadence -> TargetMatchesObservedCadence.
    assert_eq!(
        FrameRateCompatibility::classify(
            FrameRateTarget::Hz60,
            Some(hz60),
            SceneTransformPipeline::Hle3d {
                active_3d_matrices: m12,
                cpu_skinned_churn: VertexChurnPercent::ZERO,
                framebuffer_feedback: false,
                correspondence_unstable: false,
            },
            SubframeInterpolationState::Active,
        ),
        FrameRateCompatibility::LimitedToNativeMotion(
            NativeMotionLimitReason::TargetMatchesObservedCadence {
                target: FrameRateTarget::Hz60,
                observed: hz60,
            }
        )
    );

    // Capping a 60 FPS title to 30 Hz warns of 60 Hz flicker loss even on 2D/LLE.
    assert_eq!(
        FrameRateCompatibility::classify(
            FrameRateTarget::Hz30,
            Some(hz60),
            SceneTransformPipeline::HlePure2d,
            SubframeInterpolationState::Inactive,
        ),
        FrameRateCompatibility::Warning(
            FrameRateCompatibilityWarning::TargetBelowObservedCadence {
                target: FrameRateTarget::Hz30,
                observed: hz60,
            }
        )
    );

    // CPU-skinned vertex churn, framebuffer feedback, and unstable correspondence warnings.
    assert_eq!(
        FrameRateCompatibility::classify(
            FrameRateTarget::Hz120,
            Some(hz30),
            SceneTransformPipeline::Hle3d {
                active_3d_matrices: m12,
                cpu_skinned_churn: VertexChurnPercent::try_new(75).unwrap(),
                framebuffer_feedback: false,
                correspondence_unstable: false,
            },
            SubframeInterpolationState::Active,
        ),
        FrameRateCompatibility::Warning(FrameRateCompatibilityWarning::CpuSkinnedVertexChurn {
            churn: VertexChurnPercent::try_new(75).unwrap(),
        })
    );
    assert_eq!(
        FrameRateCompatibility::classify(
            FrameRateTarget::Hz120,
            Some(hz30),
            SceneTransformPipeline::Hle3d {
                active_3d_matrices: m12,
                cpu_skinned_churn: VertexChurnPercent::ZERO,
                framebuffer_feedback: true,
                correspondence_unstable: false,
            },
            SubframeInterpolationState::Active,
        ),
        FrameRateCompatibility::Warning(FrameRateCompatibilityWarning::FramebufferFeedbackDetected)
    );
    assert_eq!(
        FrameRateCompatibility::classify(
            FrameRateTarget::Hz120,
            Some(hz30),
            SceneTransformPipeline::Hle3d {
                active_3d_matrices: m12,
                cpu_skinned_churn: VertexChurnPercent::ZERO,
                framebuffer_feedback: false,
                correspondence_unstable: true,
            },
            SubframeInterpolationState::Active,
        ),
        FrameRateCompatibility::Warning(
            FrameRateCompatibilityWarning::UnstableTransformCorrespondence
        )
    );
}

#[test]
fn compatibility_tracker_infers_cadence_without_flapping_and_resets_cleanly() {
    use std::num::NonZeroU32;
    let mut tracker = FrameRateCompatibilityTracker::new();
    // Simulate a 30 Hz NTSC game (1 swap every 2 VI fields) over 60 fields.
    let mut swaps = 0u64;
    for field in 0..60u64 {
        if field % 2 == 1 {
            swaps += 1;
            tracker.record_scene_pipeline(SceneTransformPipeline::Hle3d {
                active_3d_matrices: NonZeroU32::new(8).unwrap(),
                cpu_skinned_churn: VertexChurnPercent::ZERO,
                framebuffer_feedback: false,
                correspondence_unstable: false,
            });
        }
        tracker.record_vi_field(ViSwapCount::new(swaps), ViStandard::Ntsc60);
    }
    assert_eq!(
        tracker.observed_logic_cadence(),
        ObservedLogicCadence::try_new(30)
    );
    // Default Inactive state never overclaims Supported in Slice 1.
    assert_eq!(
        tracker.compatibility(FrameRateTarget::Hz120),
        FrameRateCompatibility::LimitedToNativeMotion(
            NativeMotionLimitReason::Hle3dReadyInterpolationInactive {
                observed: ObservedLogicCadence::try_new(30).unwrap(),
                active_3d_matrices: NonZeroU32::new(8).unwrap(),
            }
        )
    );
    tracker.set_interpolation_state(SubframeInterpolationState::Active);
    assert_eq!(
        tracker.compatibility(FrameRateTarget::Hz120),
        FrameRateCompatibility::Supported {
            observed_logic: ObservedLogicCadence::try_new(30).unwrap(),
            active_3d_matrices: NonZeroU32::new(8).unwrap(),
        }
    );

    // Conservative flush on mixed HLE + LLE field reports LleOrCustomMicrocode.
    tracker.record_scene_pipeline(SceneTransformPipeline::Hle3d {
        active_3d_matrices: NonZeroU32::new(4).unwrap(),
        cpu_skinned_churn: VertexChurnPercent::ZERO,
        framebuffer_feedback: false,
        correspondence_unstable: false,
    });
    tracker.record_scene_pipeline(SceneTransformPipeline::LleOrCustomMicrocode);
    swaps += 1;
    tracker.record_vi_field(ViSwapCount::new(swaps), ViStandard::Ntsc60);
    assert_eq!(
        tracker.compatibility(FrameRateTarget::Hz120),
        FrameRateCompatibility::LimitedToNativeMotion(
            NativeMotionLimitReason::LleOrCustomMicrocode
        )
    );

    // Two consecutive swaps with zero graphics tasks clear stale pipeline state.
    swaps += 1;
    tracker.record_vi_field(ViSwapCount::new(swaps), ViStandard::Ntsc60);
    swaps += 1;
    tracker.record_vi_field(ViSwapCount::new(swaps), ViStandard::Ntsc60);
    assert_eq!(tracker.latest_pipeline(), SceneTransformPipeline::NoneObserved);

    // Warm reset (swap regression) clears both observed_logic and latest_pipeline.
    tracker.record_scene_pipeline(SceneTransformPipeline::HlePure2d);
    tracker.record_vi_field(ViSwapCount::new(0), ViStandard::Ntsc60);
    assert_eq!(tracker.observed_logic_cadence(), None);
    assert_eq!(tracker.latest_pipeline(), SceneTransformPipeline::NoneObserved);

    // Strict 20 Hz NTSC title (1 swap every 3 fields) must NEVER flap across
    // 180 fields (3 full 60-field windows, including field 13/30/60/73/120).
    let mut hz20_tracker = FrameRateCompatibilityTracker::new();
    let mut hz20_swaps = 0u64;
    for field in 1..=180u64 {
        if field % 3 == 0 {
            hz20_swaps += 1;
        }
        hz20_tracker.record_vi_field(ViSwapCount::new(hz20_swaps), ViStandard::Ntsc60);
        if let Some(obs) = hz20_tracker.observed_logic_cadence() {
            assert_eq!(
                obs.hz(),
                20,
                "20 Hz NTSC cadence flapped to {} Hz at field {field}",
                obs.hz()
            );
        }
    }
    assert_eq!(
        hz20_tracker.observed_logic_cadence(),
        ObservedLogicCadence::try_new(20)
    );

    // PAL 25 Hz (1 swap every 2 PAL 50 Hz VI fields) snaps cleanly to 25 Hz.
    let mut pal_tracker = FrameRateCompatibilityTracker::new();
    let mut pal_swaps = 0u64;
    for field in 0..50u64 {
        if field % 2 == 1 {
            pal_swaps += 1;
        }
        pal_tracker.record_vi_field(ViSwapCount::new(pal_swaps), ViStandard::Pal50);
    }
    assert_eq!(
        pal_tracker.observed_logic_cadence(),
        ObservedLogicCadence::try_new(25)
    );
}

#[test]
fn live_runtime_frame_rate_switch_resets_interpolation_history_cleanly() {
    struct StaticHook;
    impl TransformInterpolationHook for StaticHook {
        fn guest_tick_hz(&self) -> u32 {
            30
        }
        fn capture_transforms(&self, _rdram: &[u8], tick_ordinal: u64) -> Option<GuestTransformSnapshot> {
            Some(GuestTransformSnapshot {
                tick_ordinal,
                camera: Some(CameraTransform {
                    view: Transform3D {
                        translation: Vec3::new(tick_ordinal as f32 * 10.0, 0.0, 0.0),
                        rotation: Quat::IDENTITY,
                        scale: Vec3::splat(1.0),
                    }
                    .to_mat4(),
                    projection: mat4_identity(),
                    cut: false,
                }),
                models: Vec::new(),
                hud: Vec::new(),
            })
        }
    }

    // Without a hook/buffered history, target switches do not fabricate history_resets.
    let no_hook = PresentationInterpolationControl::new();
    no_hook.set_frame_rate_target(FrameRateTarget::Hz60);
    no_hook.set_frame_rate_target(FrameRateTarget::Hz120);
    assert_eq!(no_hook.stats().history_resets, 0);

    let control = PresentationInterpolationControl::new();
    control.set_hook(Some(Arc::new(StaticHook))).unwrap();
    control.set_frame_rate_target(FrameRateTarget::Hz60);
    let rdram = [0u8; 64];
    control.capture_guest_tick(&rdram, 1).unwrap();
    control.capture_guest_tick(&rdram, 2).unwrap();
    assert!(control.evaluate(InterpolationAlpha::try_new(0.5).unwrap()).unwrap().is_some());
    let resets_before = control.stats().history_resets;

    // Live mid-gameplay transitions: 60 -> 120 -> 30 -> Native must each reset
    // buffered previous snapshots so stale ticks never smear across mode switches.
    for next in [
        FrameRateTarget::Hz120,
        FrameRateTarget::Hz30,
        FrameRateTarget::Native,
    ] {
        control.set_frame_rate_target(next);
        assert_eq!(control.frame_rate_target(), next);
        assert_eq!(
            control
                .evaluate(InterpolationAlpha::try_new(0.5).unwrap())
                .unwrap(),
            None,
            "transition to {next:?} must reset interpolation history buffer"
        );
    }
    assert_eq!(control.stats().history_resets, resets_before + 3);
}

#[test]
fn drawer_visuals_motion_requires_active_pose_interpolation() {
    let target = FrameRateTarget::Hz120;
    let observed = ObservedLogicCadence::try_new(30);
    let scene = SceneTransformPipeline::Hle3d {
        active_3d_matrices: NonZeroU32::new(2).unwrap(),
        cpu_skinned_churn: VertexChurnPercent::ZERO,
        framebuffer_feedback: false,
        correspondence_unstable: false,
    };
    for pipeline in [
        scene,
        SceneTransformPipeline::NoneObserved,
        SceneTransformPipeline::HlePure2d,
    ] {
        let inactive = FrameRateCompatibility::classify(
            target,
            observed,
            pipeline,
            SubframeInterpolationState::Inactive,
        );
        assert_eq!(
            inactive.motion_readout(target),
            "120 Hz target · native motion"
        );
    }
    let active = FrameRateCompatibility::classify(
        target,
        observed,
        scene,
        SubframeInterpolationState::Active,
    );
    assert_eq!(
        active.motion_readout(target),
        "120 Hz target · interpolated from 30 Hz"
    );
}

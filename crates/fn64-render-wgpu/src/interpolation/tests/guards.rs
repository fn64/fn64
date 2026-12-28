//! Exhaustive Slice 1A guard self-tests, independent `f64` oracle checks,
//! Slice 1C pure motion planner & cadence suite, and negative-control mutation
//! kills.

use std::sync::Arc;

use fn64_render_ir::{Mat4, Vec4};
use sha2::{Digest, Sha256};

use super::oracle::{
    mat4_identity_d, mat4_inverse_d, mat4_mul_d, mat4_transpose_d, oracle_compose_trs_d,
    oracle_decode_n64_mtx_bytes_column_d, oracle_encode_n64_mtx_bytes,
    oracle_integer_rational_slots, oracle_perspective_focal_d, oracle_project_point_d,
    oracle_quat_from_axis_angle_d, OracleFramebuffer, OracleManifest,
};
use super::scenes::{
    identity_mat4_ir, mat4d_to_ir, scene_camera_only_yaw, scene_discriminating_rotation_arm,
    scene_discriminating_translation_midpoint, scene_orbit_segment,
    scene_translated_camera_and_occluded_markers, ScriptPose, ORACLE_SEEDS, SCENE_FORMAT_VERSION,
};
use crate::hle::KnownGraphicsUcode;
use crate::interpolation::cadence::{
    ActivePairTimeline, CadenceObservation, CadenceState, CadenceStateMachine, HostPhasePacer,
    RationalAlpha,
};
use crate::interpolation::matching::{
    plan_frame_pair, EndpointSelection, MotionPlanner, PlannerIngestOutcome, PlannerScratch,
};
use crate::interpolation::pose::{
    decompose_affine_pose, decompose_camera_pose_from_view, quat_angular_distance_rad_f64,
    shortest_arc_slerp_f64,
};
use crate::interpolation::scene::{
    DepthRegime, DrawTransformId, FieldParity, InterpSkipReason, InterpTelemetryCounters,
    LocalVertex, MatrixStackRole, MotionGuardPolicy, OverlayRevision, ProjectionKind,
    RawS15_16Matrix, RetraceOrdinal, SceneEpoch, ScissorRect, TaskSeq, TransformFactorization,
    TriangleWinding, ViewportBounds,
};
use crate::interpolation::{FrameRateTarget, SubframeScheduler, ViStandard, ViSwapCount};
use crate::PixelSize;

// ============================================================================
// 1. Discriminating midpoint & multi-seed f64 oracle verification (§5.2)
// ============================================================================

#[test]
fn discriminating_translation_midpoint_matches_f64_oracle_and_kills_screen_lerp() {
    let policy = MotionGuardPolicy::v1();
    let mut scratch = PlannerScratch::new();
    let mut telemetry = InterpTelemetryCounters::new();

    for &seed in &ORACLE_SEEDS {
        let script = scene_discriminating_translation_midpoint(seed);
        let (prev, curr) = script.build_snapshot_pair(1, 2, 16_666_667, 33_333_334, true);

        let pair = plan_frame_pair(prev, curr, &policy, &mut scratch, &mut telemetry)
            .expect("discriminating translation pair must be accepted");

        // Evaluate exact endpoints (shortcut & forced-rebuild) and interior phases.
        let phases = [
            RationalAlpha::ZERO,
            RationalAlpha::try_new(1, 4).unwrap(),
            RationalAlpha::try_new(1, 2).unwrap(),
            RationalAlpha::try_new(3, 4).unwrap(),
            RationalAlpha::ONE,
        ];

        for alpha in phases {
            let sample_fast = pair.evaluate_at(alpha, OverlayRevision::new(2)).unwrap();
            let sample_forced = pair
                .evaluate_reconstructed(alpha, OverlayRevision::new(2))
                .unwrap();

            if alpha.is_zero() {
                assert_eq!(sample_fast.endpoint_shortcut, Some(EndpointSelection::Prev));
            } else if alpha.is_one() {
                assert_eq!(sample_fast.endpoint_shortcut, Some(EndpointSelection::Curr));
            } else {
                assert_eq!(sample_fast.endpoint_shortcut, None);
            }
            assert_eq!(sample_forced.endpoint_shortcut, None);

            let oracle_objs = script.oracle_project_all(alpha.to_f64());
            let draw = &sample_forced.draws[0];
            assert_eq!(draw.projected_vertices.len(), oracle_objs[0].len());

            for (got, exp) in draw.projected_vertices.iter().zip(oracle_objs[0].iter()) {
                assert!(got.screen_x.is_finite() && got.screen_y.is_finite());
                assert!(
                    (got.screen_x - exp.screen_x).abs() <= 1.0 / 64.0,
                    "seed={seed} alpha={alpha:?}: X err {} > 1/64 px",
                    (got.screen_x - exp.screen_x).abs()
                );
                assert!(
                    (got.screen_y - exp.screen_y).abs() <= 1.0 / 64.0,
                    "seed={seed} alpha={alpha:?}: Y err {} > 1/64 px",
                    (got.screen_y - exp.screen_y).abs()
                );
                assert!(
                    (got.normalized_z - exp.normalized_z).abs() <= 1e-5,
                    "seed={seed} alpha={alpha:?}: Z err {} > 1e-5",
                    (got.normalized_z - exp.normalized_z).abs()
                );
            }
        }

        // Pin the exact discriminating geometry from §5.2:
        // prev center x = 120 px, curr center x = 180 px, true midpoint x = 160 px,
        // whereas naive screen-space LERP yields 150 px (10 px error!).
        let prev_fb = script.oracle_render_framebuffer(0.0, true);
        let mid_fb = script.oracle_render_framebuffer(0.5, true);
        let curr_fb = script.oracle_render_framebuffer(1.0, true);
        let (prev_cx, _, _) = prev_fb.centroid_of_object(1).unwrap();
        let (mid_cx, _, _) = mid_fb.centroid_of_object(1).unwrap();
        let (curr_cx, _, _) = curr_fb.centroid_of_object(1).unwrap();
        assert!((prev_cx - 120.0).abs() <= 0.5, "prev_cx={prev_cx}");
        assert!((curr_cx - 180.0).abs() <= 0.5, "curr_cx={curr_cx}");
        assert!((mid_cx - 160.0).abs() <= 0.5, "mid_cx={mid_cx}");

        let screen_lerp_x = 0.5 * (prev_cx + curr_cx);
        assert!(
            (screen_lerp_x - 150.0).abs() <= 0.5,
            "screen LERP must land near 150 px (got {screen_lerp_x})"
        );
        assert!(
            (mid_cx - screen_lerp_x).abs() >= 9.5,
            "discriminating fixture must separate true 3D midpoint from screen LERP by ~10 px"
        );

        // Verify planner midpoint center matches true 160 px (within 1/64 px).
        let mid_sample = pair
            .evaluate_reconstructed(RationalAlpha::try_new(1, 2).unwrap(), OverlayRevision::new(2))
            .unwrap();
        let mean_x: f64 = mid_sample.draws[0]
            .projected_vertices
            .iter()
            .map(|v| v.screen_x)
            .sum::<f64>()
            / (mid_sample.draws[0].projected_vertices.len() as f64);
        assert!(
            (mean_x - 160.0).abs() <= 1.0 / 64.0,
            "planner midpoint mean_x={mean_x} must be 160.0 px (not 150.0 screen LERP)"
        );
    }
}

#[test]
fn discriminating_rotation_arm_preserves_40px_radius_and_kills_endpoint_lerp() {
    let policy = MotionGuardPolicy::v1();
    let mut scratch = PlannerScratch::new();
    let mut telemetry = InterpTelemetryCounters::new();

    for &seed in &ORACLE_SEEDS {
        let script = scene_discriminating_rotation_arm(seed);
        let (prev, curr) = script.build_snapshot_pair(1, 2, 16_666_667, 33_333_334, true);

        let pair = plan_frame_pair(prev, curr, &policy, &mut scratch, &mut telemetry)
            .expect("rotation arm pair must be accepted");

        let p0 = pair
            .evaluate_reconstructed(RationalAlpha::ZERO, OverlayRevision::new(2))
            .unwrap();
        let p_mid = pair
            .evaluate_reconstructed(RationalAlpha::try_new(1, 2).unwrap(), OverlayRevision::new(2))
            .unwrap();
        let p1 = pair
            .evaluate_reconstructed(RationalAlpha::ONE, OverlayRevision::new(2))
            .unwrap();

        // Vertex 0 is the exact radius-1 arm tip.
        let tip0 = p0.draws[0].projected_vertices[0];
        let tip_mid = p_mid.draws[0].projected_vertices[0];
        let tip1 = p1.draws[0].projected_vertices[0];

        let r0 = (tip0.screen_x - 160.0).hypot(tip0.screen_y - 120.0);
        let r_mid = (tip_mid.screen_x - 160.0).hypot(tip_mid.screen_y - 120.0);
        let r1 = (tip1.screen_x - 160.0).hypot(tip1.screen_y - 120.0);

        assert!((r0 - 40.0).abs() <= 1.0 / 64.0, "r0={r0}");
        assert!((r1 - 40.0).abs() <= 1.0 / 64.0, "r1={r1}");
        assert!(
            (r_mid - 40.0).abs() <= 1.0 / 64.0,
            "true 3D SLERP rotation must keep 40 px radius at midpoint (got {r_mid})"
        );

        // Linearly interpolating endpoint coordinates shrinks radius to 40 * cos(30°) = 34.641 px!
        let bad_mid_x = 0.5 * (tip0.screen_x + tip1.screen_x);
        let bad_mid_y = 0.5 * (tip0.screen_y + tip1.screen_y);
        let bad_radius = (bad_mid_x - 160.0).hypot(bad_mid_y - 120.0);
        assert!(
            (bad_radius - 40.0 * 30.0_f64.to_radians().cos()).abs() <= 0.05,
            "endpoint LERP must shrink radius to ~34.641 px (got {bad_radius})"
        );
        assert!(
            (r_mid - bad_radius).abs() >= 5.3,
            "rotation arm must separate SLERP from endpoint LERP by >5.3 px"
        );
    }
}

#[test]
fn camera_yaw_translated_camera_occluded_and_orbit_scenes_match_f64_oracle_and_golden_manifests() {
    let policy = MotionGuardPolicy::v1();
    let mut scratch = PlannerScratch::new();
    let mut telemetry = InterpTelemetryCounters::new();

    for &seed in &ORACLE_SEEDS {
        let scripts = [
            scene_camera_only_yaw(seed),
            scene_translated_camera_and_occluded_markers(seed),
            scene_orbit_segment(seed),
        ];

        for script in scripts {
            let (prev, curr) = script.build_snapshot_pair(10, 12, 100_000_000, 133_333_333, true);
            let pair = plan_frame_pair(prev, curr, &policy, &mut scratch, &mut telemetry)
                .unwrap_or_else(|e| panic!("{} (seed={seed}) failed: {e:?}", script.name));

            for num in 0..=4u64 {
                let alpha = RationalAlpha::try_new(num, 4).unwrap();
                let sample = pair
                    .evaluate_reconstructed(alpha, OverlayRevision::new(2))
                    .unwrap();
                let oracle_objs = script.oracle_project_all(alpha.to_f64());

                for (obj_idx, (draw, exp_verts)) in
                    sample.draws.iter().zip(oracle_objs.iter()).enumerate()
                {
                    for (got, exp) in draw.projected_vertices.iter().zip(exp_verts.iter()) {
                        assert!(
                            (got.screen_x - exp.screen_x).abs() <= 1.0 / 64.0,
                            "{} seed={seed} obj={obj_idx} alpha={alpha:?}: dx={}",
                            script.name,
                            (got.screen_x - exp.screen_x).abs()
                        );
                        assert!(
                            (got.screen_y - exp.screen_y).abs() <= 1.0 / 64.0,
                            "{} seed={seed} obj={obj_idx} alpha={alpha:?}: dy={}",
                            script.name,
                            (got.screen_y - exp.screen_y).abs()
                        );
                        assert!(
                            (got.normalized_z - exp.normalized_z).abs() <= 1e-5,
                            "{} seed={seed} obj={obj_idx} alpha={alpha:?}: dz={}",
                            script.name,
                            (got.normalized_z - exp.normalized_z).abs()
                        );
                    }
                }
            }

            // Pin exact literal golden manifest SHA-256 digests (spec §5.1/§5.2;
            // never auto-bless a mismatch).
            let fb = script.oracle_render_framebuffer(0.5, true);
            let canonical_verts: Vec<[i16; 3]> = script
                .objects
                .iter()
                .flat_map(|o| o.local_vertices.iter().map(|v| v.position))
                .collect();
            let manifest = OracleManifest::compute(
                SCENE_FORMAT_VERSION,
                script.seed,
                script.width,
                script.height,
                &canonical_verts,
                &fb,
            );
            assert_golden_manifest(script.name, &manifest);
        }
    }

    // Also verify pinned golden manifests for the two discriminating scenes across all 4 seeds.
    for &seed in &ORACLE_SEEDS {
        for script in [
            scene_discriminating_translation_midpoint(seed),
            scene_discriminating_rotation_arm(seed),
        ] {
            let fb = script.oracle_render_framebuffer(0.5, true);
            let canonical_verts: Vec<[i16; 3]> = script
                .objects
                .iter()
                .flat_map(|o| o.local_vertices.iter().map(|v| v.position))
                .collect();
            let manifest = OracleManifest::compute(
                SCENE_FORMAT_VERSION,
                script.seed,
                script.width,
                script.height,
                &canonical_verts,
                &fb,
            );
            assert_golden_manifest(script.name, &manifest);
        }
    }
}

/// Pinned literal golden SHA-256 manifests (`script_version = 1`, `oracle_version = 1`,
/// `320x240`, `alpha = 0.5`) for all 5 synthetic scenes across fixed seeds `0, 1, 17, 65537`.
const GOLDEN_ORACLE_MANIFESTS: &[(&str, u64, &str, &str)] = &[
    (
        "camera_only_yaw",
        0,
        "c006f0b38cf54bccbcf9899d6fa7853d8e685a958e5f22fba6edda2ac763b8e9",
        "39f502b81f64947627034d56a9d19ba998025ed64b651978dc64fa7a289cc793",
    ),
    (
        "camera_only_yaw",
        1,
        "117085ff90638e03a97ab4b0a2c91de8edd7ee58e283ad379f14b97d507dc938",
        "39f502b81f64947627034d56a9d19ba998025ed64b651978dc64fa7a289cc793",
    ),
    (
        "camera_only_yaw",
        17,
        "44248351c7c341de4950ebac217c052d4ce6537172e1846756114066a4260297",
        "39f502b81f64947627034d56a9d19ba998025ed64b651978dc64fa7a289cc793",
    ),
    (
        "camera_only_yaw",
        65537,
        "53e692d41316209e4ab9bceabc965cfb33acffdac7c4211f4e1b027290177450",
        "39f502b81f64947627034d56a9d19ba998025ed64b651978dc64fa7a289cc793",
    ),
    (
        "translated_camera_and_occluded_markers",
        0,
        "0ce17de1316c321b349034aedaf03b909ed1266466d0bfed7c22ad1c0398e8fb",
        "373fde6e5d3d578716236ace6dd6b68d73f7570dd2ad9a502bac9b00396976d4",
    ),
    (
        "translated_camera_and_occluded_markers",
        1,
        "2f318e1214425a30efa5b9ee547e58ee394bc1d8db964e04baccacf6d63f1fcb",
        "373fde6e5d3d578716236ace6dd6b68d73f7570dd2ad9a502bac9b00396976d4",
    ),
    (
        "translated_camera_and_occluded_markers",
        17,
        "ad70442ee0b3e0a1fc58508b6748ff03961f2375733b4c4257a185f68bf24e71",
        "373fde6e5d3d578716236ace6dd6b68d73f7570dd2ad9a502bac9b00396976d4",
    ),
    (
        "translated_camera_and_occluded_markers",
        65537,
        "99b993a65ff6898ff7b25062fc217ee40ad6453ff5b45d3a0bdbb6988bf75473",
        "373fde6e5d3d578716236ace6dd6b68d73f7570dd2ad9a502bac9b00396976d4",
    ),
    (
        "orbit_segment",
        0,
        "6d7207957a506ec8d203216dae3bdfceb5dfcc1f86a8cbdc2a580c77d637efca",
        "e65e975ed407cf5dfecf0d86860595873abbfcadd698f3fb7a38aa0428da154c",
    ),
    (
        "orbit_segment",
        1,
        "dbe4cd78319f54c8402e39af3e197302f4773bad671c4301f76b4a9e4b21d524",
        "e65e975ed407cf5dfecf0d86860595873abbfcadd698f3fb7a38aa0428da154c",
    ),
    (
        "orbit_segment",
        17,
        "96698bb9886c1f836e4f48f550dcf607c347b6f19b2f89ec991526bafb77277e",
        "e65e975ed407cf5dfecf0d86860595873abbfcadd698f3fb7a38aa0428da154c",
    ),
    (
        "orbit_segment",
        65537,
        "6673e8374f401d04e1633b6fb4711fcec967d89d750f6d6c8334dcf647bac6cc",
        "e65e975ed407cf5dfecf0d86860595873abbfcadd698f3fb7a38aa0428da154c",
    ),
    (
        "discriminating_translation_midpoint",
        0,
        "6e017d5de597c278000d15032197008fc70d0aa14629726bd2b626977f325f3b",
        "e782f4c24488a588333fb8004f059742fb0135367a8e6176820923963a4b30ca",
    ),
    (
        "discriminating_translation_midpoint",
        1,
        "1a6e11f5536d81d389cca00ab12b27313fea8f70c7681152caf950c8dbde05e9",
        "e782f4c24488a588333fb8004f059742fb0135367a8e6176820923963a4b30ca",
    ),
    (
        "discriminating_translation_midpoint",
        17,
        "baaafcc1f991fc540c5c34dc951b916717c71636818fe4d688aef2825a9b85d1",
        "e782f4c24488a588333fb8004f059742fb0135367a8e6176820923963a4b30ca",
    ),
    (
        "discriminating_translation_midpoint",
        65537,
        "4bae82448b34bd84ddf32ee56cddbf6897a8875386b398e8a45bc79795a9cc58",
        "e782f4c24488a588333fb8004f059742fb0135367a8e6176820923963a4b30ca",
    ),
    (
        "discriminating_rotation_arm",
        0,
        "828ae93bacd92411d1ae15f3c3c9f1fa81b8b3679f6aa09f83eff56728f7b9f2",
        "e4d58eede78cf9a85b8d0bfa4a19d112d2a2125465f1390afae700cd20371f61",
    ),
    (
        "discriminating_rotation_arm",
        1,
        "4cd33f387681ccc54d8083ffcd9d458436774627a072c83f71d4136883a33b0c",
        "e4d58eede78cf9a85b8d0bfa4a19d112d2a2125465f1390afae700cd20371f61",
    ),
    (
        "discriminating_rotation_arm",
        17,
        "126a953a17a804852445464660ac6752b1da073a2e70b7bd1bdf2ac6d3911902",
        "e4d58eede78cf9a85b8d0bfa4a19d112d2a2125465f1390afae700cd20371f61",
    ),
    (
        "discriminating_rotation_arm",
        65537,
        "710e6a6e0008a7722d49620469ca4df4e35a926967443be6d076c763a4c12982",
        "e4d58eede78cf9a85b8d0bfa4a19d112d2a2125465f1390afae700cd20371f61",
    ),
];

fn assert_golden_manifest(scene_name: &str, manifest: &OracleManifest) {
    let &(_, _, exp_verts, exp_interior) = GOLDEN_ORACLE_MANIFESTS
        .iter()
        .find(|&&(name, seed, _, _)| name == scene_name && seed == manifest.seed)
        .unwrap_or_else(|| {
            panic!(
                "missing pinned golden manifest for ({scene_name}, seed={})",
                manifest.seed
            )
        });
    assert_eq!(manifest.script_version, SCENE_FORMAT_VERSION);
    assert_eq!(manifest.oracle_version, super::oracle::ORACLE_VERSION);
    assert_eq!(
        manifest.canonical_vertices_sha256, exp_verts,
        "canonical vertices SHA-256 drifted for ({scene_name}, seed={})",
        manifest.seed
    );
    assert_eq!(
        manifest.interior_sha256, exp_interior,
        "flat-color interior SHA-256 drifted for ({scene_name}, seed={})",
        manifest.seed
    );
}

// ============================================================================
// 2. Monotonic shortest-arc SLERP & identity-at-endpoints self-tests
// ============================================================================

#[test]
fn slerp_is_exact_at_endpoints_shortest_arc_antipodal_monotonic_and_rejects_near_pi() {
    let near_pi = MotionGuardPolicy::v1().near_pi_axis_stability_rad;
    let axes = [
        [1.0, 0.0, 0.0],
        [0.0, 1.0, 0.0],
        [0.0, 0.0, 1.0],
        [0.3, -0.7, 0.65],
    ];
    let angles_deg: [f64; 5] = [0.001, 5.0, 35.0, 74.0, 120.0];

    for axis in axes {
        let q0 = oracle_quat_from_axis_angle_d(axis, 0.0);
        for &deg in &angles_deg {
            let q1 = oracle_quat_from_axis_angle_d(axis, deg.to_radians());
            let q1_neg = [-q1[0], -q1[1], -q1[2], -q1[3]];

            // Exact identity at alpha = 0.0 and 1.0.
            assert_eq!(shortest_arc_slerp_f64(q0, q1, 0.0, near_pi).unwrap(), q0);
            assert_eq!(shortest_arc_slerp_f64(q0, q1, 1.0, near_pi).unwrap(), q1);

            // Monotonic angular progression & antipodal equivalence (`q1` vs `-q1`).
            let mut prev_dist = -1.0f64;
            for step in 0..=16 {
                let a = (step as f64) / 16.0;
                let s_pos = shortest_arc_slerp_f64(q0, q1, a, near_pi).unwrap();
                let s_neg = shortest_arc_slerp_f64(q0, q1_neg, a, near_pi).unwrap();

                // Both must be finite unit quaternions.
                let norm_pos =
                    (s_pos[0].powi(2) + s_pos[1].powi(2) + s_pos[2].powi(2) + s_pos[3].powi(2))
                        .sqrt();
                assert!((norm_pos - 1.0).abs() <= 1e-12);
                assert!(
                    quat_angular_distance_rad_f64(s_pos, s_neg) <= 1e-12,
                    "antipodal -q1 must follow identical shortest arc"
                );

                let dist = quat_angular_distance_rad_f64(q0, s_pos);
                assert!(
                    dist + 1e-12 >= prev_dist,
                    "SLERP angular distance must be monotonic ({dist} < {prev_dist})"
                );
                let expected_dist = a * deg.to_radians();
                assert!(
                    (dist - expected_dist).abs() <= 1e-9,
                    "expected angle {expected_dist}, got {dist}"
                );
                prev_dist = dist;
            }
        }
    }

    // Near-180° unstable axis must be rejected fail-closed!
    let q0 = oracle_quat_from_axis_angle_d([0.0, 1.0, 0.0], 0.0);
    let q179 = oracle_quat_from_axis_angle_d([0.0, 1.0, 0.0], 179.0_f64.to_radians());
    assert_eq!(
        shortest_arc_slerp_f64(q0, q179, 0.5, near_pi),
        Err(InterpSkipReason::UnstableNearPiRotation)
    );

    // Non-finite alpha or quaternion must fail closed.
    assert_eq!(
        shortest_arc_slerp_f64(q0, q0, f64::NAN, near_pi),
        Err(InterpSkipReason::NonFiniteInput)
    );
    assert_eq!(
        shortest_arc_slerp_f64([f64::NAN, 0.0, 0.0, 1.0], q0, 0.5, near_pi),
        Err(InterpSkipReason::NonFiniteInput)
    );

    // Zero-norm or non-unit quaternions MUST fail closed even at alpha == 0.0 and alpha == 1.0!
    for alpha in [0.0, 0.5, 1.0] {
        assert_eq!(
            shortest_arc_slerp_f64([0.0, 0.0, 0.0, 0.0], q0, alpha, near_pi),
            Err(InterpSkipReason::SingularMatrix)
        );
        assert_eq!(
            shortest_arc_slerp_f64(q0, [0.0, 0.0, 0.0, 0.0], alpha, near_pi),
            Err(InterpSkipReason::SingularMatrix)
        );
        assert_eq!(
            shortest_arc_slerp_f64([0.0, 0.0, 0.0, 2.0], q0, alpha, near_pi),
            Err(InterpSkipReason::SingularMatrix)
        );
        assert_eq!(
            shortest_arc_slerp_f64(q0, [0.0, 0.0, 0.0, 0.5], alpha, near_pi),
            Err(InterpSkipReason::SingularMatrix)
        );
    }
}

// ============================================================================
// 3. Matrix decomposition guards: singular, perspective, reflection, shear,
//    billboard, low determinant, residual, non-finite
// ============================================================================

#[test]
fn degenerate_perspective_reflection_shear_and_billboard_matrices_fail_closed() {
    let policy = MotionGuardPolicy::v1();

    // Non-finite matrix.
    let mut nan_mat = identity_mat4_ir();
    nan_mat.rows[0].x = f32::NAN;
    assert_eq!(
        decompose_affine_pose(nan_mat, &policy, false),
        Err(InterpSkipReason::NonFiniteInput)
    );

    // Singular zero-scale column.
    let mut singular = identity_mat4_ir();
    singular.rows[1].y = 0.0;
    assert_eq!(
        decompose_affine_pose(singular, &policy, false),
        Err(InterpSkipReason::SingularMatrix)
    );

    // Perspective-distorted bottom row (`[0, 0, -1, 0]` or `[0.1, 0, 0, 1]`).
    let persp_distorted = Mat4::from_rows([
        Vec4::new(1.0, 0.0, 0.0, 0.0),
        Vec4::new(0.0, 1.0, 0.0, 0.0),
        Vec4::new(0.0, 0.0, 1.0, 0.0),
        Vec4::new(0.0, 0.0, -0.25, 1.0),
    ]);
    assert_eq!(
        decompose_affine_pose(persp_distorted, &policy, false),
        Err(InterpSkipReason::PerspectiveDistortionOrOpaqueProduct)
    );

    // Negative-determinant reflection matrix rejected fail-closed in V1.
    let mut reflected = identity_mat4_ir();
    reflected.rows[0].x = -1.0;
    assert_eq!(
        decompose_affine_pose(reflected, &policy, false),
        Err(InterpSkipReason::NegativeDeterminantReflection)
    );

    // Low normalized basis determinant (< 1e-5, nearly coplanar columns).
    let near_coplanar = Mat4::from_rows([
        Vec4::new(1.0, 1.0, 0.0, 0.0),
        Vec4::new(0.0, 1e-6, 0.0, 0.0),
        Vec4::new(0.0, 0.0, 1.0, 0.0),
        Vec4::new(0.0, 0.0, 0.0, 1.0),
    ]);
    assert_eq!(
        decompose_affine_pose(near_coplanar, &policy, false),
        Err(InterpSkipReason::LowBasisDeterminant)
    );

    // Sheared matrix (det = 1, non-orthogonal columns).
    let sheared = Mat4::from_rows([
        Vec4::new(1.0, 0.2, 0.0, 0.0),
        Vec4::new(0.0, 1.0, 0.0, 0.0),
        Vec4::new(0.0, 0.0, 1.0, 0.0),
        Vec4::new(0.0, 0.0, 0.0, 1.0),
    ]);
    assert_eq!(
        decompose_affine_pose(sheared, &policy, false),
        Err(InterpSkipReason::ShearedMatrix)
    );

    // Large world translation MUST NOT dilute upper-3x3 TRS residual detection!
    // Use a shear just below `max_shear_dot` (1e-3) -> 6e-4, which exceeds
    // `max_trs_residual` (1e-4), paired with a huge translation (10_000.0).
    // With unsplit matrix normalization, 6e-4 / 10_000 = 6e-8 would have slipped
    // past `max_trs_residual`; with split upper-3x3 normalization it is caught!
    let large_trans_perturbed = Mat4::from_rows([
        Vec4::new(1.0, 6e-4, 0.0, 10_000.0),
        Vec4::new(0.0, 1.0, 0.0, -5_000.0),
        Vec4::new(0.0, 0.0, 1.0, 20_000.0),
        Vec4::new(0.0, 0.0, 0.0, 1.0),
    ]);
    assert_eq!(
        decompose_affine_pose(large_trans_perturbed, &policy, false),
        Err(InterpSkipReason::TrsResidualExceeded)
    );

    // Camera view matrix with non-unit scale rejected.
    let mut scaled_cam = identity_mat4_ir();
    scaled_cam.rows[0].x = 1.5;
    scaled_cam.rows[1].y = 1.5;
    scaled_cam.rows[2].z = 1.5;
    assert_eq!(
        decompose_camera_pose_from_view(scaled_cam, &policy),
        Err(InterpSkipReason::ScaleRatioExceeded)
    );

    // Parity flip when reflection is explicitly allowed in a custom policy.
    let mut allow_ref_policy = policy;
    allow_ref_policy.reject_negative_determinant = false;
    let script = scene_discriminating_translation_midpoint(0);
    let (prev_arc, curr_arc) = script.build_snapshot_pair(1, 2, 16_666_667, 33_333_334, false);
    let mut prev_ref = (*prev_arc).clone();
    if let TransformFactorization::Separated {
        ref mut model,
        ref mut captured_mvp,
        ..
    } = prev_ref.draws[0].transform
    {
        model.rows[0].x = -model.rows[0].x;
        *captured_mvp = None;
    }
    let mut scratch = PlannerScratch::new();
    let mut telemetry = InterpTelemetryCounters::new();
    assert_eq!(
        plan_frame_pair(
            Arc::new(prev_ref),
            curr_arc,
            &allow_ref_policy,
            &mut scratch,
            &mut telemetry
        )
        .unwrap_err(),
        InterpSkipReason::ParityOrSignFlip
    );
}

// ============================================================================
// 4. Exhaustive Guard Policy v1 & Matcher rule rejection suite
// ============================================================================

#[test]
fn guard_policy_v1_rejects_every_discontinuity_correspondence_and_hazard_rule() {
    let policy = MotionGuardPolicy::v1();
    let base_script = scene_discriminating_translation_midpoint(0);
    let (base_prev, base_curr) = base_script.build_snapshot_pair(1, 2, 16_666_667, 33_333_334, false);

    let check_reject = |mutate_prev: &dyn Fn(&mut crate::interpolation::scene::FrameSnapshot),
                        mutate_curr: &dyn Fn(&mut crate::interpolation::scene::FrameSnapshot),
                        expected: InterpSkipReason| {
        let mut p = (*base_prev).clone();
        let mut c = (*base_curr).clone();
        mutate_prev(&mut p);
        mutate_curr(&mut c);
        let mut scratch = PlannerScratch::new();
        let mut telemetry = InterpTelemetryCounters::new();
        let res = plan_frame_pair(Arc::new(p), Arc::new(c), &policy, &mut scratch, &mut telemetry);
        assert_eq!(
            res.unwrap_err(),
            expected,
            "expected {expected:?} (telemetry={telemetry:?})"
        );
        assert_eq!(telemetry.skip_count(expected), 1);
        assert_eq!(telemetry.pairs_rejected, 1);
        assert_eq!(telemetry.pairs_accepted, 0);
    };

    // 1. Explicit cut.
    check_reject(&|_| {}, &|c| c.flags.explicit_cut = true, InterpSkipReason::ExplicitCut);

    // 2. Camera rotation > 45 deg.
    check_reject(
        &|_| {},
        &|c| {
            let rot = oracle_compose_trs_d(
                [0.0, 0.0, 0.0],
                oracle_quat_from_axis_angle_d([0.0, 1.0, 0.0], 50.0_f64.to_radians()),
                [1.0, 1.0, 1.0],
            );
            let view = mat4d_to_ir(mat4_inverse_d(rot).unwrap());
            c.camera_view = Some(view);
            if let TransformFactorization::Separated {
                view: ref mut dv,
                captured_mvp: ref mut cap,
                ..
            } = c.draws[0].transform
            {
                *dv = view;
                *cap = None;
            }
        },
        InterpSkipReason::CameraRotationExceeded,
    );

    // 3. Model rotation > 75 deg.
    check_reject(
        &|_| {},
        &|c| {
            let m = oracle_compose_trs_d(
                [1.0, 0.0, -8.0],
                oracle_quat_from_axis_angle_d([0.0, 0.0, 1.0], 80.0_f64.to_radians()),
                [1.0 / 16.0; 3],
            );
            if let TransformFactorization::Separated {
                model: ref mut dm,
                captured_mvp: ref mut cap,
                ..
            } = c.draws[0].transform
            {
                *dm = mat4d_to_ir(m);
                *cap = None;
            }
        },
        InterpSkipReason::ModelRotationExceeded,
    );

    // 4. Camera translation > 1/4 median positive scene depth (median depth ~6 -> 1/4 = 1.5; move 2.0).
    check_reject(
        &|_| {},
        &|c| {
            let cam = oracle_compose_trs_d([2.0, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0], [1.0; 3]);
            let view = mat4d_to_ir(mat4_inverse_d(cam).unwrap());
            c.camera_view = Some(view);
            if let TransformFactorization::Separated {
                view: ref mut dv,
                model: ref mut dm,
                captured_mvp: ref mut cap,
                ..
            } = c.draws[0].transform
            {
                *dv = view;
                // Keep object centered in view so projected travel stays small and
                // camera translation guard specifically triggers!
                *dm = mat4d_to_ir(oracle_compose_trs_d(
                    [2.0, 0.0, -8.0],
                    [0.0, 0.0, 0.0, 1.0],
                    [1.0 / 16.0; 3],
                ));
                *cap = None;
            }
        },
        InterpSkipReason::CameraTranslationExceeded,
    );

    // 5. Projected anchor travel > 1/4 viewport diagonal (400 * 0.25 = 100 px; move x from -1 to +3 at d=4 -> 160 px!).
    check_reject(
        &|_| {},
        &|c| {
            let m = oracle_compose_trs_d([3.0, 0.0, -4.0], [0.0, 0.0, 0.0, 1.0], [1.0 / 16.0; 3]);
            if let TransformFactorization::Separated {
                model: ref mut dm,
                captured_mvp: ref mut cap,
                ..
            } = c.draws[0].transform
            {
                *dm = mat4d_to_ir(m);
                *cap = None;
            }
        },
        InterpSkipReason::ProjectedAnchorTravelExceeded,
    );

    // 6. Long field interval (>3 NTSC / >2 PAL).
    check_reject(
        &|_| {},
        &|c| c.retrace_ordinal = RetraceOrdinal::new(5),
        InterpSkipReason::LongFieldInterval,
    );
    check_reject(
        &|p| p.vi_standard = ViStandard::Pal50,
        &|c| {
            c.vi_standard = ViStandard::Pal50;
            c.retrace_ordinal = RetraceOrdinal::new(4);
        },
        InterpSkipReason::LongFieldInterval,
    );

    // 7. Scale ratio > 2.0.
    check_reject(
        &|_| {},
        &|c| {
            let m = oracle_compose_trs_d([1.0, 0.0, -8.0], [0.0, 0.0, 0.0, 1.0], [3.0 / 16.0; 3]);
            if let TransformFactorization::Separated {
                model: ref mut dm,
                captured_mvp: ref mut cap,
                ..
            } = c.draws[0].transform
            {
                *dm = mat4d_to_ir(m);
                *cap = None;
            }
        },
        InterpSkipReason::ScaleRatioExceeded,
    );

    // 8. Projection change (FOV step) & ortho switch.
    check_reject(
        &|_| {},
        &|c| c.camera_projection = mat4d_to_ir(oracle_perspective_focal_d(1.2, 1.6, 1.0, 64.0)),
        InterpSkipReason::ProjectionChanged,
    );
    check_reject(
        &|_| {},
        &|c| c.camera_key.projection_kind = ProjectionKind::Orthographic,
        InterpSkipReason::ProjectionKindMismatch,
    );

    // 9. Viewport / scissor / layout / ucode family change.
    check_reject(
        &|_| {},
        &|c| c.camera_key.viewport = ViewportBounds::from_pixels(150, 120, 160, 120),
        InterpSkipReason::ViewportOrScissorChanged,
    );
    check_reject(
        &|_| {},
        &|c| c.camera_key.scissor = ScissorRect::from_pixels(0, 0, 300, 240),
        InterpSkipReason::ViewportOrScissorChanged,
    );
    check_reject(
        &|_| {},
        &|c| c.camera_key.pixel_size = PixelSize::Bits32,
        InterpSkipReason::LayoutOrFormatChanged,
    );
    check_reject(
        &|_| {},
        &|c| c.camera_key.ucode_family = KnownGraphicsUcode::F3dEx,
        InterpSkipReason::UcodeFamilyChanged,
    );

    // 10. Billboard, articulated parent hierarchy, cache slot overwrite without lineage,
    //     mixed matrix vertices, unsupported surface (lighting/fog/alpha), opaque product,
    //     MVP verification mismatch.
    check_reject(
        &|_| {},
        &|c| c.draws[0].surface.is_billboard = true,
        InterpSkipReason::BillboardDraw,
    );
    check_reject(
        &|_| {},
        &|c| c.draws[0].parent_id = Some(42),
        InterpSkipReason::ParentHierarchyUnsupported,
    );
    check_reject(
        &|_| {},
        &|c| c.draws[0].surface.has_cache_slot_overwrite_without_lineage = true,
        InterpSkipReason::CacheSlotOverwriteWithoutLineage,
    );
    check_reject(
        &|_| {},
        &|c| c.draws[0].surface.has_mixed_matrix_vertices = true,
        InterpSkipReason::PerspectiveDistortionOrOpaqueProduct,
    );
    check_reject(
        &|_| {},
        &|c| c.draws[0].surface.uses_animated_alpha = true,
        InterpSkipReason::UnsupportedSurfaceFeature,
    );
    check_reject(
        &|_| {},
        &|c| c.draws[0].transform = TransformFactorization::OpaqueProjective,
        InterpSkipReason::PerspectiveDistortionOrOpaqueProduct,
    );
    check_reject(
        &|_| {},
        &|c| {
            if let TransformFactorization::Separated {
                captured_mvp: ref mut cap,
                ..
            } = c.draws[0].transform
            {
                *cap = Some(identity_mat4_ir());
            }
        },
        InterpSkipReason::MvpFactorizationMismatch,
    );

    // B1: Per-draw view matrix diverging from snapshot `camera_view` MUST fail
    // closed with `DrawViewMatrixMismatch` even when `snapshot.camera_view` is unchanged.
    check_reject(
        &|_| {},
        &|c| {
            let rogue_cam = oracle_compose_trs_d(
                [0.25, 0.0, 0.0],
                oracle_quat_from_axis_angle_d([0.0, 1.0, 0.0], 5.0_f64.to_radians()),
                [1.0, 1.0, 1.0],
            );
            let rogue_view = mat4d_to_ir(mat4_inverse_d(rogue_cam).unwrap());
            if let TransformFactorization::Separated {
                view: ref mut dv,
                captured_mvp: ref mut cap,
                ..
            } = c.draws[0].transform
            {
                *dv = rogue_view;
                *cap = None;
            }
        },
        InterpSkipReason::DrawViewMatrixMismatch,
    );

    // 11. Correspondence: duplicate ambiguous draw key, unmatched draw (spawn & despawn),
    //     vertex/topology hash collision with different payload, reordered draw without proof.
    check_reject(
        &|p| {
            let dup = p.draws[0].clone();
            p.draws.push(dup);
        },
        &|c| {
            let dup = c.draws[0].clone();
            c.draws.push(dup);
        },
        InterpSkipReason::AmbiguousDuplicateDrawKey,
    );
    // Spawn (new draw in curr missing from prev).
    check_reject(
        &|_| {},
        &|c| {
            let mut extra = c.draws[0].clone();
            extra.id.call_site_hash ^= 0x9999;
            c.draws.push(extra);
        },
        InterpSkipReason::UnmatchedDraw,
    );
    // Despawn (draw present in prev missing from curr).
    check_reject(
        &|p| {
            let mut extra = p.draws[0].clone();
            extra.id.call_site_hash ^= 0x8888;
            p.draws.push(extra);
        },
        &|_| {},
        InterpSkipReason::UnmatchedDraw,
    );
    check_reject(
        &|_| {},
        &|c| {
            // Mutate vertex payload while keeping DrawTransformId identical to test full structural verification!
            c.draws[0].local_vertices[0].position[0] += 1;
        },
        InterpSkipReason::MeshTopologyOrVertexChanged,
    );
    check_reject(
        &|p| p.draws[0].surface.order_independent_opaque = false,
        &|c| {
            c.draws[0].surface.order_independent_opaque = false;
            c.draws[0].draw_order += 1;
        },
        InterpSkipReason::DrawOrderChangedWithoutProof,
    );

    // 12. Depth, feedback, protected overlay, clear seed, interlaced, control breaks.
    check_reject(
        &|_| {},
        &|c| c.camera_key.depth_regime = DepthRegime::SharedOrAliasedZ,
        InterpSkipReason::DepthRegimeUnsupportedOrChanged,
    );
    check_reject(
        &|_| {},
        &|c| c.flags.has_sampled_render_target_feedback = true,
        InterpSkipReason::FramebufferFeedbackOrReadAfterWrite,
    );
    check_reject(
        &|_| {},
        &|c| c.flags.has_cpu_overlay_patch = true,
        InterpSkipReason::ProtectedOverlayHazard,
    );
    check_reject(
        &|_| {},
        &|c| c.flags.has_translucent_or_mixed_order_hud = true,
        InterpSkipReason::ProtectedOverlayHazard,
    );
    check_reject(
        &|_| {},
        &|c| c.flags.has_clear_seed = false,
        InterpSkipReason::MissingClearSeedOrPreviousFrameDep,
    );
    check_reject(
        &|_| {},
        &|c| c.flags.field_parity = Some(FieldParity::Odd),
        InterpSkipReason::InterlacedFieldDeclined,
    );
    check_reject(
        &|_| {},
        &|c| c.epoch = SceneEpoch::new(2),
        InterpSkipReason::StaleEpochOrSettingsChanged,
    );
    check_reject(
        &|_| {},
        &|c| c.flags.capture_limit_latched = true,
        InterpSkipReason::CaptureBudgetExceeded,
    );
    check_reject(
        &|_| {},
        &|c| c.flags.rollback_or_state_load = true,
        InterpSkipReason::RollbackOrDeviceReset,
    );
    check_reject(
        &|_| {},
        &|c| c.flags.fallback_or_lle_occurred = true,
        InterpSkipReason::FallbackOrLleOccurred,
    );
    check_reject(
        &|_| {},
        &|c| c.retrace_ordinal = RetraceOrdinal::new(1),
        InterpSkipReason::OrdinalGap,
    );
    check_reject(
        &|_| {},
        &|c| c.emulated_timestamp_ns = 16_666_667,
        InterpSkipReason::NonMonotonicTimestamp,
    );

    // 13. Clip W too small & frustum plane crossing.
    check_reject(
        &|_| {},
        &|c| {
            // Place object right on camera plane (z = 0 -> w = 0 <= 1e-6).
            let m = oracle_compose_trs_d([0.0, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0], [1.0 / 16.0; 3]);
            if let TransformFactorization::Separated {
                model: ref mut dm,
                captured_mvp: ref mut cap,
                ..
            } = c.draws[0].transform
            {
                *dm = mat4d_to_ir(m);
                *cap = None;
            }
        },
        InterpSkipReason::ClipWTooSmall,
    );
    check_reject(
        &|_| {},
        &|c| {
            // Outside right frustum plane (`x = 5, d = 4 -> ndc_x = 1.25 > 1.0`).
            let m = oracle_compose_trs_d([5.0, 0.0, -4.0], [0.0, 0.0, 0.0, 1.0], [1.0 / 16.0; 3]);
            if let TransformFactorization::Separated {
                model: ref mut dm,
                captured_mvp: ref mut cap,
                ..
            } = c.draws[0].transform
            {
                *dm = mat4d_to_ir(m);
                *cap = None;
            }
        },
        InterpSkipReason::FrustumPlaneCrossing,
    );
}

#[test]
fn valid_hardware_zero_pixel_noop_draws_are_preserved_never_rejected() {
    let policy = MotionGuardPolicy::v1();
    let script = scene_discriminating_translation_midpoint(1);
    let (prev_arc, curr_arc) = script.build_snapshot_pair(1, 2, 16_666_667, 33_333_334, true);

    let mut prev = (*prev_arc).clone();
    let mut curr = (*curr_arc).clone();

    // Add an empty / culled 0-pixel draw to `curr` only (reversed or fully
    // scissored primitive is a valid hardware 0-pixel no-op!).
    let mut culled = curr.draws[0].clone();
    culled.id.call_site_hash = 0xcafe_0001;
    culled.surface.is_empty_or_culled = true;
    culled.local_triangles.clear();
    curr.draws.push(culled);

    // Also add a reversed-order empty draw in `prev` only.
    let mut empty_prev = prev.draws[0].clone();
    empty_prev.id.call_site_hash = 0xcafe_0002;
    empty_prev.surface.is_empty_or_culled = true;
    prev.draws.push(empty_prev);

    let mut scratch = PlannerScratch::new();
    let mut telemetry = InterpTelemetryCounters::new();
    let pair = plan_frame_pair(
        Arc::new(prev),
        Arc::new(curr),
        &policy,
        &mut scratch,
        &mut telemetry,
    )
    .expect("valid 0-pixel hardware no-ops must never fail planning");
    assert_eq!(pair.matched_draw_count(), 1);
    assert_eq!(pair.zero_pixel_noop_draws(), 1);
    assert_eq!(telemetry.zero_pixel_noop_draws_preserved, 1);
}

#[test]
fn combined_mv_mode_interpolates_rigid_eye_space_without_inferring_camera_pose() {
    let policy = MotionGuardPolicy::v1();
    let script = scene_discriminating_translation_midpoint(17);
    let (prev_arc, curr_arc) = script.build_snapshot_pair(1, 2, 16_666_667, 33_333_334, true);

    let mut prev = (*prev_arc).clone();
    let mut curr = (*curr_arc).clone();
    prev.camera_view = None;
    curr.camera_view = None;

    for snap in [&mut prev, &mut curr] {
        if let TransformFactorization::Separated {
            projection, model, ..
        } = snap.draws[0].transform
        {
            snap.draws[0].transform = TransformFactorization::CombinedMv {
                projection,
                modelview: model,
            };
        }
    }

    let mut scratch = PlannerScratch::new();
    let mut telemetry = InterpTelemetryCounters::new();
    let pair = plan_frame_pair(
        Arc::new(prev),
        Arc::new(curr),
        &policy,
        &mut scratch,
        &mut telemetry,
    )
    .expect("rigid CombinedMv must be accepted");

    let mid = pair
        .evaluate_reconstructed(RationalAlpha::try_new(1, 2).unwrap(), OverlayRevision::new(2))
        .unwrap();
    assert_eq!(mid.camera_view, None);
    let mean_x: f64 = mid.draws[0]
        .projected_vertices
        .iter()
        .map(|v| v.screen_x)
        .sum::<f64>()
        / (mid.draws[0].projected_vertices.len() as f64);
    assert!((mean_x - 160.0).abs() <= 1.0 / 64.0);
}

// ============================================================================
// 5. Cadence state machine, multi-subframe phase scheduler & 10-min virtual
//    clock simulation (§3 Time model & §5.2 Cadence)
// ============================================================================

#[test]
fn cadence_state_machine_locks_at_20_30_60_ntsc_and_25_50_pal_handles_hud_only_hold_and_variable_cadence() {
    let policy = MotionGuardPolicy::v1();

    // Test NTSC 20/30/60 Hz (3/2/1 retraces per scene) and PAL 25/50 Hz (2/1).
    // Over 1 locked second at 120 Hz host:
    //   60 Hz -> 60 endpoints (gcd(120,60)=60), 60 interior
    //   30 Hz -> 30 endpoints (gcd(120,30)=30), 90 interior
    //   20 Hz -> 20 endpoints (gcd(120,20)=20), 100 interior
    //   50 Hz -> 10 endpoints (gcd(120,50)=10), 110 interior
    //   25 Hz -> 5 endpoints  (gcd(120,25)=5),  115 interior
    let cases = [
        (ViStandard::Ntsc60, 1u64, 16_666_667u64, 120u32, 60u32, 60usize),
        (ViStandard::Ntsc60, 2u64, 16_666_667u64, 120u32, 30u32, 90usize),
        (ViStandard::Ntsc60, 3u64, 16_666_667u64, 120u32, 20u32, 100usize),
        (ViStandard::Pal50, 1u64, 20_000_000u64, 120u32, 50u32, 110usize),
        (ViStandard::Pal50, 2u64, 20_000_000u64, 120u32, 25u32, 115usize),
    ];

    for (std, stride, field_ns, host_hz, src_hz, expected_interior) in cases {
        let mut sm = CadenceStateMachine::new(true);
        let mut locked_at_field = None;
        for field in 1..=30u64 {
            let changed = (field - 1).is_multiple_of(stride);
            let obs = sm.observe_field(
                RetraceOrdinal::new(field),
                field * field_ns,
                changed,
                std,
                &policy,
            );
            if matches!(obs, CadenceObservation::LockedIntervalAccepted { .. })
                && locked_at_field.is_none()
            {
                locked_at_field = Some(field);
            }
        }
        // Locks exactly on the 4th scene commit (3 consecutive equal intervals).
        assert_eq!(locked_at_field, Some(1 + 3 * stride));
        assert!(sm.is_locked());
        assert!(sm.recent_intervals().len() <= 8);

        // Verify 1 locked second of HostPhasePacer against independent integer oracle.
        let mut pacer = HostPhasePacer::try_new(host_hz, src_hz).unwrap();
        let mut emitted = Vec::new();
        for _ in 0..src_hz {
            emitted.extend(pacer.advance_source_interval());
        }
        assert_eq!(emitted.len(), host_hz as usize);

        let oracle_slots = oracle_integer_rational_slots(
            u64::from(host_hz),
            u64::from(src_hz),
            u64::from(src_hz),
        );
        assert_eq!(emitted.len(), oracle_slots.len());
        for (got, &(exp_idx, exp_num, exp_den)) in emitted.iter().zip(oracle_slots.iter()) {
            assert_eq!(got.slot_index, exp_idx);
            assert_eq!(got.alpha.numerator(), exp_num);
            assert_eq!(got.alpha.denominator(), exp_den);
        }

        // Verify exact interior slot count for EVERY rate (both NTSC integer and PAL rational).
        let interior_count = emitted.iter().filter(|s| s.alpha.is_interior()).count();
        assert_eq!(
            interior_count, expected_interior,
            "src_hz={src_hz} -> host_hz={host_hz} expected {expected_interior} interior slots, got {interior_count}"
        );

        // Cross-check integer rates against existing `SubframeScheduler`.
        if host_hz % src_hz == 0 {
            let mut legacy = SubframeScheduler::try_new(FrameRateTarget::Hz120, src_hz).unwrap();
            let mut pacer2 = HostPhasePacer::try_new(host_hz, src_hz).unwrap();
            for _ in 0..10 {
                let a = legacy.next_guest_tick();
                let b = pacer2.advance_source_interval();
                assert_eq!(a.len(), b.len());
                for (la, sb) in a.iter().zip(b.iter()) {
                    assert!((la.get() - sb.alpha.to_interpolation_alpha().get()).abs() <= 1e-6);
                }
            }
        }
    }

    // Verify PAL 25 Hz and 50 Hz exact 24 host slots over 5 and 10 intervals respectively!
    let mut p25 = HostPhasePacer::try_new(120, 25).unwrap();
    let slots_25: usize = (0..5).map(|_| p25.advance_source_interval().len()).sum();
    assert_eq!(slots_25, 24);
    let mut p50 = HostPhasePacer::try_new(120, 50).unwrap();
    let slots_50: usize = (0..10).map(|_| p50.advance_source_interval().len()).sum();
    assert_eq!(slots_50, 24);

    // Variable 2/3 interval must break lock cleanly and re-prime!
    let mut sm = CadenceStateMachine::new(true);
    let field_ns = 16_666_667u64;
    let mut field = 1u64;
    // Lock at 30 Hz (stride 2).
    for _ in 0..4 {
        let _ = sm.observe_field(
            RetraceOrdinal::new(field),
            field * field_ns,
            true,
            ViStandard::Ntsc60,
            &policy,
        );
        field += 1;
        let _ = sm.observe_field(
            RetraceOrdinal::new(field),
            field * field_ns,
            false,
            ViStandard::Ntsc60,
            &policy,
        );
        field += 1;
    }
    assert!(sm.is_locked());
    // Now delay one extra field (stride 3 -> variable 2/3 cadence).
    let _ = sm.observe_field(
        RetraceOrdinal::new(field),
        field * field_ns,
        false,
        ViStandard::Ntsc60,
        &policy,
    );
    field += 1;
    let obs = sm.observe_field(
        RetraceOrdinal::new(field),
        field * field_ns,
        true,
        ViStandard::Ntsc60,
        &policy,
    );
    assert_eq!(
        obs,
        CadenceObservation::ResetRequired {
            reason: InterpSkipReason::StationarySceneHold
        }
    );
    assert!(matches!(sm.state(), CadenceState::Priming { .. }));

    // Direct test of `Locked -> CadenceNotLocked`: lock at 30 Hz (stride 2),
    // then deliver an early scene change on stride 1 (while still Locked) and
    // also test >2% duration jitter at the same stride -> both MUST return
    // `ResetRequired { reason: CadenceNotLocked }` and transition to `Priming`.
    let mut sm_short = CadenceStateMachine::new(true);
    let mut f = 1u64;
    for _ in 0..4 {
        let _ = sm_short.observe_field(
            RetraceOrdinal::new(f),
            f * field_ns,
            true,
            ViStandard::Ntsc60,
            &policy,
        );
        f += 1;
        let _ = sm_short.observe_field(
            RetraceOrdinal::new(f),
            f * field_ns,
            false,
            ViStandard::Ntsc60,
            &policy,
        );
        f += 1;
    }
    assert!(sm_short.is_locked());
    // Scene change arrives on next field (stride 2 -> stride 1 jump from Locked!).
    // First deliver a normal stride-2 commit to stay Locked, then immediate stride-1!
    let locked_obs = sm_short.observe_field(
        RetraceOrdinal::new(f),
        f * field_ns,
        true,
        ViStandard::Ntsc60,
        &policy,
    );
    assert!(matches!(
        locked_obs,
        CadenceObservation::LockedIntervalAccepted {
            interval_retraces: 2,
            ..
        }
    ));
    f += 1;
    let early_obs = sm_short.observe_field(
        RetraceOrdinal::new(f),
        f * field_ns,
        true,
        ViStandard::Ntsc60,
        &policy,
    );
    assert_eq!(
        early_obs,
        CadenceObservation::ResetRequired {
            reason: InterpSkipReason::CadenceNotLocked
        }
    );
    assert_eq!(
        sm_short.state(),
        CadenceState::Priming {
            consecutive_equal: 1,
            candidate_retraces: Some(1)
        }
    );
}

#[test]
fn ten_minute_virtual_clock_and_vrr_deadlines_have_zero_drift_monotonic_clamping_and_no_bursts() {
    // 10 minutes at 120 Hz = 72,000 host slots across 25 Hz PAL (15,000 source intervals).
    let mut pacer = HostPhasePacer::try_new(120, 25).unwrap();
    let mut total_slots = 0u64;
    for _ in 0..15_000 {
        let slots = pacer.advance_source_interval();
        for w in slots.windows(2) {
            assert!(w[0].alpha < w[1].alpha, "alphas must be strictly increasing");
            assert_eq!(w[1].slot_index, w[0].slot_index + 1);
        }
        total_slots += slots.len() as u64;
    }
    assert_eq!(total_slots, 72_000);
    assert_eq!(pacer.slot_index(), 72_000);

    // Skipping expired host ticks advances phase cleanly without emitting catch-up burst.
    let mut pacer_skip = HostPhasePacer::try_new(120, 30).unwrap();
    pacer_skip.skip_expired_slots(2);
    let after_skip = pacer_skip.advance_source_interval();
    assert_eq!(after_skip.len(), 2);
    assert_eq!(after_skip[0].alpha, RationalAlpha::try_new(3, 4).unwrap());
    assert_eq!(after_skip[1].alpha, RationalAlpha::ONE);

    // VRR fractional deadlines via ActivePairTimeline: strictly monotonic clamping,
    // zero extrapolation, overtake detection, late hold, no guest-clock coupling.
    let mut tl = ActivePairTimeline::try_new(100_000_000, 133_333_333, 200_000_000).unwrap();
    // Before origin -> clamps to exact 0.
    assert_eq!(tl.evaluate_deadline(199_000_000).unwrap(), RationalAlpha::ZERO);
    // VRR irregular deadlines (e.g. 144 Hz / 96 Hz / jittered display).
    let a1 = tl.evaluate_deadline(207_000_000).unwrap();
    let a2 = tl.evaluate_deadline(216_666_666).unwrap();
    let a3 = tl.evaluate_deadline(228_500_000).unwrap();
    let a4 = tl.evaluate_deadline(233_333_333).unwrap();
    let a5 = tl.evaluate_deadline(245_000_000).unwrap(); // late hold -> clamps to 1, never extrapolates!
    assert!(a1.is_interior() && a2.is_interior() && a3.is_interior());
    assert!(a1 < a2 && a2 < a3 && a3 < a4);
    assert_eq!(a4, RationalAlpha::ONE);
    assert_eq!(a5, RationalAlpha::ONE);
    assert!(tl.is_late_hold(245_000_000));
    assert!(tl.is_overtaken_by(220_000_000));
    assert!(!tl.is_overtaken_by(233_333_333));
    // Rewinding deadline fails closed.
    assert_eq!(
        tl.evaluate_deadline(240_000_000),
        Err(InterpSkipReason::NonMonotonicTimestamp)
    );
}

#[test]
fn motion_planner_off_invariance_hud_only_preservation_and_zero_guest_rdram_mutation() {
    let policy = MotionGuardPolicy::v1();
    let script = scene_discriminating_translation_midpoint(0);

    // 1. Off mode does zero snapshot storage and returns MotionDisabled.
    let mut off_planner = MotionPlanner::new(false, policy);
    let (prev, curr) = script.build_snapshot_pair(1, 2, 16_666_667, 33_333_334, true);
    assert_eq!(
        off_planner.ingest_snapshot(prev.clone()),
        PlannerIngestOutcome::BypassedDisabled
    );
    assert_eq!(
        off_planner.ingest_snapshot(curr.clone()),
        PlannerIngestOutcome::BypassedDisabled
    );
    assert!(off_planner.active_pair().is_none());
    assert_eq!(
        off_planner.evaluate_active(RationalAlpha::try_new(1, 2).unwrap()),
        Err(InterpSkipReason::MotionDisabled)
    );
    assert_eq!(off_planner.telemetry().pairs_evaluated, 0);

    // 2. Guarded3d mode locks at 30 Hz (2 retraces/scene), preserves active pair
    //    across HUD-only / duplicate VI fields, and never mutates guest RDRAM.
    let rdram = vec![0x5au8; 64 * 1024];
    let rdram_hash_before = Sha256::digest(&rdram);

    let mut planner = MotionPlanner::new(true, policy);
    let field_ns = 16_666_667u64;
    let mut retrace = 1u64;
    let mut task_seq = 1u64;
    let mut overlay_rev = 1u64;

    // Feed 5 distinct 30 Hz scenes with alternating poses & rotating physical buffers.
    for step in 0..5u64 {
        let is_curr = step % 2 == 1;
        let phys_addr = if step % 2 == 0 { 0x10_0000 } else { 0x14_0000 };
        let snap_a = Arc::new(script.build_snapshot_at_endpoint(
            is_curr,
            TaskSeq::new(task_seq),
            RetraceOrdinal::new(retrace),
            retrace * field_ns,
            ViSwapCount::new(step + 1),
            OverlayRevision::new(overlay_rev),
            phys_addr,
            true,
        ));
        let out_a = planner.ingest_snapshot(snap_a);
        if step < 3 {
            assert!(matches!(out_a, PlannerIngestOutcome::PrimingOrReset { .. }));
        } else {
            assert_eq!(out_a, PlannerIngestOutcome::PairAccepted { matched_draws: 1 });
        }
        retrace += 1;
        task_seq += 1;
        overlay_rev += 1;

        // Intermediate duplicate VI field with CHANGED HUD overlay revision and
        // same 3D scene -> must preserve active pair without resetting origin!
        let snap_hud_only = Arc::new(script.build_snapshot_at_endpoint(
            is_curr,
            TaskSeq::new(task_seq),
            RetraceOrdinal::new(retrace),
            retrace * field_ns,
            ViSwapCount::new(step + 1),
            OverlayRevision::new(overlay_rev),
            phys_addr,
            true,
        ));
        let out_hud = planner.ingest_snapshot(snap_hud_only);
        assert_eq!(
            out_hud,
            PlannerIngestOutcome::PreservedActivePair {
                latest_overlay_rev: OverlayRevision::new(overlay_rev)
            }
        );
        if step >= 3 {
            let sample = planner
                .evaluate_active(RationalAlpha::try_new(1, 2).unwrap())
                .expect("active pair remains valid across HUD-only update");
            assert_eq!(sample.overlay_rev, OverlayRevision::new(overlay_rev));
        }
        retrace += 1;
        task_seq += 1;
        overlay_rev += 1;
    }

    assert_eq!(planner.cadence_state(), CadenceState::Locked {
        interval_retraces: 2,
        interval_duration_ns: 2 * field_ns,
    });

    // Stationary run beyond locked interval enters Hold and sleeps.
    let stationary = Arc::new(script.build_snapshot_at_endpoint(
        false,
        TaskSeq::new(task_seq),
        RetraceOrdinal::new(retrace),
        retrace * field_ns,
        ViSwapCount::new(5),
        OverlayRevision::new(overlay_rev),
        0x10_0000,
        true,
    ));
    assert_eq!(
        planner.ingest_snapshot(stationary),
        PlannerIngestOutcome::HoldCurrent {
            reason: InterpSkipReason::StationarySceneHold
        }
    );
    assert!(planner.active_pair().is_none());

    let rdram_hash_after = Sha256::digest(&rdram);
    assert_eq!(rdram_hash_before, rdram_hash_after);
}

// ============================================================================
// 6. Oracle Self-Tests (Deliberate Bad Implementations / Mutation Kills, §5.2)
// ============================================================================

#[test]
fn oracle_self_tests_kill_every_deliberate_bad_implementation() {
    let script = scene_discriminating_translation_midpoint(0);
    let truth_mid = script.oracle_render_framebuffer(0.5, true);
    let truth_prev = script.oracle_render_framebuffer(0.0, true);
    let truth_curr = script.oracle_render_framebuffer(1.0, true);

    // Sanity: exact truth passes its own verifier!
    truth_mid
        .verify_candidate_against_truth(&truth_mid.rgba, script.clear_rgba)
        .expect("exact truth must pass");

    // Mutation 1: Frozen interior frame (repeating prev or curr at alpha = 0.5).
    assert!(
        truth_mid
            .verify_candidate_against_truth(&truth_prev.rgba, script.clear_rgba)
            .is_err(),
        "Mutation 1a (frozen prev) MUST fail interior verifier"
    );
    assert!(
        truth_mid
            .verify_candidate_against_truth(&truth_curr.rgba, script.clear_rgba)
            .is_err(),
        "Mutation 1b (frozen curr) MUST fail interior verifier"
    );

    // Mutation 2: Screen-space LERP (renders marker at 150 px instead of 160 px).
    let mut bad_screen_lerp_fb =
        OracleFramebuffer::cleared(script.width as usize, script.height as usize, script.clear_rgba);
    let p0 = script.oracle_project_all(0.0);
    let p1 = script.oracle_project_all(1.0);
    let lerped_verts: Vec<_> = p0[0]
        .iter()
        .zip(p1[0].iter())
        .map(|(a, b)| {
            let mut m = *a;
            m.screen_x = 0.5 * (a.screen_x + b.screen_x);
            m.screen_y = 0.5 * (a.screen_y + b.screen_y);
            m.normalized_z = 0.5 * (a.normalized_z + b.normalized_z);
            m
        })
        .collect();
    for &[i0, i1, i2] in &script.objects[0].local_triangles {
        bad_screen_lerp_fb.rasterize_triangle(
            lerped_verts[usize::from(i0)],
            lerped_verts[usize::from(i1)],
            lerped_verts[usize::from(i2)],
            script.objects[0].color_rgba,
            1,
        );
    }
    if let Some((ulx, uly, lrx, lry, color)) = script.hud_curr_rect {
        bad_screen_lerp_fb.paint_hud_rect(ulx, uly, lrx, lry, color, 0xffff);
    }
    assert!(
        truth_mid
            .verify_candidate_against_truth(&bad_screen_lerp_fb.rgba, script.clear_rgba)
            .is_err(),
        "Mutation 2 (screen-space LERP) MUST fail interior verifier"
    );

    // Mutation 3: Wrong matrix transpose (feeding N64 row-vector Mtx without transposing).
    let model_col = script.objects[0].prev_pose.to_mat4_d();
    let wire_bytes = oracle_encode_n64_mtx_bytes(model_col);
    let correct_col = oracle_decode_n64_mtx_bytes_column_d(&wire_bytes);
    let wrong_untransposed = mat4_transpose_d(correct_col);
    let vp = script.oracle_viewport();
    let v_ok = oracle_project_point_d(
        [0.0, 0.0, 0.0],
        mat4_mul_d(script.projection_d, correct_col),
        vp,
    );
    let v_bad = oracle_project_point_d(
        [0.0, 0.0, 0.0],
        mat4_mul_d(script.projection_d, wrong_untransposed),
        vp,
    );
    assert!(
        !v_bad.screen_x.is_finite() || (v_ok.screen_x - v_bad.screen_x).abs() > 1.0,
        "Mutation 3 (wrong transpose) MUST diverge from oracle projection"
    );

    // Mutation 4: Reused old Z / depth-order inversion on occluded markers.
    let occ_script = scene_translated_camera_and_occluded_markers(0);
    let occ_truth = occ_script.oracle_render_framebuffer(0.5, true);
    let mut occ_bad_z = OracleFramebuffer::cleared(
        occ_script.width as usize,
        occ_script.height as usize,
        occ_script.clear_rgba,
    );
    let occ_proj = occ_script.oracle_project_all(0.5);
    // Draw far marker with artificially near depth (simulating stale Z reuse).
    for (obj_idx, (obj, verts)) in occ_script.objects.iter().zip(occ_proj.iter()).enumerate() {
        for &[i0, i1, i2] in &obj.local_triangles {
            let mut a = verts[usize::from(i0)];
            let mut b = verts[usize::from(i1)];
            let mut c = verts[usize::from(i2)];
            if obj_idx == 1 {
                a.normalized_z = 0.01;
                b.normalized_z = 0.01;
                c.normalized_z = 0.01;
            }
            occ_bad_z.rasterize_triangle(a, b, c, obj.color_rgba, obj.object_id);
        }
    }
    if let Some((ulx, uly, lrx, lry, color)) = occ_script.hud_curr_rect {
        occ_bad_z.paint_hud_rect(ulx, uly, lrx, lry, color, 0xffff);
    }
    assert!(
        occ_truth
            .verify_candidate_against_truth(&occ_bad_z.rgba, occ_script.clear_rgba)
            .is_err(),
        "Mutation 4 (stale Z / depth inversion) MUST fail interior verifier"
    );

    // Mutation 5: Shifted one protected HUD byte.
    let mut bad_hud = truth_mid.rgba.clone();
    let protected_mask: Vec<bool> = truth_curr.object_id.iter().map(|&id| id == 0xffff).collect();
    assert!(
        OracleFramebuffer::verify_protected_mask(&bad_hud, &truth_curr.rgba, &protected_mask)
            .is_ok()
    );
    let first_hud_px = protected_mask.iter().position(|&b| b).unwrap();
    bad_hud[first_hud_px][0] ^= 0x01;
    assert!(
        OracleFramebuffer::verify_protected_mask(&bad_hud, &truth_curr.rgba, &protected_mask)
            .is_err(),
        "Mutation 5 (single flipped protected HUD byte) MUST fail protected mask check"
    );

    // Mutation 6: Omitted cut detection (smearing across cut corridor leaves
    // residual pixels outside curr's silhouette!).
    let residuals_clean =
        OracleFramebuffer::count_cut_corridor_residuals(&truth_curr.rgba, &truth_curr, script.clear_rgba);
    assert_eq!(residuals_clean, 0);
    let residuals_smeared =
        OracleFramebuffer::count_cut_corridor_residuals(&truth_mid.rgba, &truth_curr, script.clear_rgba);
    assert!(
        residuals_smeared > 0,
        "Mutation 6 (omitted cut smearing into corridor) MUST produce >0 corridor residuals"
    );

    // Mutation 7: Dropped joint / topology change without refusal.
    let mut bad_script_prev = (*script.build_snapshot_pair(1, 2, 16_666_667, 33_333_334, true).0).clone();
    let bad_script_curr = (*script.build_snapshot_pair(1, 2, 16_666_667, 33_333_334, true).1).clone();
    bad_script_prev.draws[0].local_triangles.pop();
    bad_script_prev.draws[0].id = DrawTransformId::from_geometry(
        bad_script_prev.draws[0].id.call_site_hash,
        MatrixStackRole::ModelFromView,
        &bad_script_prev.draws[0].local_vertices,
        &bad_script_prev.draws[0].local_triangles,
        TriangleWinding::Ccw,
        bad_script_prev.draws[0].id.material_hash,
        1,
    );
    let mut scratch = PlannerScratch::new();
    let mut telemetry = InterpTelemetryCounters::new();
    assert!(
        plan_frame_pair(
            Arc::new(bad_script_prev),
            Arc::new(bad_script_curr),
            &MotionGuardPolicy::v1(),
            &mut scratch,
            &mut telemetry
        )
        .is_err(),
        "Mutation 7 (dropped topology) MUST be refused"
    );

    // Mutation 8: Duplicated endpoint timestamp / non-monotonic phase.
    let mut tl = ActivePairTimeline::try_new(10_000_000, 26_666_667, 100_000_000).unwrap();
    let _ = tl.evaluate_deadline(110_000_000).unwrap();
    assert!(
        tl.evaluate_deadline(105_000_000).is_err(),
        "Mutation 8 (rewound timestamp) MUST fail closed"
    );

    // Mutation 9: Replacing all draws with fallback on a positive case fails
    // active interior submission check.
    let mut fallback_planner = MotionPlanner::new(false, MotionGuardPolicy::v1());
    let (p, c) = script.build_snapshot_pair(1, 2, 16_666_667, 33_333_334, true);
    let _ = fallback_planner.ingest_snapshot(p);
    let _ = fallback_planner.ingest_snapshot(c);
    assert_eq!(
        fallback_planner.telemetry().subframes_planned,
        0,
        "Mutation 9 (fallback-only) produces 0 planned interior subframes and fails positive-case gate"
    );

    // Silence unused helper warnings on edge types if any.
    let _ = (
        ScriptPose::identity(),
        LocalVertex {
            position: [0, 0, 0],
            st: [0, 0],
            rgba_or_normal: [0, 0, 0, 255],
        },
        RawS15_16Matrix::from_column_mat4(mat4d_to_ir(mat4_identity_d())),
    );
}

#[test]
fn duplicate_offbeat_field_with_latched_hazard_drops_active_pair_instead_of_preserving() {
    let policy = MotionGuardPolicy::v1();
    let script = scene_discriminating_translation_midpoint(0);
    let field_ns = 16_666_667u64;

    type HazardMutator = fn(&mut crate::interpolation::scene::FrameSnapshot);
    let hazards: [(&str, HazardMutator, InterpSkipReason); 6] = [
        (
            "translucent_hud",
            |s| s.flags.has_translucent_or_mixed_order_hud = true,
            InterpSkipReason::ProtectedOverlayHazard,
        ),
        (
            "cpu_overlay_patch",
            |s| s.flags.has_cpu_overlay_patch = true,
            InterpSkipReason::ProtectedOverlayHazard,
        ),
        (
            "fallback_lle",
            |s| s.flags.fallback_or_lle_occurred = true,
            InterpSkipReason::FallbackOrLleOccurred,
        ),
        (
            "capture_limit",
            |s| s.flags.capture_limit_latched = true,
            InterpSkipReason::CaptureBudgetExceeded,
        ),
        (
            "read_after_write",
            |s| s.flags.has_read_after_write = true,
            InterpSkipReason::FramebufferFeedbackOrReadAfterWrite,
        ),
        (
            "interlaced",
            |s| s.flags.is_interlaced_serrated = true,
            InterpSkipReason::InterlacedFieldDeclined,
        ),
    ];

    for (label, mutate, expected_reason) in &hazards {
        let mut planner = MotionPlanner::new(true, policy);
        let mut retrace = 1u64;
        let mut task_seq = 1u64;
        // Lock at 30 Hz (stride 2) and establish an active pair on step 3.
        for step in 0..4u64 {
            let is_curr = step % 2 == 1;
            let snap = Arc::new(script.build_snapshot_at_endpoint(
                is_curr,
                TaskSeq::new(task_seq),
                RetraceOrdinal::new(retrace),
                retrace * field_ns,
                ViSwapCount::new(step + 1),
                OverlayRevision::new(task_seq),
                0x10_0000,
                true,
            ));
            let _ = planner.ingest_snapshot(snap);
            retrace += 1;
            task_seq += 1;

            if step < 3 {
                let dup_clean = Arc::new(script.build_snapshot_at_endpoint(
                    is_curr,
                    TaskSeq::new(task_seq),
                    RetraceOrdinal::new(retrace),
                    retrace * field_ns,
                    ViSwapCount::new(step + 1),
                    OverlayRevision::new(task_seq),
                    0x10_0000,
                    true,
                ));
                assert!(matches!(
                    planner.ingest_snapshot(dup_clean),
                    PlannerIngestOutcome::PreservedActivePair { .. }
                ));
                retrace += 1;
                task_seq += 1;
            }
        }
        assert!(
            planner.active_pair().is_some(),
            "{label}: planner must have an active pair before off-beat hazard"
        );

        // Now deliver an off-beat duplicate 3D field (identical 3D pose!) with
        // the newly latched hazard flag: MUST NOT return PreservedActivePair;
        // MUST drop active_pair and return PairRejected { reason }!
        let mut hazard_dup = script.build_snapshot_at_endpoint(
            true,
            TaskSeq::new(task_seq),
            RetraceOrdinal::new(retrace),
            retrace * field_ns,
            ViSwapCount::new(4),
            OverlayRevision::new(task_seq),
            0x10_0000,
            true,
        );
        mutate(&mut hazard_dup);
        let outcome = planner.ingest_snapshot(Arc::new(hazard_dup));
        assert_eq!(
            outcome,
            PlannerIngestOutcome::PairRejected {
                reason: *expected_reason
            },
            "{label}: off-beat duplicate field with hazard MUST reject"
        );
        assert!(
            planner.active_pair().is_none(),
            "{label}: active_pair MUST be dropped immediately on hazard"
        );
        assert!(
            planner
                .evaluate_active(RationalAlpha::try_new(1, 2).unwrap())
                .is_err(),
            "{label}: evaluate_active MUST fail closed after hazard"
        );
    }
}

#[test]
fn raw_s15_16_matrix_to_column_mat4_matches_row_vector_transform_point() {
    // Non-trivial rotation + non-uniform scale + translation encoded in N64
    // row-vector S15.16 convention (`v_row · M_row`, translation in row 3).
    let q = oracle_quat_from_axis_angle_d([0.2, 0.9, -0.35], 37.5_f64.to_radians());
    let col_expected_d = oracle_compose_trs_d([14.25, -8.5, -22.75], q, [1.25, 0.75, 2.0]);
    let row_d = mat4_transpose_d(col_expected_d);

    let mut raw_rows = [[0i32; 4]; 4];
    for r in 0..4 {
        for c in 0..4 {
            raw_rows[r][c] = (row_d[r][c] * 65536.0).round() as i32;
        }
    }
    let raw = RawS15_16Matrix { rows: raw_rows };
    let col_mat = raw.to_column_mat4();

    // Test multiple asymmetric 3D points: `col_mat.transform_point(v)` MUST
    // match independent row-vector multiplication `v_row · M_row` computed
    // directly from the S15.16 fixed-point entries.
    let points = [
        [0.0f32, 0.0, 0.0],
        [10.0, -4.0, 7.0],
        [-3.5, 12.25, -1.75],
    ];
    for p in points {
        let got = col_mat.transform_point(Vec4::new(p[0], p[1], p[2], 1.0));
        let v = [f64::from(p[0]), f64::from(p[1]), f64::from(p[2]), 1.0];
        let mut exp = [0.0f64; 4];
        for c in 0..4 {
            for r in 0..4 {
                exp[c] += v[r] * ((raw_rows[r][c] as f64) / 65536.0);
            }
        }
        assert!((f64::from(got.x) - exp[0]).abs() <= 1e-4, "x: {} vs {}", got.x, exp[0]);
        assert!((f64::from(got.y) - exp[1]).abs() <= 1e-4, "y: {} vs {}", got.y, exp[1]);
        assert!((f64::from(got.z) - exp[2]).abs() <= 1e-4, "z: {} vs {}", got.z, exp[2]);
        assert!((f64::from(got.w) - exp[3]).abs() <= 1e-4, "w: {} vs {}", got.w, exp[3]);
    }

    // Round-trip `from_column_mat4` -> `to_column_mat4` preserves exact S15.16 entries.
    let round_trip = RawS15_16Matrix::from_column_mat4(col_mat);
    assert_eq!(round_trip, raw);
}

// ============================================================================
// 7. Property-based oracle tests (proptest)
// ============================================================================

mod proptest_oracle {
    use proptest::prelude::*;

    use super::*;
    use crate::interpolation::pose::{
        decompose_affine_pose_f64, interpolate_pose_mat4_f64,
    };

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn prop_slerp_monotonic_unit_norm_and_antipodal_invariant(
            ax in -1.0f64..1.0,
            ay in -1.0f64..1.0,
            az in -1.0f64..1.0,
            angle_deg in 0.0f64..170.0,
            flip_sign in any::<bool>(),
            a0 in 0.0f64..=1.0,
            a1 in 0.0f64..=1.0,
        ) {
            let norm = (ax * ax + ay * ay + az * az).sqrt();
            prop_assume!(norm > 0.1);
            let axis = [ax / norm, ay / norm, az / norm];
            let near_pi = MotionGuardPolicy::v1().near_pi_axis_stability_rad;

            let q0 = [0.0, 0.0, 0.0, 1.0];
            let mut q1 = oracle_quat_from_axis_angle_d(axis, angle_deg.to_radians());
            if flip_sign {
                q1 = [-q1[0], -q1[1], -q1[2], -q1[3]];
            }

            let lo = a0.min(a1);
            let hi = a0.max(a1);
            let s_lo = shortest_arc_slerp_f64(q0, q1, lo, near_pi).unwrap();
            let s_hi = shortest_arc_slerp_f64(q0, q1, hi, near_pi).unwrap();

            for s in [s_lo, s_hi] {
                let n = (s[0].powi(2) + s[1].powi(2) + s[2].powi(2) + s[3].powi(2)).sqrt();
                prop_assert!((n - 1.0).abs() <= 1e-12);
                prop_assert!(s.iter().all(|v| v.is_finite()));
            }
            let d_lo = quat_angular_distance_rad_f64(q0, s_lo);
            let d_hi = quat_angular_distance_rad_f64(q0, s_hi);
            prop_assert!(d_hi + 1e-10 >= d_lo);
            prop_assert!((d_lo - lo * angle_deg.to_radians()).abs() <= 1e-8);
            prop_assert!((d_hi - hi * angle_deg.to_radians()).abs() <= 1e-8);
        }

        #[test]
        fn prop_affine_trs_decompose_and_interpolate_matches_independent_oracle(
            tx0 in -50.0f64..50.0,
            ty0 in -50.0f64..50.0,
            tz0 in -50.0f64..-2.0,
            tx1 in -50.0f64..50.0,
            ty1 in -50.0f64..50.0,
            tz1 in -50.0f64..-2.0,
            deg in -70.0f64..70.0,
            s0 in 0.5f64..1.5,
            scale_ratio in 0.6f64..1.6,
            alpha in 0.0f64..=1.0,
        ) {
            let policy = MotionGuardPolicy::v1();
            let s1 = s0 * scale_ratio;
            let q0 = [0.0, 0.0, 0.0, 1.0];
            let q1 = oracle_quat_from_axis_angle_d([0.0, 1.0, 0.0], deg.to_radians());

            let m0 = oracle_compose_trs_d([tx0, ty0, tz0], q0, [s0, s0, s0]);
            let m1 = oracle_compose_trs_d([tx1, ty1, tz1], q1, [s1, s1, s1]);

            let d0 = decompose_affine_pose_f64(m0, &policy, false).unwrap();
            let d1 = decompose_affine_pose_f64(m1, &policy, false).unwrap();
            let got = interpolate_pose_mat4_f64(&d0, &d1, alpha, &policy, true).unwrap();

            let exp_t = [
                tx0 + (tx1 - tx0) * alpha,
                ty0 + (ty1 - ty0) * alpha,
                tz0 + (tz1 - tz0) * alpha,
            ];
            let exp_q = oracle_quat_from_axis_angle_d([0.0, 1.0, 0.0], (deg * alpha).to_radians());
            let exp_s = s0 + (s1 - s0) * alpha;
            let exp = oracle_compose_trs_d(exp_t, exp_q, [exp_s, exp_s, exp_s]);

            for r in 0..4 {
                for c in 0..4 {
                    prop_assert!(
                        (got[r][c] - exp[r][c]).abs() <= 1e-8,
                        "mismatch at ({r},{c}): got {} vs exp {}",
                        got[r][c],
                        exp[r][c]
                    );
                }
            }
        }

        #[test]
        fn prop_host_phase_pacer_matches_independent_integer_oracle(
            host_hz in 30u32..=240,
            source_hz in 15u32..=60,
            intervals in 1u64..=24,
        ) {
            let mut pacer = HostPhasePacer::try_new(host_hz, source_hz).unwrap();
            let mut got = Vec::new();
            for _ in 0..intervals {
                let batch = pacer.advance_source_interval();
                for w in batch.windows(2) {
                    prop_assert!(w[0].alpha < w[1].alpha);
                }
                got.extend(batch);
            }
            let expected = oracle_integer_rational_slots(
                u64::from(host_hz),
                u64::from(source_hz),
                intervals,
            );
            prop_assert_eq!(got.len(), expected.len());
            for (g, &(exp_slot, exp_num, exp_den)) in got.iter().zip(expected.iter()) {
                prop_assert_eq!(g.slot_index, exp_slot);
                prop_assert_eq!(g.alpha.numerator(), exp_num);
                prop_assert_eq!(g.alpha.denominator(), exp_den);
            }
        }
    }
}

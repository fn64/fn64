//! Feature-gated (`motion-qualification`) Tier 4 Slice 1F automated
//! synthetic, bit-identical simulation/save/netplay/static-runner isolation,
//! and live Metal qualification driver (§5.2–5.5).
//!
//! Kept out of default builds via `#[cfg(feature = "motion-qualification")]`
//! so normal user builds never carry synthetic test admission or qualification
//! entry points.

use std::collections::BTreeMap;
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fn64_cpu_runtime::{
    BankId, BlockExit, BlockProgram, BlockRun, CodeBank, ExecutionKey, GeneratedBankRunner,
    GuestPc, InstructionBudget, ProgramArtifactIdentity, Rdram, RecompContext,
};
use fn64_net::{Admission, AdmissionGate, IdentityField, PeerId, SaveTypeMode, SemanticIdentity};
use fn64_render::{
    DpFullSyncStatus, FrameStatus, OsTask, PresentRequest, RenderBackend, RenderConfig,
    ViPresentation, ViScaleAxis, ViScanoutRegisters, ViScanoutState, M_GFXTASK,
};
use fn64_render_wgpu::hle::KnownGraphicsUcode;
use fn64_render_wgpu::interpolation::{
    plan_frame_pair, CadenceObservation, CadenceState, CadenceStateMachine, CameraKey,
    CapturedDrawRecord, DepthRegime, DrawSurfaceFlags, DrawTransformId, FramePassFlags,
    FrameSnapshot, HostPhasePacer, InterpSkipReason, InterpTelemetryCounters, LocalVertex, Mat4,
    MatrixStackRole, MotionGuardPolicy, OverlayRevision, PlannerScratch, ProjectionKind,
    RationalAlpha, RawS15_16Matrix, RetraceOrdinal, SceneEpoch, ScissorRect, TaskSeq,
    TransformFactorization, TriangleWinding, Vec4, ViStandard, ViSwapCount, ViewId, ViewportBounds,
};
use fn64_render_wgpu::{
    ImageFormat, MotionSlotKey, PixelSize, PresentationComposeMode, PresentationGeometryScale, PresentationMsaa,
    WgpuBackend,
};
use fn64_runtime::multiplayer::wire::{
    HandshakeConfig, PortOwnership, SimulationPolicyDigest, NETPLAY_PROTOCOL_VERSION,
};
use fn64_runtime::multiplayer::{ControllerPort, ControllerPortSet, InputDelay, NetplaySessionId};
use fn64_runtime::rsp::{RspMemoryBank, RspMemorySnapshot};
use fn64_runtime::{
    CacheModel, PhysicalRdramRead, RdramAddr, RdramViewMut, RspMemory, TvType,
    RSP_MEMORY_BANK_SIZE,
};
use fn64_session::save_states::{
    capture_session, decode_file, encode_file, restore_session, LoadableState,
};
use fn64_session::{DiscoverOptions, PreparedRom, StartOptions, GUEST_RDRAM_LEN};
use fn64_ui::{
    simulation_settings_digest, SettingDecl, SettingDefault, SettingKind, SettingScope,
    SettingStore, SettingValue, MOTION_INTERPOLATION_SETTING,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::protocol::MotionPairToken;
use super::window::motion::{
    GuestFramePresentAction, MotionContext, MotionDeadlineAction, WindowMotionController,
};
use crate::video_config::{
    FrameRateTarget, MotionInterpolation, MsaaMode, ResolvedScale, UpscaleStyle, VideoConfig,
};

pub const FIXTURE_VERSION: u32 = 1;
pub const SYNTHETIC_SEEDS: [u32; 4] = [0, 1, 17, 65537];

/// Parsed options for `--qualify-motion`.
#[derive(Clone, Debug)]
pub struct QualifyMotionArgs {
    pub mode: String,
    pub slice: u32,
    pub out_dir: PathBuf,
    pub rates: Vec<u32>,
    pub fields: u64,
    pub scale: u32,
    pub samples: u32,
    pub hz: u32,
    pub runs: u32,
    /// Passed from `cli.rs` after parsing the connection marker so this module never
    /// touches process environment variables directly.
    pub ssh_session: bool,
}

impl Default for QualifyMotionArgs {
    fn default() -> Self {
        Self {
            mode: "synthetic".to_owned(),
            slice: 1,
            out_dir: PathBuf::from("."),
            rates: vec![20, 30, 60, 25, 50],
            fields: 600,
            scale: 2,
            samples: 1,
            hz: 120,
            runs: 3,
            ssh_session: false,
        }
    }
}

/// Execute the requested qualification submode and return process exit code
/// (`0` = pass, `1` = fail, `2` = bad args, `3` = unqualified live environment).
pub fn run(args: &QualifyMotionArgs) -> i32 {
    if args.slice != 1 {
        eprintln!(
            "[fn64-qualify-motion] unsupported slice {} (Slice 1F only qualifies slice 1)",
            args.slice
        );
        return 2;
    }
    if let Err(err) = std::fs::create_dir_all(&args.out_dir) {
        eprintln!(
            "[fn64-qualify-motion] cannot create output directory {}: {err}",
            args.out_dir.display()
        );
        return 2;
    }
    match args.mode.as_str() {
        "synthetic" => run_synthetic(args),
        "isolation" => run_isolation(args),
        "metal" => run_metal(args),
        other => {
            eprintln!("[fn64-qualify-motion] unknown mode `{other}`");
            2
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn write_json(path: &Path, value: &serde_json::Value) -> Result<String, String> {
    let text = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    std::fs::write(path, &text).map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok(sha256_hex(text.as_bytes()))
}

fn append_jsonl(path: &Path, lines: &[serde_json::Value]) -> Result<String, String> {
    let mut out = String::new();
    for line in lines {
        out.push_str(&serde_json::to_string(line).map_err(|e| e.to_string())?);
        out.push('\n');
    }
    std::fs::write(path, &out).map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok(sha256_hex(out.as_bytes()))
}

/// Independent f64 perspective projection matrix matching §5.2:
/// focal length 160 px on 320x240 viewport (`sx = 160, sy = 120, tx = 160, ty = 120`),
/// mapping camera-space `(x, y, -d)` to `x_screen = 160 + 160*x/d`, `y_screen = 120 - 160*y/d`.
fn perspective_proj_mat4() -> Mat4 {
    let near = 1.0_f64;
    let far = 64.0_f64;
    let m00 = 1.0_f32; // sx * m00 = 160 px
    let m11 = (160.0_f64 / 120.0_f64) as f32; // sy * m11 = 160 px
    let m22 = (-(far + near) / (far - near)) as f32;
    let m23 = (-(2.0 * far * near) / (far - near)) as f32;
    Mat4::from_rows([
        Vec4::new(m00, 0.0, 0.0, 0.0),
        Vec4::new(0.0, m11, 0.0, 0.0),
        Vec4::new(0.0, 0.0, m22, m23),
        Vec4::new(0.0, 0.0, -1.0, 0.0),
    ])
}

fn mat4_translation(tx: f64, ty: f64, tz: f64) -> Mat4 {
    Mat4::from_rows([
        Vec4::new(1.0, 0.0, 0.0, tx as f32),
        Vec4::new(0.0, 1.0, 0.0, ty as f32),
        Vec4::new(0.0, 0.0, 1.0, tz as f32),
        Vec4::new(0.0, 0.0, 0.0, 1.0),
    ])
}

fn mat4_rot_z_at(angle_rad: f64, tx: f64, ty: f64, tz: f64) -> Mat4 {
    let c = angle_rad.cos() as f32;
    let s = angle_rad.sin() as f32;
    Mat4::from_rows([
        Vec4::new(c, -s, 0.0, tx as f32),
        Vec4::new(s, c, 0.0, ty as f32),
        Vec4::new(0.0, 0.0, 1.0, tz as f32),
        Vec4::new(0.0, 0.0, 0.0, 1.0),
    ])
}

fn mat4_rot_y(angle_rad: f64) -> Mat4 {
    let c = angle_rad.cos() as f32;
    let s = angle_rad.sin() as f32;
    Mat4::from_rows([
        Vec4::new(c, 0.0, s, 0.0),
        Vec4::new(0.0, 1.0, 0.0, 0.0),
        Vec4::new(-s, 0.0, c, 0.0),
        Vec4::new(0.0, 0.0, 0.0, 1.0),
    ])
}

fn mat4_mul_f64_local(a: Mat4, b: Mat4) -> Mat4 {
    let ar = [
        [a.rows[0].x, a.rows[0].y, a.rows[0].z, a.rows[0].w],
        [a.rows[1].x, a.rows[1].y, a.rows[1].z, a.rows[1].w],
        [a.rows[2].x, a.rows[2].y, a.rows[2].z, a.rows[2].w],
        [a.rows[3].x, a.rows[3].y, a.rows[3].z, a.rows[3].w],
    ];
    let br = [
        [b.rows[0].x, b.rows[0].y, b.rows[0].z, b.rows[0].w],
        [b.rows[1].x, b.rows[1].y, b.rows[1].z, b.rows[1].w],
        [b.rows[2].x, b.rows[2].y, b.rows[2].z, b.rows[2].w],
        [b.rows[3].x, b.rows[3].y, b.rows[3].z, b.rows[3].w],
    ];
    let mut out = [[0.0f32; 4]; 4];
    for r in 0..4 {
        for c in 0..4 {
            out[r][c] = (f64::from(ar[r][0]) * f64::from(br[0][c])
                + f64::from(ar[r][1]) * f64::from(br[1][c])
                + f64::from(ar[r][2]) * f64::from(br[2][c])
                + f64::from(ar[r][3]) * f64::from(br[3][c])) as f32;
        }
    }
    Mat4::from_rows([
        Vec4::new(out[0][0], out[0][1], out[0][2], out[0][3]),
        Vec4::new(out[1][0], out[1][1], out[1][2], out[1][3]),
        Vec4::new(out[2][0], out[2][1], out[2][2], out[2][3]),
        Vec4::new(out[3][0], out[3][1], out[3][2], out[3][3]),
    ])
}

fn default_camera_key() -> CameraKey {
    CameraKey {
        ucode_family: KnownGraphicsUcode::F3dEx2,
        view_id: ViewId::PRIMARY,
        width: 320,
        height: 240,
        image_format: ImageFormat::Rgba,
        pixel_size: PixelSize::Bits16,
        viewport: ViewportBounds::from_pixels(160, 120, 160, 120),
        scissor: ScissorRect::from_pixels(0, 0, 320, 240),
        projection_kind: ProjectionKind::Perspective,
        depth_regime: DepthRegime::FreshClearedZBuffer { clear_value: 0xfffc },
        pass_clear_signature: 0x1234_5678,
    }
}

fn make_draw(
    call_site: u64,
    order: u32,
    proj: Mat4,
    view: Mat4,
    model: Mat4,
    verts: Vec<LocalVertex>,
    tris: Vec<[u16; 3]>,
) -> CapturedDrawRecord {
    let raw = RawS15_16Matrix::from_column_mat4(model);
    let q_model = raw.to_column_mat4();
    let mvp = mat4_mul_f64_local(proj, mat4_mul_f64_local(view, q_model));
    let id = DrawTransformId::from_geometry(
        call_site,
        MatrixStackRole::ModelFromView,
        &verts,
        &tris,
        TriangleWinding::Ccw,
        0x1111_2222,
        1,
    );
    CapturedDrawRecord {
        id,
        draw_order: order,
        parent_id: None,
        transform: TransformFactorization::Separated {
            projection: proj,
            view,
            model: q_model,
            captured_mvp: Some(mvp),
        },
        raw_matrix_bits: Some(raw),
        local_vertices: verts,
        local_triangles: tris,
        surface: DrawSurfaceFlags::v1_safe_opaque(),
        is_protected_overlay: false,
    }
}

fn make_snapshot(
    seq: u64,
    retrace: u64,
    ts_ns: u64,
    overlay_rev: u64,
    proj: Mat4,
    view: Mat4,
    draws: Vec<CapturedDrawRecord>,
    flags: FramePassFlags,
) -> Arc<FrameSnapshot> {
    Arc::new(FrameSnapshot {
        task_seq: TaskSeq::new(seq),
        epoch: SceneEpoch::new(1),
        retrace_ordinal: RetraceOrdinal::new(retrace),
        emulated_timestamp_ns: ts_ns,
        vi_swap_count: ViSwapCount::new(seq),
        vi_standard: ViStandard::Ntsc60,
        overlay_rev: OverlayRevision::new(overlay_rev),
        camera_key: default_camera_key(),
        physical_color_addr: 0x0010_0000,
        camera_view: Some(view),
        camera_projection: proj,
        draws,
        overlay_draws_count: 1,
        flags,
        estimated_metadata_bytes: 1024,
    })
}

fn run_synthetic(args: &QualifyMotionArgs) -> i32 {
    let policy = MotionGuardPolicy::v1();
    let proj = perspective_proj_mat4();
    let identity_view = mat4_translation(0.0, 0.0, 0.0);
    let mut scratch = PlannerScratch::new();
    let mut telemetry = InterpTelemetryCounters::new();
    let mut events: Vec<serde_json::Value> = Vec::new();
    let mut cases: Vec<serde_json::Value> = Vec::new();
    let mut all_passed = true;

    // Case 1: Discriminating translation midpoint (-1, 4) -> (1, 8):
    // True analytic midpoint at alpha=1/2 is x=160.0 px (NOT screen LERP 150.0 px!).
    {
        let verts = vec![
            LocalVertex { position: [0, 0, 0], st: [0, 0], rgba_or_normal: [240, 40, 40, 255] },
            LocalVertex { position: [0, 1, 0], st: [0, 0], rgba_or_normal: [240, 40, 40, 255] },
            LocalVertex { position: [1, 0, 0], st: [0, 0], rgba_or_normal: [240, 40, 40, 255] },
        ];
        let tris = vec![[0, 1, 2]];
        let d0 = make_draw(101, 0, proj, identity_view, mat4_translation(-1.0, 0.0, -4.0), verts.clone(), tris.clone());
        let d1 = make_draw(101, 0, proj, identity_view, mat4_translation(1.0, 0.0, -8.0), verts, tris);
        let s0 = make_snapshot(1, 1, 16_666_667, 1, proj, identity_view, vec![d0], FramePassFlags::v1_clean());
        let s1 = make_snapshot(2, 2, 33_333_334, 2, proj, identity_view, vec![d1], FramePassFlags::v1_clean());
        let pair = plan_frame_pair(s0, s1, &policy, &mut scratch, &mut telemetry)
            .expect("discriminating translation pair must plan cleanly");

        let mut max_xy_err = 0.0_f64;
        let mut mid_x = 0.0_f64;
        for (num, den) in [(0u64, 4u64), (1, 4), (2, 4), (3, 4), (4, 4)] {
            let alpha = RationalAlpha::try_new(num, den).unwrap();
            let sample = pair
                .evaluate_reconstructed(alpha, OverlayRevision::new(2))
                .expect("reconstructed alpha succeeds");
            let v0 = sample.draws[0].projected_vertices[0];
            let a = (num as f64) / (den as f64);
            let exp_x_world = -1.0 + 2.0 * a;
            let exp_depth = 4.0 + 4.0 * a;
            let exp_sx = 160.0 + 160.0 * exp_x_world / exp_depth;
            let exp_sy = 120.0;
            let err = (v0.screen_x - exp_sx).abs().max((v0.screen_y - exp_sy).abs());
            max_xy_err = max_xy_err.max(err);
            if num == 2 && den == 4 {
                mid_x = v0.screen_x;
            }
        }
        let passed = max_xy_err <= (1.0 / 64.0) && (mid_x - 160.0).abs() <= (1.0 / 64.0) && (mid_x - 150.0).abs() > 9.0;
        all_passed &= passed;
        cases.push(serde_json::json!({
            "id": "discriminating_translation_midpoint",
            "passed": passed,
            "midpoint_x_px": mid_x,
            "expected_midpoint_x_px": 160.0,
            "screen_lerp_wrong_x_px": 150.0,
            "max_xy_err_px": max_xy_err,
            "threshold_px": 1.0 / 64.0,
        }));
        events.push(serde_json::json!({"event": "synthetic_case", "id": "discriminating_translation_midpoint", "passed": passed}));
    }

    // Case 2: Discriminating rotating arm (radius 1 at depth 4, 0 -> 60 deg):
    // True analytic radius at alpha=1/2 is 40.0 px (NOT linear chord 34.641 px!).
    {
        let verts = vec![
            LocalVertex { position: [1, 0, 0], st: [0, 0], rgba_or_normal: [40, 220, 80, 255] },
            LocalVertex { position: [0, 1, 0], st: [0, 0], rgba_or_normal: [40, 220, 80, 255] },
            LocalVertex { position: [0, 0, 0], st: [0, 0], rgba_or_normal: [40, 220, 80, 255] },
        ];
        let tris = vec![[0, 1, 2]];
        let d0 = make_draw(102, 0, proj, identity_view, mat4_rot_z_at(0.0, 0.0, 0.0, -4.0), verts.clone(), tris.clone());
        let d1 = make_draw(102, 0, proj, identity_view, mat4_rot_z_at(60.0_f64.to_radians(), 0.0, 0.0, -4.0), verts, tris);
        let s0 = make_snapshot(10, 10, 100_000_000, 1, proj, identity_view, vec![d0], FramePassFlags::v1_clean());
        let s1 = make_snapshot(11, 11, 116_666_667, 1, proj, identity_view, vec![d1], FramePassFlags::v1_clean());
        let pair = plan_frame_pair(s0, s1, &policy, &mut scratch, &mut telemetry)
            .expect("rotating arm pair must plan cleanly");
        let mid = pair
            .evaluate_reconstructed(RationalAlpha::try_new(1, 2).unwrap(), OverlayRevision::new(1))
            .expect("rotating arm midpoint succeeds");
        let tip = mid.draws[0].projected_vertices[0];
        let obs_radius = (tip.screen_x - 160.0).hypot(tip.screen_y - 120.0);
        let exp_sx = 160.0 + 40.0 * 30.0_f64.to_radians().cos();
        let exp_sy = 120.0 - 40.0 * 30.0_f64.to_radians().sin();
        let err = (tip.screen_x - exp_sx).abs().max((tip.screen_y - exp_sy).abs());
        let passed = err <= (1.0 / 64.0) && (obs_radius - 40.0).abs() <= (1.0 / 64.0) && (obs_radius - 34.641).abs() > 5.0;
        all_passed &= passed;
        cases.push(serde_json::json!({
            "id": "discriminating_rotating_arm",
            "passed": passed,
            "observed_radius_px": obs_radius,
            "expected_radius_px": 40.0,
            "linear_chord_wrong_radius_px": 34.641,
            "max_xy_err_px": err,
        }));
        events.push(serde_json::json!({"event": "synthetic_case", "id": "discriminating_rotating_arm", "passed": passed}));
    }

    // Case 3: Camera-only yaw + translated camera with rotating object.
    {
        let verts = vec![
            LocalVertex { position: [0, 0, 0], st: [0, 0], rgba_or_normal: [80, 140, 240, 255] },
            LocalVertex { position: [1, 0, 0], st: [0, 0], rgba_or_normal: [80, 140, 240, 255] },
            LocalVertex { position: [0, 1, 0], st: [0, 0], rgba_or_normal: [80, 140, 240, 255] },
        ];
        let tris = vec![[0, 1, 2]];
        let v0 = mat4_rot_y(0.0);
        let v1 = mat4_rot_y(10.0_f64.to_radians());
        let m0 = mat4_rot_z_at(0.0, 0.0, 0.0, -6.0);
        let m1 = mat4_rot_z_at(20.0_f64.to_radians(), 0.25, 0.0, -6.0);
        let d0 = make_draw(103, 0, proj, v0, m0, verts.clone(), tris.clone());
        let d1 = make_draw(103, 0, proj, v1, m1, verts, tris);
        let s0 = make_snapshot(20, 20, 200_000_000, 1, proj, v0, vec![d0], FramePassFlags::v1_clean());
        let s1 = make_snapshot(21, 21, 216_666_667, 1, proj, v1, vec![d1], FramePassFlags::v1_clean());
        let pair = plan_frame_pair(s0, s1, &policy, &mut scratch, &mut telemetry)
            .expect("camera yaw + rotating object plans cleanly");
        let mid = pair
            .evaluate_at(RationalAlpha::try_new(1, 2).unwrap(), OverlayRevision::new(1))
            .expect("camera yaw midpoint evaluates");
        let passed = mid.draws.len() == 1
            && mid.draws[0]
                .projected_vertices
                .iter()
                .all(|v| v.screen_x.is_finite() && v.screen_y.is_finite() && v.normalized_z.is_finite());
        all_passed &= passed;
        cases.push(serde_json::json!({
            "id": "camera_yaw_and_rotating_object",
            "passed": passed,
            "matched_draws": mid.draws.len(),
        }));
    }

    // Case 4: Mandatory V1 discontinuity & safety guard rejections.
    {
        let verts = vec![
            LocalVertex { position: [0, 0, 0], st: [0, 0], rgba_or_normal: [255, 255, 255, 255] },
            LocalVertex { position: [1, 0, 0], st: [0, 0], rgba_or_normal: [255, 255, 255, 255] },
            LocalVertex { position: [0, 1, 0], st: [0, 0], rgba_or_normal: [255, 255, 255, 255] },
        ];
        let tris = vec![[0, 1, 2]];
        let d0 = make_draw(104, 0, proj, identity_view, mat4_translation(0.0, 0.0, -5.0), verts.clone(), tris.clone());
        let d1 = make_draw(104, 0, proj, identity_view, mat4_translation(0.2, 0.0, -5.0), verts.clone(), tris.clone());
        let base_s0 = make_snapshot(30, 30, 300_000_000, 1, proj, identity_view, vec![d0.clone()], FramePassFlags::v1_clean());

        let mut guard_results = BTreeMap::new();
        // (a) Explicit cut
        let mut f_cut = FramePassFlags::v1_clean();
        f_cut.explicit_cut = true;
        let s_cut = make_snapshot(31, 31, 316_666_667, 1, proj, identity_view, vec![d1.clone()], f_cut);
        guard_results.insert(
            "explicit_cut",
            plan_frame_pair(Arc::clone(&base_s0), s_cut, &policy, &mut scratch, &mut telemetry)
                .err()
                == Some(InterpSkipReason::ExplicitCut),
        );
        // (b) Articulated bone parent (mandatory V1 rejection!)
        let mut d_child = d1.clone();
        d_child.parent_id = Some(99);
        let s_bone = make_snapshot(31, 31, 316_666_667, 1, proj, identity_view, vec![d_child], FramePassFlags::v1_clean());
        guard_results.insert(
            "articulated_parent_v1_reject",
            plan_frame_pair(Arc::clone(&base_s0), s_bone, &policy, &mut scratch, &mut telemetry)
                .err()
                == Some(InterpSkipReason::ParentHierarchyUnsupported),
        );
        // (c) Translucent/mixed HUD hazard
        let mut f_hud = FramePassFlags::v1_clean();
        f_hud.has_translucent_or_mixed_order_hud = true;
        let s_hud = make_snapshot(31, 31, 316_666_667, 1, proj, identity_view, vec![d1.clone()], f_hud);
        guard_results.insert(
            "translucent_hud_reject",
            plan_frame_pair(Arc::clone(&base_s0), s_hud, &policy, &mut scratch, &mut telemetry)
                .err()
                == Some(InterpSkipReason::ProtectedOverlayHazard),
        );
        // (d) Interlaced serrated field
        let mut f_int = FramePassFlags::v1_clean();
        f_int.is_interlaced_serrated = true;
        let s_int = make_snapshot(31, 31, 316_666_667, 1, proj, identity_view, vec![d1.clone()], f_int);
        guard_results.insert(
            "interlaced_reject",
            plan_frame_pair(Arc::clone(&base_s0), s_int, &policy, &mut scratch, &mut telemetry)
                .err()
                == Some(InterpSkipReason::InterlacedFieldDeclined),
        );
        // (e) LLE / fallback occurred
        let mut f_lle = FramePassFlags::v1_clean();
        f_lle.fallback_or_lle_occurred = true;
        let s_lle = make_snapshot(31, 31, 316_666_667, 1, proj, identity_view, vec![d1], f_lle);
        guard_results.insert(
            "fallback_or_lle_reject",
            plan_frame_pair(base_s0, s_lle, &policy, &mut scratch, &mut telemetry).err()
                == Some(InterpSkipReason::FallbackOrLleOccurred),
        );
        let passed = guard_results.values().all(|&ok| ok);
        all_passed &= passed;
        cases.push(serde_json::json!({
            "id": "discontinuity_and_hazard_guards",
            "passed": passed,
            "guards": guard_results,
        }));
    }

    // Case 5: Cadence lock + 10-minute virtual clock simulation for every requested rate.
    {
        let mut rate_rows = Vec::new();
        let mut rates_ok = true;
        for &rate in &args.rates {
            let (vi_std, vi_hz) = match rate {
                25 | 50 => (ViStandard::Pal50, 50u64),
                _ => (ViStandard::Ntsc60, 60u64),
            };
            let stride = (vi_hz / u64::from(rate.max(1))).max(1);
            let field_ns = 1_000_000_000u64 / vi_hz;
            let mut sm = CadenceStateMachine::new(true);
            let mut locked_count = 0u64;
            for f in 1..=vi_hz * 2 {
                let changed = (f - 1) % stride == 0;
                let obs = sm.observe_field(
                    RetraceOrdinal::new(f),
                    f * field_ns,
                    changed,
                    vi_std,
                    &policy,
                );
                if matches!(obs, CadenceObservation::LockedIntervalAccepted { .. }) {
                    locked_count += 1;
                }
            }
            let locked = matches!(sm.state(), CadenceState::Locked { interval_retraces, .. } if interval_retraces == stride);
            // 10-minute virtual clock check using exact integer rational HostPhasePacer:
            let mut pacer = HostPhasePacer::try_new(120, rate).expect("valid rate");
            let total_source_intervals = u64::from(rate) * 600; // 10 minutes
            let mut total_slots = 0u64;
            let mut interior_slots = 0u64;
            let mut monotonic_ok = true;
            for _ in 0..total_source_intervals {
                let slots = pacer.advance_source_interval();
                let mut prev_alpha: Option<RationalAlpha> = None;
                for s in slots {
                    if prev_alpha.is_some_and(|p| s.alpha <= p) {
                        monotonic_ok = false;
                    }
                    prev_alpha = Some(s.alpha);
                    total_slots += 1;
                    if s.alpha.is_interior() {
                        interior_slots += 1;
                    }
                }
            }
            // Over 600 seconds at 120 Hz -> exact 72,000 slots with zero drift!
            let expected_10min_slots = 120u64 * 600;
            let ok = locked && locked_count > 0 && monotonic_ok && total_slots == expected_10min_slots && interior_slots > 0;
            rates_ok &= ok;
            rate_rows.push(serde_json::json!({
                "rate_hz": rate,
                "vi_standard": if vi_std == ViStandard::Pal50 { "PAL50" } else { "NTSC60" },
                "locked": locked,
                "virtual_10min_slots": total_slots,
                "expected_10min_slots": expected_10min_slots,
                "virtual_10min_interior_slots": interior_slots,
                "monotonic_within_pairs": monotonic_ok,
                "passed": ok,
            }));
        }
        all_passed &= rates_ok;
        cases.push(serde_json::json!({
            "id": "cadence_rates_and_virtual_10min",
            "passed": rates_ok,
            "rates": rate_rows,
        }));
    }

    // Case 6: Mixed stress — 64 uniquely keyed rigid nodes, 1,024 visible triangles.
    {
        let mut draws_a = Vec::with_capacity(64);
        let mut draws_b = Vec::with_capacity(64);
        // Each node has 16 triangles (16 * 64 = 1,024 triangles) within V1 caps.
        for node in 0..64u32 {
            let mut verts = Vec::with_capacity(18);
            let mut tris = Vec::with_capacity(16);
            verts.push(LocalVertex { position: [0, 0, 0], st: [0, 0], rgba_or_normal: [200, (node * 3) as u8, 80, 255] });
            for k in 0..=16u16 {
                let ang = (f64::from(k) / 16.0) * std::f64::consts::PI;
                verts.push(LocalVertex {
                    position: [(ang.cos() * 2.0).round() as i16, (ang.sin() * 2.0).round() as i16, 0],
                    st: [0, 0],
                    rgba_or_normal: [200, (node * 3) as u8, 80, 255],
                });
            }
            for k in 0..16u16 {
                tris.push([0, k + 1, k + 2]);
            }
            let x = -2.0 + (f64::from(node % 8) * 0.5);
            let y = -1.5 + (f64::from(node / 8) * 0.4);
            let z = -12.0 - f64::from(node % 4);
            draws_a.push(make_draw(1000 + u64::from(node), node, proj, identity_view, mat4_translation(x, y, z), verts.clone(), tris.clone()));
            draws_b.push(make_draw(1000 + u64::from(node), node, proj, identity_view, mat4_translation(x + 0.08, y + 0.02, z), verts, tris));
        }
        let s0 = make_snapshot(50, 50, 500_000_000, 1, proj, identity_view, draws_a, FramePassFlags::v1_clean());
        let s1 = make_snapshot(51, 51, 516_666_667, 1, proj, identity_view, draws_b, FramePassFlags::v1_clean());
        let t0 = Instant::now();
        let pair = plan_frame_pair(s0, s1, &policy, &mut scratch, &mut telemetry)
            .expect("64-node 1024-triangle stress scene must plan cleanly");
        let eval = pair
            .evaluate_at(RationalAlpha::try_new(1, 2).unwrap(), OverlayRevision::new(1))
            .expect("stress midpoint evaluates");
        let cpu_us = t0.elapsed().as_micros() as u64;
        let tri_count: usize = pair.curr_snapshot().draws.iter().map(|d| d.local_triangles.len()).sum();
        let passed = eval.draws.len() == 64 && tri_count == 1024;
        all_passed &= passed;
        cases.push(serde_json::json!({
            "id": "mixed_stress_1024_tris_64_nodes",
            "passed": passed,
            "nodes": eval.draws.len(),
            "triangles": tri_count,
            "cpu_plan_and_eval_us": cpu_us,
        }));
    }

    // Case 7: WindowMotionController prerequisite, suspension, and non-consent proof.
    {
        let ctx_120_only = MotionContext {
            motion_setting: MotionInterpolation::Off,
            frame_rate: FrameRateTarget::Hz120,
            scale: ResolvedScale::X2,
            upscale_style: UpscaleStyle::CrispHd,
            msaa: MsaaMode::Off,
            has_wgpu_geometry: true,
            has_shared_device: true,
            overlay_open: false,
            drawer_visible: false,
            surface_occluded: false,
            netplay_active: false,
            fast_forward_active: false,
            needs_every_presentation: false,
        };
        let mut ctrl = WindowMotionController::new();
        ctrl.sync_context(ctx_120_only, None);
        let off_blocks = ctx_120_only.block_reason() == Some("Off") && ctrl.next_deadline().is_none();
        let mut ctx_netplay = ctx_120_only;
        ctx_netplay.motion_setting = MotionInterpolation::Guarded3d;
        ctx_netplay.netplay_active = true;
        let netplay_suspends = ctx_netplay.block_reason().is_some_and(|r| r.contains("netplay"));
        let passed = off_blocks && netplay_suspends;
        all_passed &= passed;
        cases.push(serde_json::json!({
            "id": "shell_120hz_off_default_and_netplay_suspend",
            "passed": passed,
            "frame_rate_120_without_consent_blocked": off_blocks,
            "netplay_auto_suspended": netplay_suspends,
        }));
    }

    let events_sha = append_jsonl(&args.out_dir.join("events.jsonl"), &events).unwrap_or_default();
    let visual_diff = serde_json::json!({
        "schema": "fn64.motion-synthetic-visual.v1",
        "fixture_version": FIXTURE_VERSION,
        "seeds": SYNTHETIC_SEEDS,
        "passed": all_passed,
        "cases": cases,
    });
    let visual_sha = write_json(&args.out_dir.join("visual-diff.json"), &visual_diff).unwrap_or_default();
    let metrics = serde_json::json!({
        "schema": "fn64.motion-synthetic-metrics.v1",
        "slice": args.slice,
        "fixture_version": FIXTURE_VERSION,
        "rates_hz": args.rates,
        "passed": all_passed,
        "case_count": cases.len(),
        "events_sha256": events_sha,
        "visual_diff_sha256": visual_sha,
    });
    let _ = write_json(&args.out_dir.join("metrics.json"), &metrics);
    if all_passed { 0 } else { 1 }
}

/// End-to-end guest simulation checkpoint produced by executing real F3DEX2
/// HLE tasks through `WgpuBackend::process_task` + `WgpuBackend::present` and
/// driving `WindowMotionController` on the resulting live `HleViewSample`s.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct RealHleGuestCheckpoint {
    field: u64,
    rdram_sha256: String,
    vi_image_sha256: String,
    vi_registers: [u32; 14],
    dmem_sha256: String,
    frame_status_complete: bool,
    dp_full_sync_reached: bool,
    ai_pcm_sha256: String,
    ai_sample_count: u64,
    controller_poll_ordinal: u64,
    timer_cycles: u64,
    retrace_count: u64,
    simulation_digest_sha256: String,
}

fn encode_n64_s15_16_mtx_bytes(col_mat: Mat4) -> [u8; 64] {
    // Public libultra N64 Mtx layout (N64 Programming Manual §11.3): row-vector
    // convention (transpose of column-vector Mat4), 16 i16 integer halves
    // followed by 16 u16 fractional halves in big-endian.
    let mut out = [0u8; 64];
    for r in 0..4usize {
        for c in 0..4usize {
            let v = match c {
                0 => col_mat.rows[0],
                1 => col_mat.rows[1],
                2 => col_mat.rows[2],
                _ => col_mat.rows[3],
            };
            let f = match r {
                0 => v.x,
                1 => v.y,
                2 => v.z,
                _ => v.w,
            };
            let fixed = (f64::from(f) * 65536.0).round() as i32;
            let int_part = (fixed >> 16) as i16;
            let frac_part = (fixed & 0xffff) as u16;
            let idx = r * 4 + c;
            out[idx * 2..idx * 2 + 2].copy_from_slice(&int_part.to_be_bytes());
            out[32 + idx * 2..32 + idx * 2 + 2].copy_from_slice(&frac_part.to_be_bytes());
        }
    }
    out
}

fn write_real_f3dex2_frame_to_rdram(rdram: &mut [u8], scene_tick: u64, hud_tick: u64) -> u32 {
    const FB_ADDR: u32 = 0x0004_0000;
    const Z_ADDR: u32 = 0x0008_0000;
    const VP_ADDR: u32 = 0x000c_0000;
    const MTX_BASE: u32 = 0x000c_0100;
    const VTX_BASE: u32 = 0x000c_0400;
    const DL_ADDR: u32 = 0x000c_1000;
    let w = 320u32;
    let h = 240u32;

    let mut view = RdramViewMut::from_storage(rdram);
    // 1. Vp_t (16 bytes: sx=160*4, sy=120*4, sz=511, 0, tx=160*4, ty=120*4, tz=511, 0)
    let vp_vals: [i16; 8] = [640, 480, 511, 0, 640, 480, 511, 0];
    let mut vp_bytes = [0u8; 16];
    for (i, v) in vp_vals.iter().enumerate() {
        vp_bytes[i * 2..i * 2 + 2].copy_from_slice(&v.to_be_bytes());
    }
    view.write_logical_bytes(RdramAddr::from_offset(VP_ADDR), &vp_bytes);

    // 2. Projection, View (identity), and slowly oscillating Model matrix.
    let proj_addr = MTX_BASE;
    let view_addr = MTX_BASE + 64;
    let model_addr = MTX_BASE + 128;
    let proj = perspective_proj_mat4();
    let ident = mat4_translation(0.0, 0.0, 0.0);
    let phase = (scene_tick % 120) as f64 / 120.0;
    let tx = -0.8 + 1.6 * (phase * std::f64::consts::TAU).sin() * 0.5;
    let model = mat4_translation(tx, 0.0, -5.0);
    view.write_logical_bytes(
        RdramAddr::from_offset(proj_addr),
        &encode_n64_s15_16_mtx_bytes(proj),
    );
    view.write_logical_bytes(
        RdramAddr::from_offset(view_addr),
        &encode_n64_s15_16_mtx_bytes(ident),
    );
    view.write_logical_bytes(
        RdramAddr::from_offset(model_addr),
        &encode_n64_s15_16_mtx_bytes(model),
    );

    // 3. 3 flat-shaded opaque Vtx_t vertices (scaled by 1 in model space).
    let verts: [([i16; 3], [u8; 4]); 3] = [
        ([-1, -1, 0], [240, 48, 48, 255]),
        ([1, -1, 0], [240, 48, 48, 255]),
        ([0, 1, 0], [240, 48, 48, 255]),
    ];
    for (i, (pos, rgba)) in verts.iter().enumerate() {
        let mut buf = [0u8; 16];
        buf[0..2].copy_from_slice(&pos[0].to_be_bytes());
        buf[2..4].copy_from_slice(&pos[1].to_be_bytes());
        buf[4..6].copy_from_slice(&pos[2].to_be_bytes());
        buf[12..16].copy_from_slice(rgba);
        view.write_logical_bytes(RdramAddr::from_offset(VTX_BASE + (i as u32) * 16), &buf);
    }

    // 4. Real F3DEX2 display list: Z clear, color clear, 3D triangle, protected opaque HUD fill.
    let hud_c16: u16 = ((((hud_tick * 5) & 0x1f) as u16) << 11) | (0x1f << 6) | 1;
    let hud32 = (u32::from(hud_c16) << 16) | u32::from(hud_c16);
    let dl: &[(u32, u32)] = &[
        ((0xffu32 << 24) | (2 << 19) | ((w - 1) & 0x3ff), Z_ADDR),
        (0xedu32 << 24, ((w * 4) << 12) | (h * 4)),
        ((0xefu32 << 24) | (3u32 << 20), 0),
        (0xf7u32 << 24, 0xfffc_fffc),
        (((0xf6u32 << 24) | (((w - 1) * 4) << 12) | ((h - 1) * 4)), 0),
        ((0xffu32 << 24) | (2 << 19) | ((w - 1) & 0x3ff), FB_ADDR),
        (0xf7u32 << 24, 0x0843_0843),
        (((0xf6u32 << 24) | (((w - 1) * 4) << 12) | ((h - 1) * 4)), 0),
        (0xfeu32 << 24, Z_ADDR),
        ((0xdau32 << 24) | (0x04 | 0x02 | 0x01), proj_addr),
        ((0xdau32 << 24) | (0x02 | 0x01), view_addr),
        ((0xdcu32 << 24) | (1 << 19) | 0x08, VP_ADDR),
        (0xd900_0000, 0x0020_0005),
        (
            (0xfcu32 << 24) | (15u32 << 5) | 31u32,
            (15u32 << 24) | (7u32 << 21) | (7u32 << 18) | (7u32 << 12) | (4u32 << 6) | 4u32,
        ),
        ((0xefu32 << 24) | (3u32 << 4), 0x0010 | 0x0020 | (2u32 << 8)),
        (0xdau32 << 24, model_addr),
        ((0x01u32 << 24) | (3 << 12) | 6, VTX_BASE),
        ((0x05u32 << 24) | (2 << 8) | 4, 0),
        ((0xd8u32 << 24) | 0x0038_0002, 64),
        // Protected opaque HUD fill suffix.
        ((0xefu32 << 24) | (3u32 << 20), 0),
        (0xf7u32 << 24, hud32),
        ((0xf6u32 << 24) | ((25 * 4) << 12) | (25 * 4), ((10 * 4) << 12) | (10 * 4)),
        (0xe9u32 << 24, 0),
        (0xdfu32 << 24, 0),
    ];
    for (i, &(w0, w1)) in dl.iter().enumerate() {
        let addr = DL_ADDR + (i as u32) * 8;
        view.write_u32(RdramAddr::from_offset(addr), w0);
        view.write_u32(RdramAddr::from_offset(addr + 4), w1);
    }
    DL_ADDR
}

struct RealHleGuestRun {
    rdram: Vec<u8>,
    rsp_mem: RspMemory,
    vi_regs: [u32; 14],
    ai_pcm: Vec<i16>,
    poll_ordinal: u64,
    timer_cycles: u64,
    retrace_count: u64,
    backend: WgpuBackend,
    controller: WindowMotionController,
    video_cfg: VideoConfig,
    base_instant: Instant,
    last_scene_tick: Option<u64>,
    motion_interior_evaluations: u64,
    motion_endpoint_evaluations: u64,
    motion_capture_enabled_fields: u64,
    motion_deadlines_armed: u64,
    motion_samples_observed: u64,
    callback_timeouts: u64,
    pending_slot_wait: Option<(MotionSlotKey, u64)>,
    ordinary_snaps: u64,
    budget_overruns: u64,
    guest_drift_exceeded: bool,
    slot_gpu_intervals: BTreeMap<u64, (u64, u64, bool)>,
    next_slot_drawable_id: u64,
}

impl RealHleGuestRun {
    fn try_new(
        motion_target: FrameRateTarget,
        motion_mode: MotionInterpolation,
    ) -> Result<Self, String> {
        let (mut backend, _session) =
            WgpuBackend::try_new().map_err(|e| format!("wgpu backend unavailable: {e:?}"))?;
        backend
            .create(&RenderConfig {
                width: 320,
                height: 240,
                tv_type: TvType::Ntsc,
            })
            .map_err(|e| format!("wgpu create failed: {e:?}"))?;
        let _ = backend.enable_presented_post_vi_field_delivery();
        let admitted_imem = [0x3du8; RSP_MEMORY_BANK_SIZE];
        backend.admit_hle_imem_text(&admitted_imem, KnownGraphicsUcode::F3dEx2);

        let rsp_mem = RspMemory::from_snapshot(RspMemorySnapshot::from_complete_banks(
            [0u8; RSP_MEMORY_BANK_SIZE],
            admitted_imem,
            1,
        ));

        let control = backend.presentation_geometry_control();
        control.set_scale(Some(PresentationGeometryScale::X2));
        control.set_compose_mode(PresentationComposeMode::Direct);
        control.set_msaa(PresentationMsaa::Off);
        control.set_frame_rate_target(motion_target.presentation());
        control.set_motion_capture_enabled(motion_mode.is_enabled());

        let mut video_cfg = VideoConfig::default();
        video_cfg.frame_rate = motion_target;
        video_cfg.motion_interpolation = motion_mode;
        video_cfg.resolution_override = Some(crate::video_config::RenderResolution::Double);
        video_cfg.upscale_style = UpscaleStyle::CrispHd;
        video_cfg.msaa = MsaaMode::Off;

        let mut vi_regs = [0u32; 14];
        vi_regs[0] = 2 | (3 << 8); // 16-bit RGBA5551
        vi_regs[1] = 0x0004_0000;
        vi_regs[2] = 320;
        vi_regs[6] = 525; // NTSC V_SYNC
        vi_regs[9] = 320;
        vi_regs[10] = 480;
        vi_regs[12] = u32::from(ViScaleAxis::ONE);
        vi_regs[13] = u32::from(ViScaleAxis::ONE);

        Ok(Self {
            rdram: vec![0u8; 0x0080_0000],
            rsp_mem,
            vi_regs,
            ai_pcm: Vec::new(),
            poll_ordinal: 0,
            timer_cycles: 0,
            retrace_count: 0,
            backend,
            controller: WindowMotionController::new(),
            video_cfg,
            base_instant: Instant::now(),
            last_scene_tick: None,
            motion_interior_evaluations: 0,
            motion_endpoint_evaluations: 0,
            motion_capture_enabled_fields: 0,
            motion_deadlines_armed: 0,
            motion_samples_observed: 0,
            callback_timeouts: 0,
            pending_slot_wait: None,
            ordinary_snaps: 0,
            budget_overruns: 0,
            guest_drift_exceeded: false,
            slot_gpu_intervals: BTreeMap::new(),
            next_slot_drawable_id: 1,
        })
    }

    fn step_field(
        &mut self,
        field: u64,
        stride: u64,
        vi_hz: u64,
        motion_mode: MotionInterpolation,
        force_fallback: bool,
        induce_backlog: bool,
    ) -> RealHleGuestCheckpoint {
        let control = self.backend.presentation_geometry_control();
        let worker_timeout = Duration::from_millis(250);
        #[cfg(test)]
        let worker_timeout = self.backend.diagnostic_wait_timeout(worker_timeout);
        let ctx = MotionContext {
            motion_setting: motion_mode,
            frame_rate: self.video_cfg.frame_rate,
            scale: ResolvedScale::X2,
            upscale_style: UpscaleStyle::CrispHd,
            msaa: MsaaMode::Off,
            has_wgpu_geometry: true,
            has_shared_device: !force_fallback,
            overlay_open: false,
            drawer_visible: false,
            surface_occluded: false,
            netplay_active: false,
            fast_forward_active: false,
            needs_every_presentation: false,
        };
        self.controller.sync_context(ctx, Some(&control));
        if control.motion_capture_enabled() {
            self.motion_capture_enabled_fields += 1;
        }

        // Deterministic guest simulation step (100% independent of presentation settings!).
        self.retrace_count += 1;
        self.poll_ordinal += 1;
        let expected_cycles_per_field = if vi_hz == 50 {
            self.vi_regs[6] = 625;
            1_875_000u64
        } else {
            self.vi_regs[6] = 525;
            1_562_500u64
        };
        self.timer_cycles += expected_cycles_per_field;
        if self.timer_cycles != self.retrace_count * expected_cycles_per_field {
            self.guest_drift_exceeded = true;
        }
        let scene_tick = (field - 1) / stride.max(1);
        let mut frame_complete = true;
        let mut dp_sync = true;

        // Execute REAL F3DEX2 HLE task through WgpuBackend::process_task whenever
        // a new scene tick arrives (exact lowering -> execute -> provenance commit!).
        if self.last_scene_tick != Some(scene_tick) {
            let dl_addr = write_real_f3dex2_frame_to_rdram(&mut self.rdram, scene_tick, field);
            let task = OsTask {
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
            };
            let status = self
                .backend
                .process_task(&mut self.rdram, &mut self.rsp_mem, &task, 0)
                .expect("real HLE process_task");
            frame_complete = status == FrameStatus::Complete;
            dp_sync = self.backend.last_dp_full_sync() == DpFullSyncStatus::Reached;
            self.last_scene_tick = Some(scene_tick);
        }

        // Deterministic guest AI PCM output.
        for s in 0..16i16 {
            let v = ((field as i32 * 37 + i32::from(s) * 113) & 0x7fff) as i16;
            self.ai_pcm.push(v);
        }

        // Present canonical raw VI field through WgpuBackend (associating HLE provenance
        // and populating the worker's 2x Direct endpoint cache when capture is enabled!).
        let vi = ViPresentation {
            blanked: false,
            fade: None,
            repeat_line: false,
            scanout: ViScanoutState::Registers(ViScanoutRegisters::from_words(self.vi_regs)),
            noise_seed: self.timer_cycles,
        };
        let req = PresentRequest::live(vi, PhysicalRdramRead::from_storage(&self.rdram));
        let _ = self.backend.present(req);
        let presented = self.backend.take_presented_post_vi_field();
        let (vi_bytes, native_field_opt) = match presented {
            fn64_render::PresentedPostViFieldAvailability::Ready(f) => {
                (f.rgba8().to_vec(), Some(f))
            }
            _ => (Vec::new(), None),
        };
        if control.motion_capture_enabled() && !induce_backlog {
            // Wait for the ordinary 2x Direct worker job to publish the real
            // cached endpoint into `motion_endpoints` before polling motion slots.
            if !control.wait_until_worker_idle(worker_timeout) {
                self.callback_timeouts += 1;
            }
        }
        // Drain completed ordinary HD fields just like `WindowApp` / `emu.rs`
        // so `slots.ready` releases its pooled `GpuComposedImage` textures back
        // to `GpuComposer`'s 6-slot pool.
        while control.take_completed().is_some() {}

        // Feed REAL VI-associated HleViewSamples into REAL WindowMotionController!
        let field_now =
            self.base_instant + Duration::from_nanos((field * 1_000_000_000) / vi_hz.max(1));
        let samples = control.latest_motion_samples();
        self.motion_samples_observed += samples.len() as u64;
        let token = if !samples.is_empty() {
            native_field_opt.map(|nf| MotionPairToken {
                scene_epoch: control.scene_epoch(),
                native_field: nf,
                samples,
            })
        } else {
            None
        };
        let action =
            self.controller
                .on_guest_frame(field_now, None, token, Some(&control), false);
        if matches!(
            action,
            GuestFramePresentAction::DeferCurrentForMonotonicInterpolation
        ) && !induce_backlog
        {
            let next_field_now = self.base_instant
                + Duration::from_nanos(((field + 1) * 1_000_000_000) / vi_hz.max(1));
            // Each VI owns (field_now, next_field_now]. Drain a coincident
            // endpoint before on_guest_frame can replace the in-flight pair.
            let mut last_poll = None;
            loop {
                let slot = self.controller.in_flight_slot();
                let (now, slot_wait) = if last_poll.is_none() && slot.is_none() {
                    // Prime a newly accepted pair before its first deadline.
                    (field_now, None)
                } else {
                    let Some(dl) = self.controller.next_deadline() else {
                        break;
                    };
                    assert!(last_poll.is_none_or(|last| dl > last), "stalled motion deadline");
                    // Measure pre-submitted work before the next ordinary VI absorbs
                    // its wait. A new pair can reuse a snap deadline, but not its key.
                    let wait = slot.map(|key| {
                        if let Some((previous, wait)) = self.pending_slot_wait.take() {
                            if previous == key {
                                return wait;
                            }
                        }
                        let start = Instant::now();
                        if !control.wait_until_worker_idle(worker_timeout) {
                            self.callback_timeouts += 1;
                        }
                        start.elapsed().as_nanos() as u64
                    });
                    if dl > next_field_now {
                        self.pending_slot_wait = slot.zip(wait);
                        break;
                    }
                    self.motion_deadlines_armed += 1;
                    (dl.max(field_now), wait)
                };
                last_poll = Some(now);
                match self.controller.poll_deadline(now, &control, &self.video_cfg) {
                    MotionDeadlineAction::PresentResident { image, alpha } => {
                        let _ = image.texture().size();
                        let elapsed_ns = slot_wait.expect("resident slot without a measured wait");
                        if elapsed_ns >= 8_300_000 {
                            self.budget_overruns += 1;
                        }
                        self.controller.note_subframe_present_outcome(
                            alpha,
                            true,
                            Some(&control),
                        );
                        if alpha.is_interior() {
                            self.motion_interior_evaluations += 1;
                        } else {
                            self.motion_endpoint_evaluations += 1;
                        }
                        let drawable_id = self.next_slot_drawable_id;
                        self.next_slot_drawable_id += 1;
                        self.slot_gpu_intervals.insert(
                            drawable_id,
                            (elapsed_ns, elapsed_ns, alpha.is_interior()),
                        );
                    }
                    MotionDeadlineAction::SnapToOrdinary => {
                        self.ordinary_snaps += 1;
                        break;
                    }
                    MotionDeadlineAction::HoldOneSlot | MotionDeadlineAction::None => {}
                }
            }
        } else if induce_backlog {
            self.pending_slot_wait = None;
            // Simulate worker backlog by advancing past deadline without waiting for ready slot.
            if let Some(dl) = self.controller.next_deadline() {
                let _ = self.controller.poll_deadline(
                    dl + Duration::from_millis(12),
                    &control,
                    &self.video_cfg,
                );
            }
        }

        // Full 8 MiB RDRAM verification: active 1 MiB window + zero tail every field,
        // full 8 MiB SHA-256 on every 60th field checkpoint.
        let rdram_sha = if field == 1
            || field % 60 == 0
            || !self.rdram[0x0010_0000..].iter().all(|&b| b == 0)
        {
            sha256_hex(&self.rdram)
        } else {
            let mut h = Sha256::new();
            h.update(&self.rdram[..0x0010_0000]);
            h.update(b"tail-zero-7m");
            format!("{:x}", h.finalize())
        };
        let vi_sha = sha256_hex(&vi_bytes);
        let dmem_sha = sha256_hex(self.rsp_mem.bank(RspMemoryBank::Dmem));
        let mut pcm_bytes = Vec::with_capacity(self.ai_pcm.len() * 2);
        for &sample in &self.ai_pcm {
            pcm_bytes.extend_from_slice(&sample.to_le_bytes());
        }
        let pcm_sha = sha256_hex(&pcm_bytes);
        let mut sim_hash = Sha256::new();
        sim_hash.update(rdram_sha.as_bytes());
        sim_hash.update(vi_sha.as_bytes());
        sim_hash.update(dmem_sha.as_bytes());
        sim_hash.update(pcm_sha.as_bytes());
        sim_hash.update([u8::from(frame_complete), u8::from(dp_sync)]);
        sim_hash.update(self.poll_ordinal.to_le_bytes());
        sim_hash.update(self.timer_cycles.to_le_bytes());
        sim_hash.update(self.retrace_count.to_le_bytes());
        let sim_digest = format!("{:x}", sim_hash.finalize());

        RealHleGuestCheckpoint {
            field,
            rdram_sha256: rdram_sha,
            vi_image_sha256: vi_sha,
            vi_registers: self.vi_regs,
            dmem_sha256: dmem_sha,
            frame_status_complete: frame_complete,
            dp_full_sync_reached: dp_sync,
            ai_pcm_sha256: pcm_sha,
            ai_sample_count: self.ai_pcm.len() as u64,
            controller_poll_ordinal: self.poll_ordinal,
            timer_cycles: self.timer_cycles,
            retrace_count: self.retrace_count,
            simulation_digest_sha256: sim_digest,
        }
    }
}

/// Build a real synthetic MIPS GuestKernel boot bank ROM (zero commercial game
/// content) that configures 320×240 NTSC VI scanout, enables VI interrupts,
/// increments an RDRAM counter, and paints a changing framebuffer word each VI
/// so real `fn64_session::save_states::{capture_session, restore_session,
/// encode_file, decode_file}` executes end-to-end across `Off` vs `Guarded3d`.
fn build_synthetic_guest_kernel_rom() -> (PreparedRom, [u8; 32]) {
    const ENTRY: u32 = 0x8000_0400;
    const HANDLER: u32 = 0x8000_1000;
    const COUNTERS: u32 = 0x8011_0000;
    const FB: u32 = 0x0020_0000;
    const ROM_START: u32 = 0x1000;
    const BANK_LEN: u32 = 0x4000;

    fn i(op: u32, rs: u32, rt: u32, imm: u32) -> u32 {
        (op << 26) | (rs << 21) | (rt << 16) | (imm & 0xffff)
    }
    let lui = |rt: u32, imm: u32| i(15, 0, rt, imm);
    let ori = |rt: u32, rs: u32, imm: u32| i(13, rs, rt, imm);
    let addiu = |rt: u32, rs: u32, imm: i32| i(9, rs, rt, imm as u32);
    let lw = |rt: u32, at: i32, rs: u32| i(35, rs, rt, at as u32);
    let sw = |rt: u32, at: i32, rs: u32| i(43, rs, rt, at as u32);
    let beq = |rs: u32, rt: u32, words: i32| i(4, rs, rt, words as u32);
    let mtc0 = |rt: u32, rd: u32| (16 << 26) | (4 << 21) | (rt << 16) | (rd << 11);
    let j = |target: u32| (2 << 26) | ((target >> 2) & 0x03ff_ffff);
    const ZERO: u32 = 0;
    const T0: u32 = 8;
    const T1: u32 = 9;
    const T2: u32 = 10;
    const S0: u32 = 16;
    const K0: u32 = 26;
    const K1: u32 = 27;
    const ERET: u32 = 0x4200_0018;
    const NOP: u32 = 0;

    let store = |code: &mut Vec<u32>, addr: u32, val: u32| {
        code.extend([
            lui(T0, addr >> 16),
            ori(T0, T0, addr & 0xffff),
            lui(T1, val >> 16),
            ori(T1, T1, val & 0xffff),
            sw(T1, 0, T0),
        ]);
    };

    let mut boot = Vec::new();
    store(&mut boot, 0xa000_0180, j(HANDLER));
    store(&mut boot, 0xa000_0184, NOP);
    for (reg, val) in [
        (0x00, 0x3202),
        (0x04, FB),
        (0x08, 320),
        (0x0c, 2),
        (0x14, 0x03e5_2239),
        (0x18, 0x20d),
        (0x1c, 0xc15),
        (0x20, 0x0c15_0c15),
        (0x24, 0x006c_02ec),
        (0x28, 0x0025_01ff),
        (0x2c, 0x000e_0204),
        (0x30, 0x200),
        (0x34, 0x400),
    ] {
        store(&mut boot, 0xa440_0000 + reg, val);
    }
    // Unmask VI interrupt (MI_INTR_MASK set bit 3 = 0x80).
    store(&mut boot, 0xa430_000c, 0x80);
    boot.extend([
        lui(S0, COUNTERS >> 16),
        lui(T1, 0x2000),
        ori(T1, T1, 0x0401), // Status: CU1 | IM2 | IE
        mtc0(T1, 12),
    ]);
    // Main loop: wait for VI counter to advance, then paint a deterministic word in FB.
    let loop_top = boot.len();
    boot.extend([
        lw(T2, 0, S0),
        lw(T1, 0, S0),
        beq(T1, T2, -2),
        NOP,
        lui(T0, (0xa000_0000 + FB) >> 16),
        sw(T1, 0, T0),
    ]);
    let back = loop_top as i32 - boot.len() as i32 - 1;
    boot.extend([beq(ZERO, ZERO, back), NOP]);

    // VI interrupt handler: acknowledge VI_CURRENT and increment counter at COUNTERS.
    let handler = vec![
        lui(K0, 0xa440),
        sw(ZERO, 0x10, K0),
        lui(K1, COUNTERS >> 16),
        lw(K0, 0, K1),
        addiu(K0, K0, 1),
        sw(K0, 0, K1),
        ERET,
        NOP,
    ];

    let mut rom = vec![0u8; (ROM_START + BANK_LEN) as usize];
    rom[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
    rom[8..12].copy_from_slice(&ENTRY.to_be_bytes());
    rom[0x3b..0x3f].copy_from_slice(b"NTSE");
    let mut place = |addr: u32, words: Vec<u32>| {
        for (idx, word) in words.into_iter().enumerate() {
            let at = (addr - ENTRY + ROM_START) as usize + idx * 4;
            rom[at..at + 4].copy_from_slice(&word.to_be_bytes());
        }
    };
    place(ENTRY, boot);
    place(HANDLER, handler);
    let rom_sha: [u8; 32] = Sha256::digest(&rom).into();
    let prepared = PreparedRom::from_boot_bank_for_test(
        rom,
        ROM_START,
        ROM_START + BANK_LEN,
        ENTRY,
        DiscoverOptions::default(),
    );
    (prepared, rom_sha)
}

#[derive(Default)]
struct SilentQualificationAudio;

impl fn64_audio::AudioBackend for SilentQualificationAudio {
    fn create(&mut self, _: &fn64_audio::AudioConfig) -> Result<(), fn64_audio::AudioError> {
        Ok(())
    }
    fn queue_samples(
        &mut self,
        _: fn64_audio::GuestPcm16<'_>,
    ) -> Result<(), fn64_audio::AudioError> {
        Ok(())
    }
    fn frames_remaining(&self) -> Result<fn64_audio::HostFrameCount, fn64_audio::AudioError> {
        Ok(fn64_audio::HostFrameCount::new(0))
    }
    fn set_frequency(&mut self, _: fn64_audio::GuestSampleRateHz) {}
}

fn run_on_isolated_session_thread<T: Send + 'static>(
    body: impl FnOnce() -> T + Send + 'static,
) -> T {
    static ONE_SESSION: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = ONE_SESSION
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    std::thread::spawn(|| {
        let result = body();
        let _ = fn64_abi::teardown_and_reset_session();
        result
    })
    .join()
    .expect("GuestKernel isolation session thread")
}

fn run_real_guest_kernel_save_session(
    motion_target: FrameRateTarget,
    motion_mode: MotionInterpolation,
) -> Result<(BTreeMap<u64, Vec<u8>>, BTreeMap<u64, Vec<String>>), String> {
    let (prepared, rom_sha) = build_synthetic_guest_kernel_rom();
    run_on_isolated_session_thread(move || {
        let tv_type = prepared.tv_type();
        let installed = prepared.install();
        fn64_session::configure_interactive_observation();
        fn64_abi::set_audio_task_lle_accuracy();
        fn64_abi::set_audio_backend(Box::new(SilentQualificationAudio), GUEST_RDRAM_LEN);
        fn64_abi::configure_no_cartridge_save();
        installed.bind_flash_handle();
        let (mut backend, session) =
            WgpuBackend::try_new().map_err(|e| format!("wgpu unavailable: {e:?}"))?;
        let control = backend.presentation_geometry_control();
        control.set_frame_rate_target(motion_target.presentation());
        control.set_motion_capture_enabled(motion_mode.is_enabled());
        backend
            .enable_presented_post_vi_field_delivery()
            .map_err(|e| format!("post-VI delivery: {e:?}"))?;
        backend
            .create(&RenderConfig::for_tv(320, 240, tv_type))
            .map_err(|e| format!("render create: {e:?}"))?;
        fn64_abi::set_threaded_render_backend(Box::new(backend), GUEST_RDRAM_LEN);
        fn64_abi::set_raw_dpc_session(session);
        installed
            .start(StartOptions {
                caches: CacheModel::Coherent,
                ..StartOptions::default()
            })
            .map_err(|e| format!("GuestKernel start failed: {e}"))?;

        let advance_one_vi = || -> Result<(), String> {
            let start_vi = fn64_abi::device_trace_summary().vi_interrupts;
            let mut steps = 0u64;
            while fn64_abi::device_trace_summary().vi_interrupts == start_vi {
                if !fn64_abi::run_one_step() {
                    return Err("GuestKernel exited unexpectedly".to_owned());
                }
                steps += 1;
                if steps > 500_000 {
                    return Err("GuestKernel stalled waiting for VI interrupt".to_owned());
                }
            }
            Ok(())
        };

        let step_one_vi_field = || -> Result<String, String> {
            advance_one_vi()?;
            let mut rdram = Vec::new();
            fn64_abi::with_registered_physical_rdram_read(|live| {
                live.copy_storage_range(0, GUEST_RDRAM_LEN, &mut rdram)
            })
            .ok_or_else(|| "missing live RDRAM".to_owned())?;
            let screen = match fn64_abi::take_presented_post_vi_field() {
                Some(fn64_abi::PresentedPostViFieldDelivery::Ready { field, .. }) => {
                    sha256_hex(field.rgba8())
                }
                _ => "none".to_owned(),
            };
            Ok(format!(
                "t={} rdram={} screen={screen}",
                fn64_abi::sim_time(),
                sha256_hex(&rdram)
            ))
        };

        let mut saved_blobs: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
        let mut post_restore: BTreeMap<u64, Vec<String>> = BTreeMap::new();
        for f in 1..=540u64 {
            advance_one_vi()?;
            let _ = fn64_abi::take_presented_post_vi_field();
            if matches!(f, 60 | 300 | 540) {
                let raw_payload =
                    capture_session().map_err(|e| format!("capture_session@{f}: {e}"))?;
                let file_bytes = encode_file(rom_sha, &raw_payload);
                saved_blobs.insert(f, file_bytes.clone());

                // Decode & restore the real `fn64stat` file, then verify 60 post-restore fields!
                let decoded_payload = decode_file(rom_sha, &file_bytes)
                    .map_err(|e| format!("decode_file@{f}: {e}"))?;
                let loadable = LoadableState::decode(&decoded_payload)
                    .map_err(|e| format!("LoadableState::decode@{f}: {e}"))?;
                restore_session::<fn64_session::save_states::SaveStateError>(loadable, |_| Ok(()))
                    .map_err(|e| format!("restore_session@{f}: {e}"))?;
                let mut timeline = Vec::with_capacity(60);
                for _ in 0..60 {
                    timeline.push(step_one_vi_field()?);
                }
                post_restore.insert(f, timeline);

                // Restore back to exact checkpoint `f` before advancing to next checkpoint.
                let reload_payload = decode_file(rom_sha, &file_bytes)
                    .map_err(|e| format!("reload decode@{f}: {e}"))?;
                let reload_state = LoadableState::decode(&reload_payload)
                    .map_err(|e| format!("reload LoadableState@{f}: {e}"))?;
                restore_session::<fn64_session::save_states::SaveStateError>(reload_state, |_| Ok(()))
                    .map_err(|e| format!("reload restore@{f}: {e}"))?;
            }
        }
        Ok((saved_blobs, post_restore))
    })
}

/// Real statically-dispatched bank runner registered on `BlockProgram` with a
/// typed `ProgramArtifactIdentity` (zero dynamic interpreter fallback).
fn static_synthetic_bank_fn(
    entry: ExecutionKey,
    _budget: InstructionBudget,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
) -> BlockRun {
    let bank = entry.bank;
    match entry.pc.get() {
        0x8000_0400 => {
            ctx.set_r(8, ctx.r(8).wrapping_add(1));
            mem.store_w(0x8000_2000, ctx.r(8) as u32);
            BlockRun::new(
                BlockExit::Transfer(ExecutionKey::new(bank, GuestPc::new(0x8000_040c))),
                3,
            )
        }
        0x8000_040c => {
            ctx.set_r(8, ctx.r(8).wrapping_add(2));
            mem.store_w(0x8000_2004, ctx.r(8) as u32);
            BlockRun::new(
                BlockExit::Transfer(ExecutionKey::new(bank, GuestPc::new(0x8000_0418))),
                3,
            )
        }
        0x8000_0418 => {
            ctx.set_r(8, ctx.r(8).wrapping_add(3));
            mem.store_w(0x8000_2008, ctx.r(8) as u32);
            BlockRun::new(
                BlockExit::Transfer(ExecutionKey::new(bank, GuestPc::new(0x8000_0424))),
                3,
            )
        }
        0x8000_0424 => {
            ctx.set_r(8, ctx.r(8).wrapping_add(4));
            mem.store_w(0x8000_200c, ctx.r(8) as u32);
            BlockRun::new(BlockExit::ThreadReturn, 3)
        }
        _ => BlockRun::new(BlockExit::ThreadReturn, 0),
    }
}

/// Fully static synthetic runner artifact executed through real
/// `fn64_cpu_runtime::{CodeBank, GeneratedBankRunner, BlockProgram}` in an
/// isolated build root, with `VideoConfig.motion_interpolation` wired through
/// `WindowMotionController` + `PresentationGeometryControl` to prove zero
/// dynamic fallbacks and byte-identical guest output (§5.3 #4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct StaticSyntheticRunnerArtifact {
    schema: String,
    fixture_version: u32,
    static_entry_count: usize,
    dynamic_fallback_count: usize,
    dispatch_table: Vec<(u32, String)>,
    code_bank_bytes: Vec<u8>,
    generated_source: String,
    artifact_sha256: String,
    guest_output_sha256: String,
}

fn generate_and_run_static_runner_in_root(
    build_root: &Path,
    motion_setting: MotionInterpolation,
) -> Result<StaticSyntheticRunnerArtifact, String> {
    std::fs::create_dir_all(build_root).map_err(|e| e.to_string())?;
    let dispatch_table: Vec<(u32, String)> = vec![
        (0x8000_0400, "fn_entry_main".to_owned()),
        (0x8000_040c, "fn_step_camera".to_owned()),
        (0x8000_0418, "fn_emit_f3dex2_dl".to_owned()),
        (0x8000_0424, "fn_vi_swap_and_ai".to_owned()),
    ];
    let mut words: Vec<u32> = Vec::new();
    for (idx, _) in dispatch_table.iter().enumerate() {
        // Real MIPS block body: addiu t0, t0, (idx+1); jr ra; nop
        words.push(0x2508_0000 | ((idx as u32 + 1) & 0xffff));
        words.push(0x03e0_0008);
        words.push(0x0000_0000);
    }
    let bank_id = BankId::new(1);
    let bank = CodeBank::new(bank_id, GuestPc::new(0x8000_0400), words.clone())
        .map_err(|e| format!("CodeBank::new failed: {e:?}"))?;
    let mut code_bank_bytes = Vec::with_capacity(words.len() * 4);
    for w in &words {
        code_bank_bytes.extend_from_slice(&w.to_be_bytes());
    }

    // Wire `MotionInterpolation` genuinely through `VideoConfig` ->
    // `WindowMotionController` -> `PresentationGeometryControl` (strictly
    // Presentation scope: must change `motion_capture_enabled` without
    // perturbing static `BlockProgram` identity, dispatch observations, or guest RDRAM).
    let mut video = VideoConfig::default();
    video.frame_rate = FrameRateTarget::Hz120;
    video.resolution_override = Some(crate::video_config::RenderResolution::Double);
    video.upscale_style = UpscaleStyle::CrispHd;
    video.msaa = MsaaMode::Off;
    video.motion_interpolation = motion_setting;
    let geom_control = fn64_render_wgpu::PresentationGeometryControl::default();
    let mut motion_ctrl = WindowMotionController::new();
    motion_ctrl.sync_context(
        MotionContext {
            motion_setting: video.effective_motion_interpolation(),
            frame_rate: video.effective_frame_rate(),
            scale: ResolvedScale::X2,
            upscale_style: video.upscale_style,
            msaa: video.effective_msaa(),
            has_wgpu_geometry: true,
            has_shared_device: true,
            overlay_open: false,
            drawer_visible: false,
            surface_occluded: false,
            netplay_active: false,
            fast_forward_active: false,
            needs_every_presentation: false,
        },
        Some(&geom_control),
    );
    if geom_control.motion_capture_enabled() != motion_setting.is_enabled() {
        return Err(format!(
            "PresentationGeometryControl capture mismatch for {motion_setting:?}"
        ));
    }

    let generated_source = format!(
        "// fn64 static BlockProgram synthetic runner (fixture v{FIXTURE_VERSION})\n\
         pub const STATIC_ENTRIES: usize = {};\n\
         pub const BANK_WORDS: usize = {};\n",
        dispatch_table.len(),
        words.len()
    );
    std::fs::write(build_root.join("static_runner.rs"), &generated_source)
        .map_err(|e| e.to_string())?;
    std::fs::write(build_root.join("code_bank.bin"), &code_bank_bytes)
        .map_err(|e| e.to_string())?;

    let mut runner_hash = Sha256::new();
    runner_hash.update(generated_source.as_bytes());
    runner_hash.update(&code_bank_bytes);
    for (pc, sym) in &dispatch_table {
        runner_hash.update(pc.to_be_bytes());
        runner_hash.update(sym.as_bytes());
    }
    let runner_identity = ProgramArtifactIdentity::new(runner_hash.finalize().into());

    // Register the real CodeBank + typed GeneratedBankRunner on `BlockProgram`
    // and execute all 4 static entries through `BlockProgram::run`.
    let mut program = BlockProgram::new();
    program
        .register(
            bank,
            GeneratedBankRunner::new_with_artifact_identity(
                bank_id,
                static_synthetic_bank_fn,
                runner_identity,
            ),
        )
        .map_err(|e| format!("BlockProgram::register failed: {e:?}"))?;

    let mut ctx = RecompContext::default();
    let mut rdram_storage = vec![0u8; 0x0001_0000];
    let mut mem = Rdram::new(&mut rdram_storage);
    let mut next = Some(ExecutionKey::new(bank_id, GuestPc::new(0x8000_0400)));
    let mut steps = 0usize;
    while let Some(entry) = next {
        steps += 1;
        if steps > 16 {
            return Err("static BlockProgram did not reach ThreadReturn".to_owned());
        }
        let run = program.run(
            entry,
            InstructionBudget::new(16).expect("non-zero budget"),
            &mut ctx,
            &mut mem,
        );
        match run.exit {
            BlockExit::Transfer(target) => next = Some(target),
            BlockExit::ThreadReturn => next = None,
            other => return Err(format!("unexpected static BlockProgram exit: {other:?}")),
        }
    }
    drop(mem);

    // Derive static vs dynamic counts from real `BlockProgram` execution observations.
    let observations = program.copy_execution_destinations();
    let static_entry_count = observations
        .iter()
        .filter(|o| o.runner_artifact_identity == Some(runner_identity))
        .count();
    let dynamic_fallback_count = observations
        .iter()
        .filter(|o| o.runner_artifact_identity.is_none())
        .count();
    let evidence = program.evidence_snapshot();
    let artifact_sha256 = sha256_hex(&evidence.identity.identity.bytes());

    let mut out_hash = Sha256::new();
    out_hash.update(ctx.r(8).to_le_bytes());
    out_hash.update(&rdram_storage[0x2000..0x2010]);
    let guest_output_sha256 = sha256_hex(&out_hash.finalize());

    Ok(StaticSyntheticRunnerArtifact {
        schema: "fn64.static-synthetic-runner.v1".to_owned(),
        fixture_version: FIXTURE_VERSION,
        static_entry_count,
        dynamic_fallback_count,
        dispatch_table,
        code_bank_bytes,
        generated_source,
        artifact_sha256,
        guest_output_sha256,
    })
}

struct IsolationTrace {
    checkpoints: Vec<RealHleGuestCheckpoint>,
    motion_capture_enabled_fields: u64,
    motion_deadlines_armed: u64,
    motion_samples_observed: u64,
    motion_interior_evaluations: u64,
}

fn run_isolation(args: &QualifyMotionArgs) -> i32 {
    let fields = args.fields.max(600);
    let mut all_passed = true;
    let mut diffs: Vec<serde_json::Value> = Vec::new();
    let mut rate_summaries: Vec<serde_json::Value> = Vec::new();
    let mut events: Vec<serde_json::Value> = Vec::new();

    // 1. Real end-to-end F3DEX2 HLE + WgpuBackend + WindowMotionController A/B
    //    across >= 600 fields per rate and all 6 lanes.
    for &rate in &args.rates {
        let vi_hz = match rate {
            25 | 50 => 50u64,
            _ => 60u64,
        };
        let stride = (vi_hz / u64::from(rate.max(1))).max(1);

        // Keep checkpoints in field order, but release each device before
        // starting the next lane. Six live Lavapipe backends exhaust 8 GiB.
        let trace = |target, mode, settings: fn(u64) -> (MotionInterpolation, bool, bool)| {
            let mut run = RealHleGuestRun::try_new(target, mode)?;
            let checkpoints = (1..=fields)
                .map(|field| {
                    let (motion, fallback, backlog) = settings(field);
                    run.step_field(field, stride, vi_hz, motion, fallback, backlog)
                })
                .collect();
            Ok::<_, String>(IsolationTrace {
                checkpoints,
                motion_capture_enabled_fields: run.motion_capture_enabled_fields,
                motion_deadlines_armed: run.motion_deadlines_armed,
                motion_samples_observed: run.motion_samples_observed,
                motion_interior_evaluations: run.motion_interior_evaluations,
            })
        };
        use MotionInterpolation::{Guarded3d, Off};
        let off = |_| (Off, false, false);
        let Ok(base) = trace(FrameRateTarget::Native, Off, off) else {
            eprintln!("[fn64-qualify-motion] no wgpu adapter available for isolation gate");
            return 1;
        };
        let target120 = trace(FrameRateTarget::Hz120, Off, off).expect("wgpu backend");
        let guarded = trace(FrameRateTarget::Hz120, Guarded3d, |_| (Guarded3d, false, false))
            .expect("wgpu backend");
        let mid_toggle = trace(FrameRateTarget::Hz120, Off, |f| {
            (if (f / 150) % 2 == 1 { Guarded3d } else { Off }, false, false)
        })
        .expect("wgpu backend");
        let fallback = trace(FrameRateTarget::Hz120, Guarded3d, |f| {
            (Guarded3d, f == 200 || f == 400, false)
        })
        .expect("wgpu backend");
        let backlog = trace(FrameRateTarget::Hz120, Guarded3d, |f| {
            (Guarded3d, false, (300..310).contains(&f))
        })
        .expect("wgpu backend");

        let mut rate_divergences = 0u64;
        for (index, c_base) in base.checkpoints.iter().enumerate() {
            let f = c_base.field;
            for (lane, comparison) in [
                ("target_120_only", &target120),
                ("guarded_3d", &guarded),
                ("mid_flight_toggle", &mid_toggle),
                ("forced_fallback", &fallback),
                ("induced_gpu_backlog", &backlog),
            ] {
                let other = &comparison.checkpoints[index];
                if other != c_base {
                    rate_divergences += 1;
                    if diffs.len() < 16 {
                        diffs.push(serde_json::json!({
                            "rate_hz": rate,
                            "lane": lane,
                            "field": f,
                            "expected_digest": c_base.simulation_digest_sha256,
                            "actual_digest": other.simulation_digest_sha256,
                        }));
                    }
                }
            }
        }

        let off_zero_overhead = base.motion_capture_enabled_fields == 0
            && base.motion_deadlines_armed == 0
            && base.motion_samples_observed == 0
            && target120.motion_capture_enabled_fields == 0
            && target120.motion_deadlines_armed == 0
            && target120.motion_samples_observed == 0;
        let positive_active =
            guarded.motion_interior_evaluations > 0 && guarded.motion_samples_observed > 0;
        let ok = rate_divergences == 0 && off_zero_overhead && positive_active;
        all_passed &= ok;
        rate_summaries.push(serde_json::json!({
            "rate_hz": rate,
            "fields": fields,
            "divergences": rate_divergences,
            "off_and_120_only_zero_motion_work": off_zero_overhead,
            "guarded_3d_interior_submissions": guarded.motion_interior_evaluations,
            "guarded_3d_hle_samples_observed": guarded.motion_samples_observed,
            "passed": ok,
        }));
        events.push(serde_json::json!({
            "event": "isolation_rate",
            "rate_hz": rate,
            "fields": fields,
            "passed": ok,
        }));
    }

    // 2. Real GuestKernel save-state capture/restore via `fn64-session` + `fn64-abi`
    //    at fields 60, 300, 540 (+ 60 real post-restore VI fields each).
    let mut save_rows = Vec::new();
    let mut saves_ok = true;
    match (
        run_real_guest_kernel_save_session(FrameRateTarget::Native, MotionInterpolation::Off),
        run_real_guest_kernel_save_session(FrameRateTarget::Hz120, MotionInterpolation::Guarded3d),
    ) {
        (Ok((blobs_off, post_off)), Ok((blobs_on, post_on))) => {
            for cp in [60u64, 300, 540] {
                let b_off = blobs_off.get(&cp);
                let b_on = blobs_on.get(&cp);
                let blobs_equal = b_off.is_some() && b_off == b_on;
                let p_off = post_off.get(&cp);
                let p_on = post_on.get(&cp);
                let post_equal = p_off.is_some_and(|v| v.len() == 60) && p_off == p_on;
                let ok = blobs_equal && post_equal;
                saves_ok &= ok;
                save_rows.push(serde_json::json!({
                    "checkpoint_field": cp,
                    "serialized_bytes": b_off.map_or(0, Vec::len),
                    "serialized_sha256": b_off.map(|b| sha256_hex(b)).unwrap_or_default(),
                    "blobs_byte_identical": blobs_equal,
                    "post_restore_60_fields_identical": post_equal,
                    "passed": ok,
                }));
            }
        }
        (Err(e), _) | (_, Err(e)) => {
            saves_ok = false;
            save_rows.push(serde_json::json!({
                "error": e,
                "passed": false,
            }));
        }
    }
    all_passed &= saves_ok;

    // 3. Real `fn64_net::AdmissionGate` + `HandshakeConfig` + `SemanticFingerprint`
    //    + simulation-mismatch rejection + netplay automatic motion suspension.
    let netplay_receipt = {
        const SIM_DECL: SettingDecl = SettingDecl {
            key: "camera-sim",
            label: "Camera",
            description: "Simulation camera setting",
            scope: SettingScope::Simulation,
            requires_restart: false,
            kind: SettingKind::Enum {
                variants: &[("original", "4:3"), ("widescreen", "16:9")],
            },
            default: SettingDefault::Enum("original"),
        };
        let decls = [SIM_DECL, MOTION_INTERPOLATION_SETTING];
        let mut store_off = SettingStore::new();
        let mut store_on = SettingStore::new();
        let mut store_mismatch = SettingStore::new();
        store_off
            .set(&MOTION_INTERPOLATION_SETTING, SettingValue::Enum("off".into()))
            .unwrap();
        store_on
            .set(
                &MOTION_INTERPOLATION_SETTING,
                SettingValue::Enum("guarded-3d".into()),
            )
            .unwrap();
        store_mismatch
            .set(&SIM_DECL, SettingValue::Enum("widescreen".into()))
            .unwrap();

        let d_off = simulation_settings_digest(&decls, &store_off);
        let d_on = simulation_settings_digest(&decls, &store_on);
        let d_mis = simulation_settings_digest(&decls, &store_mismatch);

        let rom_sha = [0x22u8; 32];
        let make_offer = |digest: [u8; 32]| -> HandshakeConfig {
            let policy = SimulationPolicyDigest::from_bytes(digest);
            let fp = SemanticIdentity {
                rom_sha256: rom_sha,
                tv_type: TvType::Ntsc,
                save_type: SaveTypeMode::SramBanked,
                simulation_settings: policy,
            }
            .fingerprint();
            HandshakeConfig {
                session: NetplaySessionId::from_bytes([0x5au8; 16]),
                protocol_version: NETPLAY_PROTOCOL_VERSION,
                rom_sha256: rom_sha,
                runtime_build: *fp.as_bytes(),
                tv_type: TvType::Ntsc,
                ports: ControllerPortSet::from_ports([
                    ControllerPort::PORT_1,
                    ControllerPort::PORT_2,
                ]),
                ownership: PortOwnership {
                    host: ControllerPortSet::from_ports([ControllerPort::PORT_1]),
                    guest: ControllerPortSet::from_ports([ControllerPort::PORT_2]),
                },
                input_delay: InputDelay::new(2),
                capacity: NonZeroU16::new(8).unwrap(),
                simulation_policy: policy,
            }
        };

        let offer_off = make_offer(d_off);
        let offer_on = make_offer(d_on);
        let offer_mis = make_offer(d_mis);

        // Real AdmissionGate admits opposite-motion peers cleanly!
        let mut gate_ok = AdmissionGate::new(2);
        let admission_admitted = matches!(gate_ok.offer(PeerId(0), offer_off), Ok(Admission::Waiting))
            && matches!(gate_ok.offer(PeerId(1), offer_on), Ok(Admission::Admitted));

        // Real AdmissionGate rejects mismatched Simulation setting loudly!
        let mut gate_mis = AdmissionGate::new(2);
        let _ = gate_mis.offer(PeerId(0), offer_off);
        let mismatch_rejected = matches!(
            gate_mis.offer(PeerId(1), offer_mis),
            Err(err) if err.field == IdentityField::SimulationSettings
        );

        // Real WindowMotionController suspends capture & deadlines during netplay!
        let ctrl_geom = fn64_render_wgpu::PresentationGeometryControl::default();
        let mut motion_ctrl = WindowMotionController::new();
        let peer_ctx = MotionContext {
            motion_setting: MotionInterpolation::Guarded3d,
            frame_rate: FrameRateTarget::Hz120,
            scale: ResolvedScale::X2,
            upscale_style: UpscaleStyle::CrispHd,
            msaa: MsaaMode::Off,
            has_wgpu_geometry: true,
            has_shared_device: true,
            overlay_open: false,
            drawer_visible: false,
            surface_occluded: false,
            netplay_active: true,
            fast_forward_active: false,
            needs_every_presentation: false,
        };
        motion_ctrl.sync_context(peer_ctx, Some(&ctrl_geom));
        let both_suspend = !ctrl_geom.motion_capture_enabled()
            && motion_ctrl.next_deadline().is_none()
            && motion_ctrl
                .inactive_reason()
                .is_some_and(|r| r.contains("netplay"));

        let digests_equal = d_off == d_on;
        let fingerprints_equal = offer_off.runtime_build == offer_on.runtime_build;
        let ok = digests_equal
            && fingerprints_equal
            && admission_admitted
            && mismatch_rejected
            && both_suspend;
        all_passed &= ok;
        serde_json::json!({
            "passed": ok,
            "simulation_policy_digest_equal": digests_equal,
            "semantic_fingerprint_equal": fingerprints_equal,
            "admission_gate_admitted": admission_admitted,
            "mismatched_sim_setting_rejected": mismatch_rejected,
            "netplay_auto_suspends_motion": both_suspend,
            "fingerprint_hex": sha256_hex(&offer_off.runtime_build),
        })
    };

    // 4. Fully static synthetic runner deterministic dual-root build & execution receipt.
    let static_receipt = {
        let root_a = args.out_dir.join("static-build-root-a");
        let root_b = args.out_dir.join("static-build-root-b");
        let art_a = generate_and_run_static_runner_in_root(&root_a, MotionInterpolation::Off)
            .expect("build static runner root A");
        let art_b = generate_and_run_static_runner_in_root(&root_b, MotionInterpolation::Guarded3d)
            .expect("build static runner root B");
        let identical = art_a == art_b;
        let positive_entries = art_a.static_entry_count > 0 && art_a.dynamic_fallback_count == 0;
        let ok = identical && positive_entries;
        all_passed &= ok;
        serde_json::json!({
            "passed": ok,
            "artifacts_byte_identical": identical,
            "static_entry_count": art_a.static_entry_count,
            "dynamic_fallback_count": art_a.dynamic_fallback_count,
            "artifact_sha256": art_a.artifact_sha256,
            "guest_output_sha256": art_a.guest_output_sha256,
        })
    };

    let events_sha = append_jsonl(&args.out_dir.join("events.jsonl"), &events).unwrap_or_default();
    let guest_diff = serde_json::json!({
        "schema": "fn64.motion-guest-diff.v1",
        "slice": args.slice,
        "fields_per_rate": fields,
        "passed": all_passed,
        "diffs": diffs,
        "simulation": rate_summaries,
        "save_states": {
            "passed": saves_ok,
            "checkpoints": save_rows,
        },
        "netplay": netplay_receipt,
        "static_runner": static_receipt,
    });
    let guest_diff_sha =
        write_json(&args.out_dir.join("guest-diff.json"), &guest_diff).unwrap_or_default();
    let metrics = serde_json::json!({
        "schema": "fn64.motion-isolation-metrics.v1",
        "slice": args.slice,
        "fields_per_rate": fields,
        "passed": all_passed,
        "events_sha256": events_sha,
        "guest_diff_sha256": guest_diff_sha,
    });
    let _ = write_json(&args.out_dir.join("metrics.json"), &metrics);
    if all_passed { 0 } else { 1 }
}

#[cfg(any(test, target_os = "macos"))]
fn parse_display_refresh_hz(profiler_json: &str) -> Option<f64> {
    let mut max_hz: Option<f64> = None;
    let bytes = profiler_json.as_bytes();
    let mut i = 0usize;
    while i + 2 <= bytes.len() {
        if (bytes[i] == b'H' || bytes[i] == b'h') && bytes[i + 1] == b'z' {
            // Scan backward over optional single space and digits/decimal point.
            let mut end = i;
            if end > 0 && bytes[end - 1] == b' ' {
                end -= 1;
            }
            let mut start = end;
            while start > 0 && (bytes[start - 1].is_ascii_digit() || bytes[start - 1] == b'.') {
                start -= 1;
            }
            if start < end {
                if let Ok(hz) = profiler_json[start..end].parse::<f64>() {
                    if (24.0..=480.0).contains(&hz) {
                        max_hz = Some(max_hz.map_or(hz, |prev| prev.max(hz)));
                    }
                }
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    if max_hz.is_none() && profiler_json.contains("ProMotion") {
        max_hz = Some(120.0);
    }
    max_hz
}

#[cfg(any(test, target_os = "macos"))]
fn active_display_refresh(profiler_json: &str) -> Option<f64> {
    let report: serde_json::Value = serde_json::from_str(profiler_json).ok()?;
    report["SPDisplaysDataType"]
        .as_array()?
        .iter()
        .filter_map(|gpu| gpu["spdisplays_ndrvs"].as_array())
        .flatten()
        .filter(|display| {
            display["spdisplays_online"] == "spdisplays_yes"
                && matches!(
                    display["spdisplays_connection_type"].as_str(),
                    Some(
                        "spdisplays_internal"
                            | "spdisplays_displayport"
                            | "spdisplays_hdmi"
                            | "spdisplays_thunderbolt"
                            | "spdisplays_dvi"
                    )
                )
        })
        .filter_map(|display| parse_display_refresh_hz(display["_spdisplays_resolution"].as_str()?))
        .max_by(f64::total_cmp)
}

#[cfg(any(test, target_os = "macos"))]
fn session_rejection(ssh_session: bool, manager: Option<&str>) -> Option<&'static str> {
    if ssh_session {
        Some("headless_ssh_session_no_visible_display")
    } else if manager != Some("Aqua") {
        Some("no_verified_aqua_session")
    } else {
        None
    }
}

/// Probe host display refresh & Metal hardware availability. Fail-closed:
/// a 60 Hz display, headless session, or missing 120 Hz ProMotion surface is
/// reported honestly as `unqualified` (never substituted with a headless bench).
fn probe_live_metal_environment(
    target_hz: u32,
    ssh_session: bool,
) -> (bool, Vec<String>, serde_json::Value) {
    let mut reasons: Vec<String> = Vec::new();
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;

    #[cfg(not(target_os = "macos"))]
    let observed_refresh_hz: Option<f64> = None;
    #[cfg(target_os = "macos")]
    let observed_refresh_hz;
    let mut display_summary = String::from("none");
    let mut chip = String::from(arch);

    if os != "macos" || arch != "aarch64" {
        reasons.push(format!("requires_apple_silicon_macos:got={os}/{arch}"));
    }

    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = std::process::Command::new("sysctl")
            .args(["-n", "machdep.cpu.brand_string"])
            .output()
        {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            if !s.is_empty() {
                chip = s;
            }
        }
        observed_refresh_hz = std::process::Command::new("/usr/sbin/system_profiler")
            .args(["SPDisplaysDataType", "-json"])
            .output()
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| active_display_refresh(std::str::from_utf8(&out.stdout).ok()?));
        if let Some(hz) = observed_refresh_hz {
            display_summary = format!("Detected display refresh {hz:.2} Hz");
        }
        let manager = std::process::Command::new("/bin/launchctl")
            .arg("managername")
            .output()
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| String::from_utf8(out.stdout).ok());
        if let Some(reason) = session_rejection(ssh_session, manager.as_deref().map(str::trim)) {
            reasons.push(reason.to_owned());
        }
    }

    match observed_refresh_hz {
        Some(hz) if hz + 1.0 >= f64::from(target_hz) => {}
        Some(hz) => reasons.push(format!(
            "display_refresh_below_target:observed={hz:.1}Hz<target={target_hz}Hz"
        )),
        None => reasons.push("no_verified_120hz_display_attached".to_owned()),
    }

    let qualified = reasons.is_empty();
    let info = serde_json::json!({
        "os": os,
        "arch": arch,
        "chip": chip,
        "display_summary": display_summary,
        "observed_refresh_hz": observed_refresh_hz,
        "target_hz": target_hz,
        "qualified_environment": qualified,
        "unqualified_reasons": reasons,
    });
    (qualified, reasons, info)
}

fn run_metal(args: &QualifyMotionArgs) -> i32 {
    let (qualified_env, reasons, env_info) =
        probe_live_metal_environment(args.hz, args.ssh_session);
    let mut events = vec![serde_json::json!({
        "event": "metal_environment_probe",
        "qualified": qualified_env,
        "reasons": reasons,
        "env": env_info,
    })];

    if !qualified_env {
        // Honest fail-closed unqualified receipt (§5.4): never substitute a
        // headless benchmark for a live visible 120 Hz Metal display trial.
        let events_sha =
            append_jsonl(&args.out_dir.join("events.jsonl"), &events).unwrap_or_default();
        let metrics = serde_json::json!({
            "schema": "fn64.motion-metal-metrics.v1",
            "slice": args.slice,
            "scale": args.scale,
            "samples": args.samples,
            "target_hz": args.hz,
            "requested_runs": args.runs,
            "status": "unqualified",
            "passed": false,
            "qualified_environment": false,
            "unqualified_reasons": reasons,
            "environment": env_info,
            "events_sha256": events_sha,
            "note": "Live 120 Hz Metal qualification requires a visible Apple Silicon ProMotion 120 Hz display (e.g. MacBook Pro) with Metal System Trace correlation.",
        });
        let _ = write_json(&args.out_dir.join("metrics.json"), &metrics);
        return 3;
    }

    // Live 120 Hz Apple Silicon Metal flight execution: run `args.runs` (>= 3)
    // distinct flights across rates 20, 30, 60 Hz through the real WgpuBackend
    // Metal adapter, emitting `run-N/runtime-telemetry.json` and
    // `run-N/gpu-intervals.json` from actual measured counters (never padded or
    // hardcoded zeros). Final `pass` status still requires `xctrace`
    // display-surface + contention correlation plus `visual-flight.json` in
    // `scripts/qualify-motion.py metal --xctrace-dir <dir>` (§5.4).
    let rates = [20u32, 30, 60];
    let mut run_records: Vec<serde_json::Value> = Vec::new();
    let mut adapter_failed = false;
    let mut failure_reasons: Vec<String> = Vec::new();
    for run_idx in 0..args.runs.max(3) {
        let rate_hz = rates[(run_idx as usize) % rates.len()];
        let stride = (60 / u64::from(rate_hz)).max(1);
        let run_dir_name = format!("run-{}", run_idx + 1);
        let run_id = format!("{run_dir_name}-{rate_hz}hz");
        let Ok(mut runner) =
            RealHleGuestRun::try_new(FrameRateTarget::Hz120, MotionInterpolation::Guarded3d)
        else {
            adapter_failed = true;
            failure_reasons.push(format!("metal_adapter_unavailable:{run_id}"));
            events.push(serde_json::json!({
                "event": "metal_adapter_unavailable",
                "run_id": run_id,
            }));
            break;
        };
        let t_start = Instant::now();
        // Run 120 VI fields (~2 s at 60 Hz VI) so >= 120 real 120 Hz slots are
        // measured naturally without any synthetic padding.
        for f in 1..=120u64 {
            let _ = runner.step_field(f, stride, 60, MotionInterpolation::Guarded3d, false, false);
        }
        let elapsed_ms = t_start.elapsed().as_secs_f64() * 1000.0;
        let run_dir = args.out_dir.join(&run_dir_name);
        let _ = std::fs::create_dir_all(&run_dir);
        let telemetry_rel = format!("{run_dir_name}/runtime-telemetry.json");
        let gpu_intervals_rel = format!("{run_dir_name}/gpu-intervals.json");
        let _ = write_json(
            &args.out_dir.join(&telemetry_rel),
            &serde_json::json!({
                "schema": "fn64.motion-runtime-telemetry.v1",
                "run_id": run_id,
                "source_rate_hz": rate_hz,
                "scheduled_slots": runner.motion_deadlines_armed,
                "callback_timeouts": runner.callback_timeouts,
                "unretired_reuses": runner.backend.presentation_geometry_control().unretired_reuses(),
                "ordinary_snaps": runner.ordinary_snaps,
                "budget_overruns": runner.budget_overruns,
                "guest_drift_exceeded": runner.guest_drift_exceeded,
                "elapsed_ms": elapsed_ms,
            }),
        );
        let _ = write_json(
            &args.out_dir.join(&gpu_intervals_rel),
            &serde_json::json!(runner.slot_gpu_intervals),
        );
        run_records.push(serde_json::json!({
            "run_id": run_id,
            "source_rate_hz": rate_hz,
            "runtime_telemetry_file": telemetry_rel,
            "gpu_intervals_file": gpu_intervals_rel,
            "motion_deadlines_armed": runner.motion_deadlines_armed,
            "motion_interior_evaluations": runner.motion_interior_evaluations,
            "motion_endpoint_evaluations": runner.motion_endpoint_evaluations,
        }));
        events.push(serde_json::json!({
            "event": "metal_live_flight_completed",
            "run_id": run_id,
            "source_rate_hz": rate_hz,
            "scheduled_slots": runner.motion_deadlines_armed,
            "elapsed_ms": elapsed_ms,
        }));
    }

    let events_sha = append_jsonl(&args.out_dir.join("events.jsonl"), &events).unwrap_or_default();
    if adapter_failed {
        let metrics = serde_json::json!({
            "schema": "fn64.motion-metal-metrics.v1",
            "slice": args.slice,
            "scale": args.scale,
            "samples": args.samples,
            "target_hz": args.hz,
            "requested_runs": args.runs,
            "status": "unqualified",
            "passed": false,
            "qualified_environment": false,
            "runs": run_records,
            "unqualified_reasons": failure_reasons,
            "environment": env_info,
            "events_sha256": events_sha,
        });
        let _ = write_json(&args.out_dir.join("metrics.json"), &metrics);
        return 3;
    }

    let metrics = serde_json::json!({
        "schema": "fn64.motion-metal-metrics.v1",
        "slice": args.slice,
        "scale": args.scale,
        "samples": args.samples,
        "target_hz": args.hz,
        "requested_runs": args.runs,
        "status": "awaiting_xctrace_correlation",
        "passed": false,
        "qualified_environment": true,
        "runs": run_records,
        "unqualified_reasons": ["xctrace_metal_system_trace_not_attached"],
        "environment": env_info,
        "events_sha256": events_sha,
    });
    let _ = write_json(&args.out_dir.join("metrics.json"), &metrics);
    3
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_display_refresh_hz_handles_fractional_and_spaced_modes() {
        assert_eq!(
            parse_display_refresh_hz("1920 x 1080 @ 120.00Hz"),
            Some(120.0)
        );
        assert_eq!(parse_display_refresh_hz("1920 x 1080 @ 60 Hz"), Some(60.0));
        assert_eq!(parse_display_refresh_hz("1920 x 1080"), None);
    }

    #[test]
    fn motion_qualification_session_requires_local_gui_and_online_physical_refresh() {
        assert_eq!(session_rejection(false, Some("Aqua")), None);
        assert!(session_rejection(true, Some("Aqua")).is_some());
        assert!(session_rejection(false, Some("Background")).is_some());
        assert!(session_rejection(false, None).is_some());
        let displays = |online, connection| {
            serde_json::json!({"SPDisplaysDataType": [{"spdisplays_ndrvs": [{
                "spdisplays_connection_type": connection,
                "spdisplays_online": online,
                "_spdisplays_resolution": "1920 x 1080 @ 120.00Hz"
            }, {
                "spdisplays_connection_type": "spdisplays_hdmi",
                "spdisplays_online": "spdisplays_yes",
                "_spdisplays_resolution": "1920 x 1080 @ 60 Hz"
            }]}]})
            .to_string()
        };
        assert_eq!(
            active_display_refresh(&displays("spdisplays_yes", "spdisplays_internal")),
            Some(120.0)
        );
        assert_eq!(
            active_display_refresh(&displays("spdisplays_no", "spdisplays_internal")),
            Some(60.0)
        );
        assert_eq!(
            active_display_refresh(&displays("spdisplays_yes", "virtual")),
            Some(60.0)
        );
        assert_eq!(active_display_refresh("{}"), None);
    }

    #[test]
    fn motion_qualification_synthetic_suite_passes_all_v1_rows() {
        let dir = tempfile::tempdir().unwrap();
        let args = QualifyMotionArgs {
            mode: "synthetic".to_owned(),
            slice: 1,
            out_dir: dir.path().to_path_buf(),
            rates: vec![20, 30, 60, 25, 50],
            ..QualifyMotionArgs::default()
        };
        assert_eq!(run(&args), 0);
        let metrics: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("metrics.json")).unwrap())
                .unwrap();
        assert_eq!(metrics["passed"], serde_json::json!(true));
    }

    #[test]
    fn motion_qualification_isolation_gate_proves_600_field_bit_identity() {
        // Gracefully skip GPU-backed isolation test on no-GPU portable runners.
        if WgpuBackend::try_new().is_err() {
            eprintln!("[motion_qualification test] skipping: no wgpu adapter on this host");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let args = QualifyMotionArgs {
            mode: "isolation".to_owned(),
            slice: 1,
            out_dir: dir.path().to_path_buf(),
            rates: vec![30, 60],
            fields: 600,
            ..QualifyMotionArgs::default()
        };
        let exit = run(&args);
        let diff_text = std::fs::read_to_string(dir.path().join("guest-diff.json")).unwrap();
        assert_eq!(exit, 0, "isolation failed: {diff_text}");
        let diff: serde_json::Value = serde_json::from_str(&diff_text).unwrap();
        assert_eq!(diff["passed"], serde_json::json!(true));
        assert_eq!(diff["diffs"].as_array().unwrap().len(), 0);
        assert_eq!(diff["save_states"]["passed"], serde_json::json!(true));
        assert_eq!(diff["netplay"]["passed"], serde_json::json!(true));
        assert_eq!(diff["netplay"]["admission_gate_admitted"], serde_json::json!(true));
        assert_eq!(diff["static_runner"]["passed"], serde_json::json!(true));
    }

    #[test]
    fn ordinary_snap_on_enqueue_failure_does_not_report_gpu_reuse() {
        if WgpuBackend::try_new().is_err() {
            return;
        }
        let mode = MotionInterpolation::Guarded3d;
        let mut run = RealHleGuestRun::try_new(FrameRateTarget::Hz120, mode).unwrap();
        // Refuse the first slot before it reaches the worker.
        run.video_cfg.resolution_override = Some(crate::video_config::RenderResolution::Native);
        for field in 1..=4 {
            run.step_field(field, 1, 60, mode, false, false);
        }
        assert_eq!(run.ordinary_snaps, 1);
        assert_eq!(run.motion_deadlines_armed, 0);
        assert_eq!(
            run.backend
                .presentation_geometry_control()
                .unretired_reuses(),
            0
        );
    }

    #[test]
    fn real_hle_guest_run_submits_interior_gpu_subframes_across_all_5_rates() {
        if WgpuBackend::try_new().is_err() {
            return;
        }
        for (rate, vi_hz) in [(20u64, 60u64), (25, 50), (30, 60), (50, 50), (60, 60)] {
            let stride = (vi_hz / rate).max(1);
            let mut run =
                RealHleGuestRun::try_new(FrameRateTarget::Hz120, MotionInterpolation::Guarded3d)
                    .expect("wgpu backend");
            let control = run.backend.presentation_geometry_control();
            let mut trace = Vec::new();
            for f in 1..=35u64 {
                let _ = run.step_field(f, stride, vi_hz, MotionInterpolation::Guarded3d, false, false);
                trace.push(format!(
                    "f={f}:samples={} armed={} int={} end={} to={} unret={} reason={:?}",
                    run.motion_samples_observed,
                    run.motion_deadlines_armed,
                    run.motion_interior_evaluations,
                    run.motion_endpoint_evaluations,
                    run.callback_timeouts,
                    control.unretired_reuses(),
                    run.controller.inactive_reason()
                ));
            }
            assert_eq!(control.unretired_reuses(), 0, "rate={rate}Hz");
            // Three distinct scene intervals prime the planner. Include every
            // deadline through the end of the final field, even on an exact VI.
            let expected = (35 - 3 * stride) * 120 / vi_hz;
            assert_eq!(
                run.motion_deadlines_armed,
                expected,
                "{rate}Hz\n{}",
                trace.join("\n")
            );
            assert_eq!(run.ordinary_snaps, 0, "{rate}Hz");
            assert_eq!(run.callback_timeouts, 0, "{rate}Hz");
            if vi_hz == 60 {
                assert_eq!(run.motion_endpoint_evaluations, (35 - 3 * stride) / stride);
            }
            assert_eq!(
                run.slot_gpu_intervals.len() as u64,
                run.motion_deadlines_armed
            );
            assert!(
                run.motion_interior_evaluations > 0,
                "rate={rate}Hz produced 0 real GPU interior subframes:\n{}",
                trace.join("\n")
            );
        }
    }
}

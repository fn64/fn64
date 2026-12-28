//! Strongly-typed scene snapshots, deterministic identity keys, Guard Policy v1,
//! and refusal telemetry counters for 120 Hz guarded 3D transform interpolation.
//!
//! Strictly Presentation-scoped: carries only owned, immutable metadata captured
//! from committed graphics passes. No guest RDRAM references or mutation paths
//! exist in this module.

use fn64_render_ir::{Mat4, Vec4};

use crate::hle::KnownGraphicsUcode;
use crate::{ImageFormat, PixelSize};

use super::{ViStandard, ViSwapCount};

/// Monotonic graphics task sequence ordinal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskSeq(pub u64);

impl TaskSeq {
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Monotonic presentation/settings epoch. Any epoch change invalidates active
/// interpolation pairs immediately.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SceneEpoch(pub u64);

impl SceneEpoch {
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Separate revision counter for the protected opaque HUD/overlay suffix.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OverlayRevision(pub u64);

impl OverlayRevision {
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Monotonic VI retrace ordinal observed on the producer before coalescing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RetraceOrdinal(pub u64);

impl RetraceOrdinal {
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Logical 3D view identifier within a frame (V1 caps active views to 1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ViewId(pub u32);

impl ViewId {
    pub const PRIMARY: Self = Self(0);

    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    pub const fn get(self) -> u32 {
        self.0
    }
}

/// Interlaced VI field parity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FieldParity {
    Even,
    Odd,
}

/// Exact integer representation of an N64 `Vp_t` viewport (`X/Y` in 14.2
/// quarter-pixels, `Z` in `G_MAXZ / 2` units per Programming Manual Ch. 11.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ViewportBounds {
    pub sx_q2: i16,
    pub sy_q2: i16,
    pub sz: i16,
    pub tx_q2: i16,
    pub ty_q2: i16,
    pub tz: i16,
}

impl ViewportBounds {
    /// Construct from standard whole-pixel scale and center (e.g. 320x240 ->
    /// `sx = 160, sy = 120, tx = 160, ty = 120`).
    pub const fn from_pixels(sx_px: i16, sy_px: i16, tx_px: i16, ty_px: i16) -> Self {
        Self {
            sx_q2: sx_px * 4,
            sy_q2: sy_px * 4,
            sz: 511,
            tx_q2: tx_px * 4,
            ty_q2: ty_px * 4,
            tz: 511,
        }
    }

    pub fn sx_f64(self) -> f64 {
        f64::from(self.sx_q2) / 4.0
    }

    pub fn sy_f64(self) -> f64 {
        f64::from(self.sy_q2) / 4.0
    }

    pub fn sz_f64(self) -> f64 {
        f64::from(self.sz)
    }

    pub fn tx_f64(self) -> f64 {
        f64::from(self.tx_q2) / 4.0
    }

    pub fn ty_f64(self) -> f64 {
        f64::from(self.ty_q2) / 4.0
    }

    pub fn tz_f64(self) -> f64 {
        f64::from(self.tz)
    }

    /// Full viewport width in native pixels (`2 * |sx|`).
    pub fn width_px(self) -> f64 {
        2.0 * self.sx_f64().abs()
    }

    /// Full viewport height in native pixels (`2 * |sy|`).
    pub fn height_px(self) -> f64 {
        2.0 * self.sy_f64().abs()
    }

    /// Viewport diagonal in native pixels (`hypot(width, height)`).
    pub fn diagonal_px(self) -> f64 {
        self.width_px().hypot(self.height_px())
    }
}

/// Exact integer RDP scissor box in 10.2 quarter-pixel coordinates (`[ulx, lrx)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ScissorRect {
    pub ulx_q2: u16,
    pub uly_q2: u16,
    pub lrx_q2: u16,
    pub lry_q2: u16,
}

impl ScissorRect {
    pub const fn from_pixels(ulx: u16, uly: u16, lrx: u16, lry: u16) -> Self {
        Self {
            ulx_q2: ulx * 4,
            uly_q2: uly * 4,
            lrx_q2: lrx * 4,
            lry_q2: lry * 4,
        }
    }
}

/// Recognized camera projection family.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProjectionKind {
    Perspective,
    Orthographic,
    Unknown,
}

/// Depth ownership regime of a captured 3D pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DepthRegime {
    /// Freshly cleared Z-buffer owned exclusively by this pass.
    FreshClearedZBuffer { clear_value: u16 },
    /// Z-buffer aliases color or another pass's history.
    SharedOrAliasedZ,
    /// Pass has no depth buffer bound or depth compare/write disabled.
    NoDepthBuffer,
    /// Pass relies on primitive depth (`G_ZS_PRIM`).
    PrimitiveDepth,
}

/// Deterministic partition key for one logical 3D view.
///
/// Physical framebuffer addresses are intentionally excluded so rotating
/// double/triple-buffered color targets match the same logical view.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CameraKey {
    pub ucode_family: KnownGraphicsUcode,
    pub view_id: ViewId,
    pub width: u16,
    pub height: u16,
    pub image_format: ImageFormat,
    pub pixel_size: PixelSize,
    pub viewport: ViewportBounds,
    pub scissor: ScissorRect,
    pub projection_kind: ProjectionKind,
    pub depth_regime: DepthRegime,
    pub pass_clear_signature: u64,
}

/// Role of a matrix in the GBI matrix stack lineage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MatrixStackRole {
    CameraView,
    ModelFromView,
    CombinedModelView,
    Projection,
    OrthographicOverlay,
    Unknown,
}

/// Triangle winding/cull mode for deterministic draw identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TriangleWinding {
    Ccw,
    Cw,
    DoubleSided,
}

/// Raw N64 S15.16 fixed-point 4×4 matrix in row-vector convention (`v_row · M`)
/// stored as exact signed 32-bit fixed-point entries for deterministic comparison
/// without float noise.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RawS15_16Matrix {
    pub rows: [[i32; 4]; 4],
}

impl RawS15_16Matrix {
    /// Convert from row-vector N64 S15.16 layout (`v_row · M`) into column-vector
    /// [`Mat4`] (`Mat4::transform_point(v) = Mᵀ · v`) via one explicit transpose.
    pub fn to_column_mat4(self) -> Mat4 {
        let mut cols = [[0.0f32; 4]; 4];
        for (r, row) in self.rows.iter().enumerate() {
            for (c, &fixed) in row.iter().enumerate() {
                cols[c][r] = (fixed as f64 / 65536.0) as f32;
            }
        }
        Mat4::from_rows([
            Vec4::new(cols[0][0], cols[0][1], cols[0][2], cols[0][3]),
            Vec4::new(cols[1][0], cols[1][1], cols[1][2], cols[1][3]),
            Vec4::new(cols[2][0], cols[2][1], cols[2][2], cols[2][3]),
            Vec4::new(cols[3][0], cols[3][1], cols[3][2], cols[3][3]),
        ])
    }

    /// Encode a column-vector [`Mat4`] back to quantized row-vector S15.16
    /// fixed-point entries (transposing column-vector to row-vector).
    pub fn from_column_mat4(m: Mat4) -> Self {
        let src = [
            [m.rows[0].x, m.rows[0].y, m.rows[0].z, m.rows[0].w],
            [m.rows[1].x, m.rows[1].y, m.rows[1].z, m.rows[1].w],
            [m.rows[2].x, m.rows[2].y, m.rows[2].z, m.rows[2].w],
            [m.rows[3].x, m.rows[3].y, m.rows[3].z, m.rows[3].w],
        ];
        let mut rows = [[0i32; 4]; 4];
        for r in 0..4 {
            for c in 0..4 {
                rows[r][c] = (f64::from(src[c][r]) * 65536.0).round() as i32;
            }
        }
        Self { rows }
    }
}

/// Captured local-space N64 `Vtx_t` payload frozen at `G_VTX` load time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LocalVertex {
    pub position: [i16; 3],
    pub st: [i16; 2],
    pub rgba_or_normal: [u8; 4],
}

/// Deterministic identity key for one captured 3D draw.
///
/// Excludes matrix values, absolute RDRAM addresses, and global draw index.
/// Lookups hash by this key and then verify full structural equality on local
/// vertices and remapped topology before accepting a correspondence pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DrawTransformId {
    pub call_site_hash: u64,
    pub stack_role: MatrixStackRole,
    pub vertex_payload_hash: u64,
    pub topology_hash: u64,
    pub vertex_count: u16,
    pub triangle_count: u16,
    pub winding: TriangleWinding,
    pub material_hash: u64,
    pub mesh_generation: u32,
}

impl DrawTransformId {
    /// Compute canonical deterministic hashes for local vertices and local
    /// triangle topology using FNV-1a 64-bit so keys are stable across runs and
    /// architectures.
    pub fn from_geometry(
        call_site_hash: u64,
        stack_role: MatrixStackRole,
        local_vertices: &[LocalVertex],
        local_triangles: &[[u16; 3]],
        winding: TriangleWinding,
        material_hash: u64,
        mesh_generation: u32,
    ) -> Self {
        let mut v_hash = 0xcbf2_9ce4_8422_2325u64;
        for v in local_vertices {
            for coord in v.position {
                v_hash = fnv1a_bytes(v_hash, &coord.to_le_bytes());
            }
            for st in v.st {
                v_hash = fnv1a_bytes(v_hash, &st.to_le_bytes());
            }
            v_hash = fnv1a_bytes(v_hash, &v.rgba_or_normal);
        }
        let mut t_hash = 0xcbf2_9ce4_8422_2325u64;
        for tri in local_triangles {
            for idx in tri {
                t_hash = fnv1a_bytes(t_hash, &idx.to_le_bytes());
            }
        }
        Self {
            call_site_hash,
            stack_role,
            vertex_payload_hash: v_hash,
            topology_hash: t_hash,
            vertex_count: local_vertices.len().min(u16::MAX as usize) as u16,
            triangle_count: local_triangles.len().min(u16::MAX as usize) as u16,
            winding,
            material_hash,
            mesh_generation,
        }
    }
}

/// How the draw's 3D transform was proven from the GBI matrix stack.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TransformFactorization {
    /// Explicit fixed perspective `P`, rigid view `V`, and local model `M`,
    /// optionally accompanied by the captured combined `P · V · M` product for
    /// verification.
    Separated {
        projection: Mat4,
        view: Mat4,
        model: Mat4,
        captured_mvp: Option<Mat4>,
    },
    /// Proven rigid combined eye-space `MV` with fixed perspective `P`. Never
    /// infers camera pose or independent object motion.
    CombinedMv {
        projection: Mat4,
        modelview: Mat4,
    },
    /// Mixed or opaque projective matrix product; rejected fail-closed in V1.
    OpaqueProjective,
}

/// Per-draw surface and provenance flags checked against Guard Policy v1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrawSurfaceFlags {
    pub is_opaque_flat_shaded: bool,
    pub uses_lighting: bool,
    pub uses_fog: bool,
    pub uses_texturing: bool,
    pub uses_animated_alpha: bool,
    pub uses_blend_or_coverage_dep: bool,
    pub uses_dither_or_noise: bool,
    pub is_billboard: bool,
    pub has_mixed_matrix_vertices: bool,
    pub has_cache_slot_overwrite_without_lineage: bool,
    pub all_triangles_in_frustum: bool,
    /// True when the draw produced 0 visible pixels (empty, reversed, or fully
    /// scissored/culled). Hardware treats this as a valid 0-pixel no-op, never
    /// an error.
    pub is_empty_or_culled: bool,
    pub order_independent_opaque: bool,
}

impl DrawSurfaceFlags {
    /// Safe V1 opaque flat-shaded in-frustum 3D draw flags.
    pub const fn v1_safe_opaque() -> Self {
        Self {
            is_opaque_flat_shaded: true,
            uses_lighting: false,
            uses_fog: false,
            uses_texturing: false,
            uses_animated_alpha: false,
            uses_blend_or_coverage_dep: false,
            uses_dither_or_noise: false,
            is_billboard: false,
            has_mixed_matrix_vertices: false,
            has_cache_slot_overwrite_without_lineage: false,
            all_triangles_in_frustum: true,
            is_empty_or_culled: false,
            order_independent_opaque: true,
        }
    }
}

/// One captured draw record inside a [`FrameSnapshot`].
#[derive(Clone, Debug, PartialEq)]
pub struct CapturedDrawRecord {
    pub id: DrawTransformId,
    pub draw_order: u32,
    pub parent_id: Option<u64>,
    pub transform: TransformFactorization,
    pub raw_matrix_bits: Option<RawS15_16Matrix>,
    pub local_vertices: Vec<LocalVertex>,
    pub local_triangles: Vec<[u16; 3]>,
    pub surface: DrawSurfaceFlags,
    pub is_protected_overlay: bool,
}

impl CapturedDrawRecord {
    /// Exact structural equality check for correspondence (after hash lookup).
    pub fn matches_structure(&self, other: &Self) -> bool {
        self.id == other.id
            && self.parent_id == other.parent_id
            && self.local_vertices == other.local_vertices
            && self.local_triangles == other.local_triangles
    }
}

/// Frame-level delivery, pass, depth, and overlay safety flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FramePassFlags {
    pub has_clear_seed: bool,
    pub has_previous_frame_dependency: bool,
    pub has_unmatched_writes: bool,
    pub has_sampled_render_target_feedback: bool,
    pub has_read_after_write: bool,
    pub has_partial_background: bool,
    pub has_cpu_overlay_patch: bool,
    pub has_translucent_or_mixed_order_hud: bool,
    pub is_interlaced_serrated: bool,
    pub field_parity: Option<FieldParity>,
    pub capture_limit_latched: bool,
    pub fallback_or_lle_occurred: bool,
    pub explicit_cut: bool,
    pub settings_or_texture_gen_changed: bool,
    pub device_lost_or_reset: bool,
    pub rollback_or_state_load: bool,
}

impl FramePassFlags {
    /// Clean, self-contained V1 progressive 3D frame flags.
    pub const fn v1_clean() -> Self {
        Self {
            has_clear_seed: true,
            has_previous_frame_dependency: false,
            has_unmatched_writes: false,
            has_sampled_render_target_feedback: false,
            has_read_after_write: false,
            has_partial_background: false,
            has_cpu_overlay_patch: false,
            has_translucent_or_mixed_order_hud: false,
            is_interlaced_serrated: false,
            field_parity: None,
            capture_limit_latched: false,
            fallback_or_lle_occurred: false,
            explicit_cut: false,
            settings_or_texture_gen_changed: false,
            device_lost_or_reset: false,
            rollback_or_state_load: false,
        }
    }
}

/// Immutable, owned presentation snapshot of one committed 3D view at scanout.
#[derive(Clone, Debug, PartialEq)]
pub struct FrameSnapshot {
    pub task_seq: TaskSeq,
    pub epoch: SceneEpoch,
    pub retrace_ordinal: RetraceOrdinal,
    pub emulated_timestamp_ns: u64,
    pub vi_swap_count: ViSwapCount,
    pub vi_standard: ViStandard,
    pub overlay_rev: OverlayRevision,
    pub camera_key: CameraKey,
    /// Retained strictly for cache validation; never participates in logical
    /// view matching or stationary scene comparison.
    pub physical_color_addr: u32,
    pub camera_view: Option<Mat4>,
    pub camera_projection: Mat4,
    pub draws: Vec<CapturedDrawRecord>,
    pub overlay_draws_count: u32,
    pub flags: FramePassFlags,
    pub estimated_metadata_bytes: usize,
}

impl FrameSnapshot {
    /// Total source triangle count across non-overlay 3D draws.
    pub fn source_triangle_count(&self) -> usize {
        self.draws
            .iter()
            .filter(|d| !d.is_protected_overlay)
            .map(|d| d.local_triangles.len())
            .sum()
    }

    /// Total loaded vertex count across non-overlay 3D draws.
    pub fn loaded_vertex_count(&self) -> usize {
        self.draws
            .iter()
            .filter(|d| !d.is_protected_overlay)
            .map(|d| d.local_vertices.len())
            .sum()
    }

    /// Compare canonical 3D pose, local geometry, topology, and pass state
    /// while ignoring physical buffer address, interlaced parity, and overlay
    /// revisions. Used to detect stationary runs and HUD-only updates so they
    /// never reset the interpolation origin.
    pub fn has_same_canonical_3d_scene(&self, other: &Self) -> bool {
        if self.camera_key != other.camera_key
            || !mat4_exact_bits_eq(self.camera_projection, other.camera_projection)
        {
            return false;
        }
        match (self.camera_view, other.camera_view) {
            (Some(a), Some(b)) if !mat4_exact_bits_eq(a, b) => return false,
            (Some(_), None) | (None, Some(_)) => return false,
            _ => {}
        }
        let a_3d: Vec<&CapturedDrawRecord> = self
            .draws
            .iter()
            .filter(|d| !d.is_protected_overlay)
            .collect();
        let b_3d: Vec<&CapturedDrawRecord> = other
            .draws
            .iter()
            .filter(|d| !d.is_protected_overlay)
            .collect();
        if a_3d.len() != b_3d.len() {
            return false;
        }
        for (a, b) in a_3d.iter().zip(b_3d.iter()) {
            if !a.matches_structure(b) || a.surface != b.surface {
                return false;
            }
            if let (Some(ra), Some(rb)) = (a.raw_matrix_bits, b.raw_matrix_bits) {
                if ra != rb {
                    return false;
                }
            }
            if !transform_factorization_bits_eq(a.transform, b.transform) {
                return false;
            }
        }
        true
    }
}

/// Versioned Guard Policy v1 parameters governing V1 120 Hz guarded 3D motion.
///
/// Every threshold is a conservative presentation safety limit (no hardware
/// significance).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MotionGuardPolicy {
    pub policy_version: u32,
    pub max_views: usize,
    pub max_source_triangles: usize,
    pub max_loaded_vertices: usize,
    pub max_matrix_records: usize,
    pub max_metadata_bytes: usize,
    pub max_camera_rotation_rad: f64,
    pub max_model_rotation_rad: f64,
    pub max_camera_translation_depth_ratio: f64,
    pub max_projected_anchor_travel_diag_ratio: f64,
    pub max_ntsc_interval_fields: u64,
    pub max_pal_interval_fields: u64,
    pub min_normalized_basis_det_abs: f64,
    pub max_scale_ratio: f64,
    pub max_trs_residual: f64,
    pub max_shear_dot: f64,
    pub near_pi_axis_stability_rad: f64,
    pub min_clip_w: f64,
    pub mvp_verification_tol: f64,
    pub camera_unit_scale_tol: f64,
    pub reject_negative_determinant: bool,
    pub min_match_ratio: f64,
    pub require_identical_projection: bool,
    pub cadence_duration_tolerance: f64,
    pub cadence_lock_intervals: usize,
}

impl MotionGuardPolicy {
    pub const V1_VERSION: u32 = 1;

    /// Conservative V1 defaults from Guard Policy v1.
    pub fn v1() -> Self {
        Self {
            policy_version: Self::V1_VERSION,
            max_views: 1,
            max_source_triangles: 4_096,
            max_loaded_vertices: 8_192,
            max_matrix_records: 1_024,
            max_metadata_bytes: 8 * 1024 * 1024,
            max_camera_rotation_rad: 45.0_f64.to_radians(),
            max_model_rotation_rad: 75.0_f64.to_radians(),
            max_camera_translation_depth_ratio: 0.25,
            max_projected_anchor_travel_diag_ratio: 0.25,
            max_ntsc_interval_fields: 3,
            max_pal_interval_fields: 2,
            min_normalized_basis_det_abs: 1e-5,
            max_scale_ratio: 2.0,
            max_trs_residual: 1e-4,
            max_shear_dot: 1e-3,
            near_pi_axis_stability_rad: 175.0_f64.to_radians(),
            min_clip_w: 1e-6,
            mvp_verification_tol: 1e-3,
            camera_unit_scale_tol: 1e-3,
            reject_negative_determinant: true,
            min_match_ratio: 1.0,
            require_identical_projection: true,
            cadence_duration_tolerance: 0.02,
            cadence_lock_intervals: 3,
        }
    }

    pub const fn max_interval_fields(self, standard: ViStandard) -> u64 {
        match standard {
            ViStandard::Ntsc60 => self.max_ntsc_interval_fields,
            ViStandard::Pal50 => self.max_pal_interval_fields,
        }
    }
}

impl Default for MotionGuardPolicy {
    fn default() -> Self {
        Self::v1()
    }
}

/// First deterministic reason a frame pair or intermediate sample declined 3D
/// interpolation and held/bypassed cleanly to the ordinary frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum InterpSkipReason {
    MotionDisabled = 0,
    ExplicitCut = 1,
    CameraRotationExceeded = 2,
    ModelRotationExceeded = 3,
    CameraTranslationExceeded = 4,
    ProjectedAnchorTravelExceeded = 5,
    LongFieldInterval = 6,
    NonFiniteInput = 7,
    SingularMatrix = 8,
    LowBasisDeterminant = 9,
    NegativeDeterminantReflection = 10,
    ParityOrSignFlip = 11,
    ScaleRatioExceeded = 12,
    TrsResidualExceeded = 13,
    ShearedMatrix = 14,
    UnstableNearPiRotation = 15,
    BillboardDraw = 16,
    PerspectiveDistortionOrOpaqueProduct = 17,
    MvpFactorizationMismatch = 18,
    ProjectionChanged = 19,
    ProjectionKindMismatch = 20,
    ViewportOrScissorChanged = 21,
    LayoutOrFormatChanged = 22,
    UcodeFamilyChanged = 23,
    ClipWTooSmall = 24,
    FrustumPlaneCrossing = 25,
    WindingFlip = 26,
    DegenerateIntermediate = 27,
    ParentHierarchyUnsupported = 28,
    MeshTopologyOrVertexChanged = 29,
    CacheSlotOverwriteWithoutLineage = 30,
    UnmatchedDraw = 31,
    AmbiguousDuplicateDrawKey = 32,
    DrawOrderChangedWithoutProof = 33,
    MatchRatioBelowThreshold = 34,
    DepthRegimeUnsupportedOrChanged = 35,
    FramebufferFeedbackOrReadAfterWrite = 36,
    UnsupportedSurfaceFeature = 37,
    ProtectedOverlayHazard = 38,
    MissingClearSeedOrPreviousFrameDep = 39,
    InterlacedFieldDeclined = 40,
    OrdinalGap = 41,
    NonMonotonicTimestamp = 42,
    StaleEpochOrSettingsChanged = 43,
    CaptureBudgetExceeded = 44,
    RollbackOrDeviceReset = 45,
    FallbackOrLleOccurred = 46,
    CadenceNotLocked = 47,
    StationarySceneHold = 48,
    DrawViewMatrixMismatch = 49,
}

impl InterpSkipReason {
    pub const COUNT: usize = 50;

    pub const fn as_index(self) -> usize {
        self as usize
    }

    pub const fn code(self) -> &'static str {
        match self {
            Self::MotionDisabled => "motion-disabled",
            Self::ExplicitCut => "explicit-cut",
            Self::CameraRotationExceeded => "camera-rotation-exceeded",
            Self::ModelRotationExceeded => "model-rotation-exceeded",
            Self::CameraTranslationExceeded => "camera-translation-exceeded",
            Self::ProjectedAnchorTravelExceeded => "projected-anchor-travel-exceeded",
            Self::LongFieldInterval => "long-field-interval",
            Self::NonFiniteInput => "non-finite-input",
            Self::SingularMatrix => "singular-matrix",
            Self::LowBasisDeterminant => "low-basis-determinant",
            Self::NegativeDeterminantReflection => "negative-determinant-reflection",
            Self::ParityOrSignFlip => "parity-or-sign-flip",
            Self::ScaleRatioExceeded => "scale-ratio-exceeded",
            Self::TrsResidualExceeded => "trs-residual-exceeded",
            Self::ShearedMatrix => "sheared-matrix",
            Self::UnstableNearPiRotation => "unstable-near-pi-rotation",
            Self::BillboardDraw => "billboard-draw",
            Self::PerspectiveDistortionOrOpaqueProduct => "perspective-distortion-or-opaque",
            Self::MvpFactorizationMismatch => "mvp-factorization-mismatch",
            Self::ProjectionChanged => "projection-changed",
            Self::ProjectionKindMismatch => "projection-kind-mismatch",
            Self::ViewportOrScissorChanged => "viewport-or-scissor-changed",
            Self::LayoutOrFormatChanged => "layout-or-format-changed",
            Self::UcodeFamilyChanged => "ucode-family-changed",
            Self::ClipWTooSmall => "clip-w-too-small",
            Self::FrustumPlaneCrossing => "frustum-plane-crossing",
            Self::WindingFlip => "winding-flip",
            Self::DegenerateIntermediate => "degenerate-intermediate",
            Self::ParentHierarchyUnsupported => "parent-hierarchy-unsupported",
            Self::MeshTopologyOrVertexChanged => "mesh-topology-or-vertex-changed",
            Self::CacheSlotOverwriteWithoutLineage => "cache-slot-overwrite-without-lineage",
            Self::UnmatchedDraw => "unmatched-draw",
            Self::AmbiguousDuplicateDrawKey => "ambiguous-duplicate-draw-key",
            Self::DrawOrderChangedWithoutProof => "draw-order-changed-without-proof",
            Self::MatchRatioBelowThreshold => "match-ratio-below-threshold",
            Self::DepthRegimeUnsupportedOrChanged => "depth-regime-unsupported-or-changed",
            Self::FramebufferFeedbackOrReadAfterWrite => "framebuffer-feedback-or-raw",
            Self::UnsupportedSurfaceFeature => "unsupported-surface-feature",
            Self::ProtectedOverlayHazard => "protected-overlay-hazard",
            Self::MissingClearSeedOrPreviousFrameDep => "missing-clear-seed-or-prev-dep",
            Self::InterlacedFieldDeclined => "interlaced-field-declined",
            Self::OrdinalGap => "ordinal-gap",
            Self::NonMonotonicTimestamp => "non-monotonic-timestamp",
            Self::StaleEpochOrSettingsChanged => "stale-epoch-or-settings-changed",
            Self::CaptureBudgetExceeded => "capture-budget-exceeded",
            Self::RollbackOrDeviceReset => "rollback-or-device-reset",
            Self::FallbackOrLleOccurred => "fallback-or-lle-occurred",
            Self::CadenceNotLocked => "cadence-not-locked",
            Self::StationarySceneHold => "stationary-scene-hold",
            Self::DrawViewMatrixMismatch => "draw-view-matrix-mismatch",
        }
    }
}

/// Zero-allocation telemetry counters tracking planner acceptance, skip reasons,
/// and valid 0-pixel hardware no-ops.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InterpTelemetryCounters {
    pub pairs_evaluated: u64,
    pub pairs_accepted: u64,
    pub pairs_rejected: u64,
    pub subframes_planned: u64,
    pub subframes_held: u64,
    pub zero_pixel_noop_draws_preserved: u64,
    skip_counts: [u64; InterpSkipReason::COUNT],
}

impl Default for InterpTelemetryCounters {
    fn default() -> Self {
        Self::new()
    }
}

impl InterpTelemetryCounters {
    pub const fn new() -> Self {
        Self {
            pairs_evaluated: 0,
            pairs_accepted: 0,
            pairs_rejected: 0,
            subframes_planned: 0,
            subframes_held: 0,
            zero_pixel_noop_draws_preserved: 0,
            skip_counts: [0; InterpSkipReason::COUNT],
        }
    }

    pub fn record_skip(&mut self, reason: InterpSkipReason) {
        self.skip_counts[reason.as_index()] = self.skip_counts[reason.as_index()].saturating_add(1);
    }

    pub const fn skip_count(&self, reason: InterpSkipReason) -> u64 {
        self.skip_counts[reason.as_index()]
    }

    pub fn total_skips(&self) -> u64 {
        self.skip_counts.iter().copied().sum()
    }
}

fn fnv1a_bytes(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

pub(crate) fn mat4_exact_bits_eq(a: Mat4, b: Mat4) -> bool {
    for r in 0..4 {
        if a.rows[r].x.to_bits() != b.rows[r].x.to_bits()
            || a.rows[r].y.to_bits() != b.rows[r].y.to_bits()
            || a.rows[r].z.to_bits() != b.rows[r].z.to_bits()
            || a.rows[r].w.to_bits() != b.rows[r].w.to_bits()
        {
            return false;
        }
    }
    true
}

fn transform_factorization_bits_eq(a: TransformFactorization, b: TransformFactorization) -> bool {
    match (a, b) {
        (
            TransformFactorization::Separated {
                projection: pa,
                view: va,
                model: ma,
                captured_mvp: ca,
            },
            TransformFactorization::Separated {
                projection: pb,
                view: vb,
                model: mb,
                captured_mvp: cb,
            },
        ) => {
            let cap_eq = match (ca, cb) {
                (Some(x), Some(y)) => mat4_exact_bits_eq(x, y),
                (None, None) => true,
                _ => false,
            };
            mat4_exact_bits_eq(pa, pb)
                && mat4_exact_bits_eq(va, vb)
                && mat4_exact_bits_eq(ma, mb)
                && cap_eq
        }
        (
            TransformFactorization::CombinedMv {
                projection: pa,
                modelview: mva,
            },
            TransformFactorization::CombinedMv {
                projection: pb,
                modelview: mvb,
            },
        ) => mat4_exact_bits_eq(pa, pb) && mat4_exact_bits_eq(mva, mvb),
        (TransformFactorization::OpaqueProjective, TransformFactorization::OpaqueProjective) => {
            true
        }
        _ => false,
    }
}
